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
                    && is_prefix_of_state(&inner.state, &disk.segments)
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
    // Epoch fast path: the shared sequence epoch changes only when
    // a layout-changing manifest store lands (every store site
    // bumps it; open resets it after load). An unchanged epoch
    // therefore proves the on-disk manifest still equals the mirror
    // this handle last synced, so peer commits since then are
    // appends to the active segment: scan them directly, skipping
    // the manifest stat/clone and segment-list checks below. A
    // peer that crashes between its manifest store and the epoch
    // bump can make this scan touch a stale segment name; that
    // surfaces as NotFound/txid-order errors and falls into the
    // stale-generation retry in `catch_up_inner`, never wrong
    // state (frames are only applied in txid order past our head).
    if shared
        .seq_seen_valid
        .load(std::sync::atomic::Ordering::Relaxed)
        && let Some((epoch, _, head_seg, head_len)) = shared.seq_full_snapshot()
        && epoch
            == shared
                .seq_seen_epoch
                .load(std::sync::atomic::Ordering::Relaxed)
        && head_seg == inner.state.applied_segment as u64
        && inner.state.applied_segment < inner.state.segments.len()
    {
        let from = inner.state.applied_offset;
        if head_len == from {
            sync_allocators(inner, group);
            shared.ensure_segment_readers(&inner.state);
            return Ok(());
        }
        if head_len > from {
            return catch_up_fast_append(shared, inner, group, from, head_len);
        }
        // head_len < from cannot happen under an unchanged epoch;
        // fall through to the full path defensively.
    }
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
        || !is_prefix_of_state(&inner.state, &disk_manifest.segments)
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
                scan_segment_upto(shared, inner, seg_idx, &name, offset, head_len)?
            }
            // DB-7: never unbounded-scan the active (last) segment.
            // Without a published committed head for it, frames at
            // the physical end may be written but not yet synced;
            // applying them could resurrect a transaction the writer
            // rolls back (and poison cache/verified keys at the
            // reused offset). Closed segments are immutable and were
            // synced before rotation stored their manifest entry, so
            // a full scan of those is safe. The next catch-up with a
            // published head (or after rotation closes it) applies
            // the held-back frames.
            None if seg_idx == active_idx => break,
            None => crate::segment::scan_frames_fast(&shared.dir.join(&name), offset)?,
        };
        let crate::segment::ScanOutcome {
            frames: scanned_frames,
            end: scan_end,
            valid_len: scan_valid_len,
            ..
        } = outcome;
        apply_scanned_frames(shared, inner, seg_idx, &name, scanned_frames)?;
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

/// True when our mirrored segment names are a prefix of the
/// on-disk manifest's (allocation-free comparison).
fn is_prefix_of_state(state: &crate::state::State, full: &[String]) -> bool {
    full.len() >= state.segments.len()
        && state
            .segments
            .iter()
            .zip(full.iter())
            .all(|(meta, name)| meta.name == *name)
}

/// Bounded scan of one segment, reusing the cached reader handle
/// when the slot still serves this segment (positioned reads);
/// falls back to opening by path otherwise.
fn scan_segment_upto(
    shared: &DbShared,
    inner: &DbInner,
    seg_idx: usize,
    name: &str,
    offset: u64,
    head_len: u64,
) -> Result<crate::segment::ScanOutcome> {
    if let Some(file) = shared.seg_reader_file(&inner.state, seg_idx) {
        let file_len = file.metadata().map_or(u64::MAX, |m| m.len());
        return crate::segment::scan_frames_upto_file(&file, file_len, offset, head_len);
    }
    scan_frames_upto(&shared.dir.join(name), offset, head_len)
}

/// Apply scanned frames in txid order past the applied head,
/// advancing `applied_upto` and segment live accounting exactly
/// like the inline loop this replaces.
fn apply_scanned_frames(
    shared: &DbShared,
    inner: &mut DbInner,
    seg_idx: usize,
    name: &str,
    frames: Vec<crate::segment::ScannedFrame>,
) -> Result<()> {
    for frame in frames {
        if frame.txid <= inner.state.last_txid {
            return Err(Error::Corruption {
                segment: name.to_string(),
                offset: frame.offset,
            });
        }
        let (frame_offset, frame_len, txid) = (frame.offset, frame.frame_len, frame.txid);
        apply_peer_frame(shared, inner, frame, seg_idx)?;
        inner.state.last_txid = txid;
        inner.appended_since_snapshot += frame_len;
        let offset = frame_offset + frame_len;
        inner.state.applied_segment = seg_idx;
        inner.state.applied_offset = offset;
        if let Some(meta) = inner.state.segments.get_mut(seg_idx) {
            meta.len = offset;
        }
    }
    Ok(())
}

/// Epoch-fast-path append catch-up: scan and apply peer frames in
/// the active segment between `from` and the published head length
/// (see `catch_up_inner_once`). TornTail here means the published
/// head raced a rotation we did not take the fast path for; the
/// frames scanned so far are complete and ordered, the rest is
/// picked up by the next catch-up.
fn catch_up_fast_append(
    shared: &DbShared,
    inner: &mut DbInner,
    group: &mut GroupInner,
    from: u64,
    head_len: u64,
) -> Result<()> {
    let seg_idx = inner.state.applied_segment;
    let name = inner.state.segments[seg_idx].name.clone();
    let outcome = scan_segment_upto(shared, inner, seg_idx, &name, from, head_len)?;
    let crate::segment::ScanOutcome {
        frames,
        end,
        valid_len,
        ..
    } = outcome;
    apply_scanned_frames(shared, inner, seg_idx, &name, frames)?;
    match end {
        crate::segment::ScanEnd::Eof => {
            if let Some(meta) = inner.state.segments.get_mut(seg_idx) {
                meta.len = valid_len;
            }
        }
        crate::segment::ScanEnd::TornTail { .. } => {}
        crate::segment::ScanEnd::Corrupt { at } => {
            return Err(Error::Corruption {
                segment: name,
                offset: at,
            });
        }
    }
    sync_allocators(inner, group);
    shared.ensure_segment_readers(&inner.state);
    Ok(())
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
    // Two-phase point-index maintenance (T1I): plan first, apply
    // deferred, replay plan after the loop (see
    // `State::apply_index_plan`).
    let plan = inner.state.build_index_plan(
        ops.iter(),
        &locs,
        seg_idx,
        frame_offset,
        frame_len,
        shared.options.inline_max,
    );
    for (op, loc) in ops.into_iter().zip(locs) {
        // Pre-images feed maintainer notification only, and apply
        // gates notification on the observed sets (mirroring
        // `Tx::put_old`): for unobserved tables (the common plain
        // KV case, including the system table) skip materializing
        // old values entirely. A table observed only by name still
        // materializes, because apply promotes it on first sight
        // and then notifies with this pre-image.
        let table_id = op.table_id;
        let observed = table_id != crate::state::SYSTEM_TABLE_ID
            && (inner.observed_tables.contains(&table_id)
                || inner
                    .state
                    .table_name(table_id)
                    .is_some_and(|name| inner.observed_names.contains(name)));
        let fop = match op.kind {
            Kind::Put | Kind::Delete => FrameOp {
                old: if observed {
                    shared.materialize(&inner.state, table_id, &op.key)?
                } else {
                    None
                },
                removed: Vec::new(),
                op,
            },
            Kind::DeletePrefix => {
                let mut removed = Vec::new();
                if observed && let Some(map) = inner.state.data.get(&table_id) {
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
        super::apply::apply_one_owned_deferred(
            shared,
            inner,
            fop,
            loc,
            seg_idx,
            frame_offset,
            frame_len,
        );
    }
    inner.state.apply_index_plan(plan);
    Ok(())
}

/// Full state reload after a peer generation change, with maintainer
/// rebuilds. Only runs when no local generation is in flight.
fn reload(shared: &DbShared, inner: &mut DbInner, group: &mut GroupInner) -> Result<()> {
    // Bound the replay scan by the verified published head so a
    // reload racing peer compactions stays fast (see load_bounded),
    // and run read-only (DB-6): a reload holds no file lock, so it
    // must never truncate the log or rewrite the MANIFEST, even on
    // a repair-opened handle.
    let head = shared
        .seq_full_snapshot()
        .map(|(_, _, seg, len)| (seg as usize, len));
    let outcome = crate::recovery::load_bounded(&shared.dir, &shared.options, false, head, true)?;
    let restore_head = if outcome.snapshot_size > 0 {
        Some(outcome.state.last_txid)
    } else {
        None
    };
    inner.state = outcome.state;
    shared.point_index_pending.store(
        inner.state.point_index_pending,
        std::sync::atomic::Ordering::Relaxed,
    );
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
            // DB-1: isolate rebuild/extractor panics during reload
            // so they cannot unwind a catch-up (or a write tenure
            // whose Phase B triggered the reload) mid-flight.
            if !def.indexes.is_empty() {
                let maintainer = inner.index_maintainer.clone();
                let iter = Box::new(entries.clone().into_iter());
                DbShared::call_guarded(move || maintainer.rebuild(name, iter));
            }
            if !fts_restored {
                let maintainer = inner.fts_maintainer.clone();
                let iter = Box::new(entries.clone().into_iter());
                DbShared::call_guarded(move || maintainer.rebuild(name, iter));
            }
            if !vector_restored {
                let maintainer = inner.vector_maintainer.clone();
                let iter = Box::new(entries.into_iter());
                DbShared::call_guarded(move || maintainer.rebuild(name, iter));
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
        // DB-1: isolate rebuild callback panics (see above).
        let entries = Box::new(entries.into_iter());
        DbShared::call_guarded(move || maintainer.rebuild(name, entries));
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
