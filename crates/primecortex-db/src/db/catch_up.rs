//! Catch-up: apply frames other processes appended.
//!
//! Cheap path first: the MANIFEST is re-read only when its `(len, mtime)`
//! stamp changed, and when the active segment length matches what we
//! applied, catch-up is a single `metadata()` call. Otherwise frames are
//! (re)played from `applied_upto = (generation, segment, offset)`;
//! `txid` is checked only for strict increase. A generation change
//! (wholesale segment-set rewrite by a peer) triggers a full reload and
//! maintainer rebuild; while a local commit generation is in flight the
//! reload is deferred until it drains.

use super::{DbInner, DbShared, FrameOp, GroupInner};
use crate::error::{Error, Result};
use crate::maintainer::Maintainer;
use crate::manifest::Manifest;
use crate::segment::scan_frames_upto;

impl DbShared {
    /// Apply peer-appended frames when `read_catch_up` is enabled.
    /// Fast path: when the shared commit sequence still matches
    /// what this handle applied, nothing was committed or changed
    /// layout anywhere — return without locks or syscalls. The
    /// pair is captured before the slow path and only marked seen
    /// when the slow path fully synced (not when a reload was
    /// deferred behind an in-flight local generation), so a peer
    /// commit landing mid-catch-up is picked up by the next read.
    pub(crate) fn catch_up(&self) -> Result<()> {
        if !self.options.read_catch_up {
            return Ok(());
        }
        if self.seq_matches_seen() {
            return Ok(());
        }
        let captured = self.seq_snapshot();
        let mut group = self.lock_group();
        let mut inner = self.lock_state_write();
        let result = catch_up_inner(self, &mut inner, &mut group);
        if result.is_ok()
            && !group.catch_up_deferred
            && let Some((epoch, seq)) = captured
        {
            self.seq_mark_seen(epoch, seq);
        }
        result
    }
}

/// Errors that can mean a peer compaction changed the generation
/// mid-operation (segment unlinked under us, or frames that no
/// longer line up with our mirrored state).
pub(crate) fn is_stale_generation_error(error: &Error) -> bool {
    matches!(error, Error::Corruption { .. })
        || matches!(error, Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Catch up with locks already held (state write + group). If the
/// attempt fails because a peer compaction swapped the generation
/// mid-flight (manifest read first, segments deleted under the
/// append/scan path, or a reload racing another compaction), reload
/// from the newest manifest and retry, a bounded number of times.
/// A reload replaces state wholesale, so partial applies from the
/// failed attempt are discarded.
pub(crate) fn catch_up_inner(
    shared: &DbShared,
    inner: &mut DbInner,
    group: &mut GroupInner,
) -> Result<()> {
    group.catch_up_deferred = false;
    let mut result = catch_up_inner_once(shared, inner, group);
    // Bounded retries: a reload can race a peer compaction swap
    // (its segment files unlinked mid-scan). Each retry loads the
    // newest manifest, so a few attempts span the swap instant;
    // eight attempts additionally cover a peer compacting in a
    // tight loop (reloads landing in successive generations).
    for _ in 0..8 {
        match result {
            Ok(()) => {
                if group.file_held && !group.catch_up_deferred {
                    group.caught_up_in_flock = true;
                }
                return Ok(());
            }
            Err(error) => {
                if !is_stale_generation_error(&error) {
                    return Err(error);
                }
                let disk = match Manifest::load(&shared.dir) {
                    Ok(Some(manifest)) => manifest,
                    _ => return Err(error),
                };
                if disk.generation == inner.manifest.generation
                    && is_prefix(&inner.state.segments_names(), &disk.segments)
                {
                    return Err(error);
                }
                if !group.frames.is_empty() || group.leader_active {
                    return Err(error);
                }
                result = reload(shared, inner, group);
            }
        }
    }
    if result.is_ok() && group.file_held && !group.catch_up_deferred {
        group.caught_up_in_flock = true;
    }
    result
}

/// Catch up with locks already held (state write + group).
fn catch_up_inner_once(
    shared: &DbShared,
    inner: &mut DbInner,
    group: &mut GroupInner,
) -> Result<()> {
    let stamp = super::manifest_stamp_of(&shared.dir);
    let manifest_changed = inner.manifest_stamp.is_none() || stamp != inner.manifest_stamp;
    let disk_manifest = if manifest_changed {
        match Manifest::load(&shared.dir)? {
            Some(manifest) => manifest,
            None => {
                return Err(Error::Corruption {
                    segment: "MANIFEST".into(),
                    offset: 0,
                });
            }
        }
    } else {
        inner.manifest.clone()
    };

    if disk_manifest.generation != inner.manifest.generation
        || !is_prefix(&inner.state.segments_names(), &disk_manifest.segments)
    {
        if !group.frames.is_empty() || group.leader_active {
            // A local generation is in flight; applying it on top of a
            // reloaded state would corrupt positions. Retry next time.
            group.catch_up_deferred = true;
            shared.ensure_segment_readers(&inner.state);
            return Ok(());
        }
        return reload(shared, inner, group);
    }

    // Same generation, append-only: extend our segment mirror, then
    // apply anything past applied_upto.
    while inner.state.segments.len() < disk_manifest.segments.len() {
        let idx = inner.state.segments.len();
        inner
            .state
            .register_segment(disk_manifest.segments[idx].clone());
    }

    let seg_count = disk_manifest.segments.len();
    if seg_count == 0 {
        return Ok(());
    }
    let active_idx = seg_count - 1;
    if inner.state.applied_segment == active_idx
        && let Some((_, _, head_seg, head_len)) = shared.seq_full_snapshot()
        && head_seg == active_idx as u64
        && head_len == inner.state.applied_offset
    {
        // Published head matches our applied offset exactly: no
        // peer frame is outstanding (physical file length cannot
        // say this since T1F preallocation).
        inner.manifest = disk_manifest;
        shared.refresh_stamp(inner);
        sync_allocators(inner, group);
        shared.ensure_segment_readers(&inner.state);
        return Ok(());
    }

    let published = shared.seq_full_snapshot();
    let mut seg_idx = inner.state.applied_segment;
    let mut offset = inner.state.applied_offset;
    while seg_idx < seg_count {
        let name = disk_manifest.segments[seg_idx].clone();
        let bounded = published.filter(|&(_, _, head_seg, _)| head_seg == seg_idx as u64);
        let outcome = match bounded {
            Some((_, _, _, head_len)) => {
                scan_frames_upto(&shared.dir.join(&name), offset, head_len)?
            }
            None => crate::segment::scan_frames_fast(&shared.dir.join(&name), offset)?,
        };
        let crate::segment::ScanOutcome {
            frames: scanned_frames,
            end: scan_end,
            valid_len: scan_valid_len,
            ..
        } = outcome;
        for frame in scanned_frames {
            if frame.txid <= inner.state.last_txid {
                return Err(Error::Corruption {
                    segment: name,
                    offset: frame.offset,
                });
            }
            let (frame_offset, frame_len, txid) = (frame.offset, frame.frame_len, frame.txid);
            apply_peer_frame(shared, inner, frame, seg_idx)?;
            inner.state.last_txid = txid;
            inner.appended_since_snapshot += frame_len;
            offset = frame_offset + frame_len;
            inner.state.applied_segment = seg_idx;
            inner.state.applied_offset = offset;
            if let Some(meta) = inner.state.segments.get_mut(seg_idx) {
                meta.len = offset;
            }
        }
        match scan_end {
            crate::segment::ScanEnd::Eof => {
                if let Some(meta) = inner.state.segments.get_mut(seg_idx) {
                    meta.len = scan_valid_len;
                }
                seg_idx += 1;
                offset = 0;
            }
            crate::segment::ScanEnd::TornTail { .. } => {
                // A concurrent writer is mid-append (or a crashed peer
                // left a torn tail a later open will truncate). Nothing
                // past applied_upto is applied yet.
                break;
            }
            crate::segment::ScanEnd::Corrupt { at } => {
                return Err(Error::Corruption {
                    segment: name,
                    offset: at,
                });
            }
        }
    }

    inner.manifest = disk_manifest;
    shared.refresh_stamp(inner);
    sync_allocators(inner, group);
    shared.ensure_segment_readers(&inner.state);
    Ok(())
}

fn is_prefix(known: &[String], full: &[String]) -> bool {
    full.len() >= known.len() && full[..known.len()] == *known
}

fn sync_allocators(inner: &DbInner, group: &mut GroupInner) {
    if group.next_table_id < inner.state.next_table_id {
        group.next_table_id = inner.state.next_table_id;
    }
}

/// Apply one peer frame, materializing pre-images sequentially (each op's
/// old value reflects all earlier ops of the frame).
fn apply_peer_frame(
    shared: &DbShared,
    inner: &mut DbInner,
    frame: crate::segment::ScannedFrame,
    seg_idx: usize,
) -> Result<()> {
    use crate::codec::frame::OpKind as Kind;
    let crate::segment::ScannedFrame {
        offset: frame_offset,
        frame_len,
        txid: _,
        ops,
        locs,
    } = frame;
    for (op, loc) in ops.into_iter().zip(locs) {
        let fop = match op.kind {
            Kind::Put | Kind::Delete => FrameOp {
                old: shared.materialize(&inner.state, op.table_id, &op.key)?,
                removed: Vec::new(),
                op,
            },
            Kind::DeletePrefix => {
                let mut removed = Vec::new();
                if let Some(map) = inner.state.data.get(&op.table_id) {
                    for (key, value_ref) in map.range(op.key.clone()..) {
                        if !key.starts_with(&op.key) {
                            break;
                        }
                        let value = shared.materialize_ref(&inner.state, value_ref)?;
                        removed.push((key.clone(), value));
                    }
                }
                FrameOp {
                    old: None,
                    removed,
                    op,
                }
            }
        };
        super::apply::apply_one_owned(shared, inner, fop, loc, seg_idx, frame_offset, frame_len);
    }
    Ok(())
}

/// Full state reload after a peer generation change, with maintainer
/// rebuilds. Only runs when no local generation is in flight.
fn reload(shared: &DbShared, inner: &mut DbInner, group: &mut GroupInner) -> Result<()> {
    // Bound the replay scan by the verified published head so a
    // reload racing peer compactions stays fast (see load_bounded).
    let head = shared
        .seq_full_snapshot()
        .map(|(_, _, seg, len)| (seg as usize, len));
    let outcome = crate::recovery::load_bounded(&shared.dir, &shared.options, false, head)?;
    let restore_head = if outcome.snapshot_size > 0 {
        Some(outcome.state.last_txid)
    } else {
        None
    };
    inner.state = outcome.state;
    inner.manifest = outcome.manifest;
    inner.appended_since_snapshot = outcome.bytes_since_snapshot;
    inner.last_snapshot_size = outcome.snapshot_size;
    inner.snapshot_ignored = outcome.snapshot_ignored;
    inner.pending_maintainer_snapshots = outcome.maintainer_snapshots;
    inner.pending_tail_ops = outcome.tail_ops;
    inner.maintainer_restore_head = restore_head;
    shared.cache.clear();
    shared.clear_verified_frames();
    shared.clear_segment_readers();
    shared.ensure_segment_readers(&inner.state);
    group.overlay.clear();
    group.new_tables.clear();
    group.next_table_id = inner.state.next_table_id;

    let defs: Vec<(String, crate::maintainer::TableDef)> = inner
        .table_defs
        .iter()
        .map(|(name, def)| (name.clone(), def.clone()))
        .collect();
    for (name, def) in &defs {
        inner.index_maintainer.register_table(name, &def.indexes);
        inner.fts_maintainer.register_table(name, def.fts.as_ref());
        inner
            .vector_maintainer
            .register_table(name, def.vector.as_ref());
        // Built-in snapshots first (plus tail ops); rebuild when declined.
        let mut fts_restored = false;
        let mut vector_restored = false;
        if let Some(blob) = DbShared::take_pending(inner, name, crate::snapshot::FTS_BLOB_ORDINAL)
            && inner.fts_maintainer.restore(name, &blob)
        {
            fts_restored = true;
        }
        if let Some(blob) =
            DbShared::take_pending(inner, name, crate::snapshot::VECTOR_BLOB_ORDINAL)
            && inner.vector_maintainer.restore(name, &blob)
        {
            vector_restored = true;
        }
        if fts_restored {
            DbShared::deliver_tail_ops(
                inner,
                name,
                inner.fts_maintainer.as_ref() as &dyn Maintainer,
            );
        }
        if vector_restored {
            DbShared::deliver_tail_ops(
                inner,
                name,
                inner.vector_maintainer.as_ref() as &dyn Maintainer,
            );
        }
        let needs_entries = !def.indexes.is_empty() || !fts_restored || !vector_restored;
        if needs_entries && let Some(tid) = inner.state.table_id(name) {
            let entries = shared.table_entries(&inner.state, tid)?;
            if !def.indexes.is_empty() {
                inner
                    .index_maintainer
                    .rebuild(name, Box::new(entries.clone().into_iter()));
            }
            if !fts_restored {
                inner
                    .fts_maintainer
                    .rebuild(name, Box::new(entries.clone().into_iter()));
            }
            if !vector_restored {
                inner
                    .vector_maintainer
                    .rebuild(name, Box::new(entries.into_iter()));
            }
        }
    }
    let maintainers: Vec<(String, std::sync::Arc<dyn crate::maintainer::Maintainer>)> =
        inner.maintainers.clone();
    let mut ordinals: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for (name, maintainer) in &maintainers {
        let ordinal = {
            let entry = ordinals.entry(name.clone()).or_insert(0);
            let current = *entry;
            *entry += 1;
            current
        };
        // Snapshot hooks first (plus post-snapshot tail ops);
        // rebuild from values when declined.
        if DbShared::try_restore_maintainer(inner, name, ordinal, maintainer.as_ref()) {
            DbShared::deliver_tail_ops(inner, name, maintainer.as_ref());
            continue;
        }
        let entries = match inner.state.table_id(name) {
            Some(tid) => shared.table_entries(&inner.state, tid)?,
            None => Vec::new(),
        };
        maintainer.rebuild(name, Box::new(entries.into_iter()));
    }
    // Rebuild the notification-observed sets for the new state.
    inner.observed_tables.clear();
    inner.observed_names.clear();
    let def_names: Vec<String> = inner.table_defs.keys().cloned().collect();
    for name in &def_names {
        DbShared::refresh_observed(inner, name);
    }
    let custom_names: Vec<String> = inner
        .maintainers
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    for name in &custom_names {
        DbShared::refresh_observed(inner, name);
    }
    shared.refresh_stamp(inner);
    Ok(())
}
