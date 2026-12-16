//! Segment-selective compaction: rewrite only the planned closed
//! segments (see `plan_selective` in the parent module), leaving
//! the others untouched. Crash safety follows the same protocol as
//! full compaction: new segment files are written and synced, a
//! snapshot of the candidate state is stored, the new MANIFEST
//! (generation G+1, replacement segment list) is swapped in
//! atomically, and only then are the replaced old segments deleted
//! (failures go to the trash list). Any failure before the swap
//! removes the new files and leaves the old generation untouched.
//! New segments take the replaced segment's position in the list
//! (plus following positions when one segment rewrites to several
//! files); unselected segments keep their names and positions.

use std::collections::HashSet;
use std::fs::File;
use std::io::Write;

use crate::codec::frame::{HEADER_LEN, Op, encode_frame_into};
use crate::db::{DbInner, DbShared};
use crate::error::{Error, Result};
use crate::hint;
use crate::manifest::{Manifest, write_atomic};
use crate::options::FORMAT_VERSION;
use crate::segment::{SegmentMeta, segment_name};
use crate::snapshot::{build_snapshot, encode_snapshot, snapshot_name};
use crate::state::{State, ValueRef};

use super::{chunk_ops, collect_blobs, delete_one, remove_files, retry_trash_persist};

/// One rewritten segment file's metadata while writing.
struct WrittenSegment {
    name: String,
    meta: SegmentMeta,
}

/// Ref updates produced by rewriting: `(table_id, key, new_ref)`
/// where `new_ref.segment` indexes the created-files list.
type RefUpdates = Vec<(u64, Vec<u8>, ValueRef)>;

/// Selective compaction of `plan` (ascending segment indexes).
/// Caller holds admin+gate+file locks and has caught up.
pub(crate) fn selective_locked(
    shared: &DbShared,
    inner: &mut DbInner,
    plan: &[usize],
) -> Result<()> {
    if plan.is_empty() {
        return Ok(());
    }
    let dir = &shared.dir;
    let hook = shared.hook();
    let trash = retry_trash_persist(shared, inner);
    let selected: HashSet<usize> = plan.iter().copied().collect();
    // Collect live records from the selected segments only.
    let mut ops: Vec<Op> = Vec::new();
    let mut table_ids: Vec<u64> = inner.state.data.keys().copied().collect();
    table_ids.sort_unstable();
    for tid in &table_ids {
        if let Some(map) = inner.state.data.get(tid) {
            for (key, value_ref) in map {
                if selected.contains(&value_ref.segment()) {
                    let value = shared.materialize_ref(&inner.state, value_ref)?;
                    ops.push(Op::put(*tid, key.clone(), value));
                }
            }
        }
    }
    let frame_ops = chunk_ops(ops);
    let new_generation = inner.manifest.generation + 1;
    let old_segments = inner.state.segments_names();
    let old_snapshot = inner.manifest.snapshot.clone();
    let written =
        write_selected_segments(shared, &frame_ops, new_generation, inner.state.last_txid);
    let (written, updates, last_txid) = match written {
        Ok(parts) => parts,
        Err(e) => {
            // Files created so far are cleaned by the caller-visible
            // `created` list inside the writer on its error paths;
            // nothing in state has been touched yet.
            return Err(e);
        }
    };
    let created: Vec<String> = written.iter().map(|w| w.name.clone()).collect();
    // Build the candidate state: taken data map updated with the new
    // refs. The ORIGINAL map is kept aside and restored verbatim on
    // any abort below (DB-3): restoring candidate.data instead would
    // leave refs pointing into the just-deleted new segments, in
    // replacement-layout indexes, under the old segment list.
    let original_data = std::mem::take(&mut inner.state.data);
    let mut data = original_data.clone();
    for (tid, key, new_ref) in &updates {
        let new_ref = match new_ref {
            ValueRef::Inline {
                bytes,
                segment,
                record_len,
                offset,
                frame_offset,
                frame_len,
            } => ValueRef::Inline {
                bytes: bytes.clone(),
                segment: new_position(plan, *segment),
                record_len: *record_len,
                offset: *offset,
                frame_offset: *frame_offset,
                frame_len: *frame_len,
            },
            ValueRef::File {
                segment,
                offset,
                len,
                record_len,
                frame_offset,
                frame_len,
            } => ValueRef::File {
                segment: new_position(plan, *segment),
                offset: *offset,
                len: *len,
                record_len: *record_len,
                frame_offset: *frame_offset,
                frame_len: *frame_len,
            },
        };
        data.entry(*tid).or_default().insert(key.clone(), new_ref);
    }
    let (new_names, new_metas, new_applied) = replacement_layout(inner, plan, &written);
    let mut candidate = State::new(&new_names);
    candidate.segments = new_metas;
    candidate
        .tables_by_name
        .clone_from(&inner.state.tables_by_name);
    candidate.tables_by_id.clone_from(&inner.state.tables_by_id);
    candidate.next_table_id = inner.state.next_table_id;
    candidate.last_txid = last_txid;
    candidate.applied_segment = new_applied;
    candidate.applied_offset = inner.state.applied_offset;
    candidate.data = data;
    candidate.rebuild_point_index();
    // Hints for every new segment (all are closed: appends continue
    // in the untouched active segment).
    for name in &created {
        let _ = hint::write_hint(dir, name);
    }
    let blobs = collect_blobs(inner);
    let snap_data = build_snapshot(&candidate, new_generation, blobs);
    let snap_name = snapshot_name(new_generation, candidate.last_txid);
    let snap_bytes = encode_snapshot(&snap_data);
    if let Err(e) = write_atomic(dir, &snap_name, &snap_bytes, hook) {
        inner.state.data = original_data;
        remove_files(dir, &created, None);
        return Err(e);
    }
    let new_manifest = Manifest {
        format_version: FORMAT_VERSION,
        generation: new_generation,
        segments: new_names,
        snapshot: Some(snap_name.clone()),
        trash: trash.clone(),
    };
    if let Err(e) = new_manifest.store(dir, hook) {
        inner.state.data = original_data;
        remove_files(dir, &created, Some(&snap_name));
        return Err(e);
    }
    // Point of no return.
    let replaced: Vec<String> = plan.iter().map(|&i| old_segments[i].clone()).collect();
    inner.state = candidate;
    shared.point_index_pending.store(
        inner.state.point_index_pending,
        std::sync::atomic::Ordering::Relaxed,
    );
    inner.manifest = new_manifest;
    shared.cache.clear();
    shared.clear_verified_frames();
    shared.clear_segment_readers();
    shared.ensure_segment_readers(&inner.state);
    inner.last_snapshot_size = snap_bytes.len() as u64;
    inner.appended_since_snapshot = 0;
    inner.snapshot_ignored = false;
    shared
        .compactions
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    shared
        .snapshots_taken
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    shared.refresh_stamp(inner);
    let mut new_trash = trash;
    for name in &replaced {
        if !delete_one(shared, name) && !new_trash.contains(name) {
            new_trash.push(name.clone());
        }
        hint::remove_hint(dir, name);
    }
    if let Some(old) = &old_snapshot
        && old != &snap_name
    {
        let _ = std::fs::remove_file(dir.join(old));
    }
    if new_trash != inner.manifest.trash {
        inner.manifest.trash = new_trash;
        let _ = inner.manifest.store(dir, hook);
        shared.refresh_stamp(inner);
    }
    // Generation swapped: peers must reload instead of trusting
    // their mirrored segment list.
    shared.note_epoch_bump(&inner.state);
    Ok(())
}

/// Position in the replacement segment list of the `created_index`-th
/// written segment: unselected segments before the first selected one
/// keep their count, then written segments follow in order.
fn new_position(plan: &[usize], created_index: usize) -> usize {
    plan.first().copied().unwrap_or(0) + created_index
}

/// Replacement segment names/metas and the new applied index.
fn replacement_layout(
    inner: &DbInner,
    plan: &[usize],
    written: &[WrittenSegment],
) -> (Vec<String>, Vec<SegmentMeta>, usize) {
    let selected: HashSet<usize> = plan.iter().copied().collect();
    let mut names: Vec<String> = Vec::new();
    let mut metas: Vec<SegmentMeta> = Vec::new();
    let mut new_applied = 0usize;
    let mut written_iter = written.iter();
    for (idx, meta) in inner.state.segments.iter().enumerate() {
        if idx == inner.state.applied_segment {
            new_applied = names.len();
        }
        if selected.contains(&idx) {
            // The written block replaces this position; subsequent
            // selected positions are consumed by the same block, so
            // only the first selected index emits the block.
            if idx == plan[0] {
                for w in written_iter.by_ref() {
                    names.push(w.name.clone());
                    metas.push(w.meta.clone());
                }
            }
        } else {
            names.push(meta.name.clone());
            metas.push(meta.clone());
        }
    }
    (names, metas, new_applied)
}

/// Write rewritten frames into new-generation segment files,
/// rotating at `segment_bytes`. Returns the written segments, ref
/// updates (segment indexes into the written list) and the last
/// txid used. On any error the files created so far are removed.
fn write_selected_segments(
    shared: &DbShared,
    frame_ops: &[Vec<Op>],
    generation: u64,
    base_txid: u64,
) -> Result<(Vec<WrittenSegment>, RefUpdates, u64)> {
    let dir = &shared.dir;
    let hook = shared.hook();
    let mut written: Vec<WrittenSegment> = Vec::new();
    let mut updates: RefUpdates = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut scratch: Vec<u8> = Vec::new();
    let mut txid = base_txid;
    let result = (|| {
        let mut seq: u64 = 0;
        let mut cur_file: Option<File> = None;
        let mut cur_len: u64 = 0;
        for ops in frame_ops {
            buf.clear();
            txid += 1;
            let locs = encode_frame_into(&mut buf, &mut scratch, txid, ops)?;
            let frame_len = buf.len() as u64;
            if cur_file.is_some()
                && cur_len > 0
                && shared.options.segment_bytes > 0
                && cur_len + frame_len > shared.options.segment_bytes
            {
                let name = written
                    .last()
                    .map(|w| w.name.clone())
                    .ok_or_else(|| Error::Codec("no segment to close".into()))?;
                if let Some(hook) = hook {
                    hook.on_sync(&dir.join(&name))?;
                }
                if let Some(file) = &cur_file {
                    file.sync_all()?;
                }
                cur_file = None;
            }
            if cur_file.is_none() {
                let (name, file) = create_next_segment(
                    dir,
                    generation,
                    &mut seq,
                    shared.options.segment_bytes,
                    shared.options.prealloc_initial_bytes,
                    shared.options.prealloc_max_bytes,
                )?;
                written.push(WrittenSegment {
                    name: name.clone(),
                    meta: SegmentMeta::new(name),
                });
                cur_file = Some(file);
                cur_len = 0;
            }
            let cur_idx = written.len() - 1;
            let frame_offset = cur_len;
            let seg_name = written[cur_idx].name.clone();
            if let Some(hook) = hook
                && let Some(result) = hook.on_write(&dir.join(&seg_name), cur_len, &buf)
            {
                result?;
            }
            if let Some(file) = &mut cur_file {
                file.write_all(&buf)?;
            }
            for (op, loc) in ops.iter().zip(locs.iter()) {
                let value = op
                    .value
                    .as_ref()
                    .ok_or_else(|| Error::Codec("selective put without value".into()))?;
                let value_offset = frame_offset + HEADER_LEN + loc.value_offset.unwrap_or_default();
                let new_ref = if value.len() <= shared.options.inline_max {
                    ValueRef::Inline {
                        bytes: value.clone(),
                        segment: cur_idx,
                        record_len: loc.record_len,
                        offset: value_offset,
                        frame_offset,
                        frame_len,
                    }
                } else {
                    ValueRef::File {
                        segment: cur_idx,
                        offset: value_offset,
                        len: value.len() as u64,
                        record_len: loc.record_len,
                        frame_offset,
                        frame_len,
                    }
                };
                updates.push((op.table_id, op.key.clone(), new_ref));
                written[cur_idx].meta.live_bytes += loc.record_len;
            }
            cur_len += frame_len;
            written[cur_idx].meta.len = cur_len;
        }
        if let (Some(file), Some(last)) = (&cur_file, written.last()) {
            if let Some(hook) = hook {
                hook.on_sync(&dir.join(&last.name))?;
            }
            file.sync_all()?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok((written, updates, txid)),
        Err(e) => {
            let names: Vec<String> = written.iter().map(|w| w.name.clone()).collect();
            remove_files(dir, &names, None);
            Err(e)
        }
    }
}

/// Create the next `seg-<generation>-<seq>.log`, skipping sequence
/// numbers whose files already exist (crash leftovers).
fn create_next_segment(
    dir: &std::path::Path,
    generation: u64,
    seq: &mut u64,
    segment_bytes: u64,
    prealloc_initial: u64,
    prealloc_max: u64,
) -> Result<(String, File)> {
    loop {
        *seq += 1;
        let name = segment_name(generation, *seq);
        match crate::segment::create_segment_file(
            dir,
            &name,
            segment_bytes,
            prealloc_initial,
            prealloc_max,
        ) {
            Ok(file) => return Ok((name, file)),
            Err(crate::error::Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}
