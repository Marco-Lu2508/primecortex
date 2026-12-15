//! The compaction run itself (see the parent module for policy).

use std::fs::{File, OpenOptions};
use std::io::Write;

use crate::codec::frame::{HEADER_LEN, Op, encode_frame_into};
use crate::db::{DbInner, DbShared};
use crate::error::{Error, Result};
use crate::hint;
use crate::manifest::{Manifest, retry_trash, sync_dir, write_atomic};
use crate::options::FORMAT_VERSION;
use crate::snapshot::{build_snapshot, encode_snapshot, snapshot_name};
use crate::state::{State, ValueRef};

use super::{collect_blobs, delete_one, remove_files};

/// Full compaction. Caller holds admin+gate+file locks and has
/// caught up with no local generation in flight.
pub(crate) fn compact_locked(shared: &DbShared, inner: &mut DbInner) -> Result<()> {
    let dir = &shared.dir;
    let hook = shared.hook();
    // Retry deferred deletions first; persist the shrunk list even
    // if the compaction itself later aborts.
    let mut trash = inner.manifest.trash.clone();
    if retry_trash(dir, &mut trash, hook) {
        inner.manifest.trash = trash.clone();
        let _ = inner.manifest.store(dir, hook);
        shared.refresh_stamp(inner);
    }
    // Collect live records (materializing verifies lazy frame CRCs).
    let mut ops: Vec<Op> = Vec::new();
    let mut table_ids: Vec<u64> = inner.state.data.keys().copied().collect();
    table_ids.sort_unstable();
    for tid in &table_ids {
        if let Some(map) = inner.state.data.get(tid) {
            for (key, value_ref) in map {
                let value = shared.materialize_ref(&inner.state, value_ref)?;
                ops.push(Op::put(*tid, key.clone(), value));
            }
        }
    }
    // Chunk ops into frames of at most ~1 MiB / 1024 ops.
    let mut frame_ops: Vec<Vec<Op>> = Vec::new();
    for op in ops {
        let est = op.key.len() + op.value.as_ref().map_or(0, Vec::len) + 16;
        match frame_ops.last_mut() {
            Some(last) if last.len() < 1024 => {
                let cur: usize = last
                    .iter()
                    .map(|o| o.key.len() + o.value.as_ref().map_or(0, Vec::len) + 16)
                    .sum();
                if cur + est <= 1024 * 1024 {
                    last.push(op);
                    continue;
                }
                frame_ops.push(vec![op]);
            }
            _ => frame_ops.push(vec![op]),
        }
    }
    let new_generation = inner.manifest.generation + 1;
    let old_segments = inner.state.segments_names();
    let old_snapshot = inner.manifest.snapshot.clone();
    let mut candidate = State::new(&[]);
    candidate
        .tables_by_name
        .clone_from(&inner.state.tables_by_name);
    candidate.tables_by_id.clone_from(&inner.state.tables_by_id);
    candidate.next_table_id = inner.state.next_table_id;
    candidate.last_txid = inner.state.last_txid;
    let mut created: Vec<String> = Vec::new();
    let write_result = write_new_segments(
        shared,
        &mut candidate,
        &frame_ops,
        new_generation,
        &mut created,
    );
    if let Err(e) = write_result {
        remove_files(dir, &created, None);
        return Err(e);
    }
    if created.is_empty() {
        // No live records: one empty segment keeps a valid log shape.
        let name = crate::segment::segment_name(new_generation, 1);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(&name))?;
        sync_dir(dir)?;
        candidate.register_segment(name.clone());
        created.push(name);
    }
    let last_idx = created.len() - 1;
    candidate.applied_segment = last_idx;
    candidate.applied_offset = candidate.segments[last_idx].len;
    // Hints for closed new segments (best effort; scans fall back).
    for name in created[..last_idx].iter() {
        let _ = hint::write_hint(dir, name);
    }
    // Snapshot of the new state, then the atomic MANIFEST swap.
    let blobs = collect_blobs(inner);
    let data = build_snapshot(&candidate, new_generation, blobs);
    let snap_name = snapshot_name(new_generation, candidate.last_txid);
    let snap_bytes = encode_snapshot(&data);
    if let Err(e) = write_atomic(dir, &snap_name, &snap_bytes, hook) {
        remove_files(dir, &created, None);
        return Err(e);
    }
    let new_manifest = Manifest {
        format_version: FORMAT_VERSION,
        generation: new_generation,
        segments: created.clone(),
        snapshot: Some(snap_name.clone()),
        trash: trash.clone(),
    };
    if let Err(e) = new_manifest.store(dir, hook) {
        remove_files(dir, &created, Some(&snap_name));
        return Err(e);
    }
    // Point of no return: swap in-memory state and drop stale caches
    // (segment indexes/offsets changed meaning).
    inner.state = candidate;
    inner.manifest = new_manifest;
    shared.cache.clear();
    shared
        .seg_readers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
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
    // Delete old generation files; failures go to the trash list.
    let mut new_trash = trash;
    for name in &old_segments {
        if !created.contains(name) && !delete_one(shared, name) && !new_trash.contains(name) {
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
    Ok(())
}

/// Write `frame_ops` as frames into new-generation segments,
/// rotating at `segment_bytes`, filling `candidate` refs/metadata.
/// Every new segment (including the last) is synced before return;
/// the `IoHook` sees each write and sync.
fn write_new_segments(
    shared: &DbShared,
    candidate: &mut State,
    frame_ops: &[Vec<Op>],
    generation: u64,
    created: &mut Vec<String>,
) -> Result<()> {
    let dir = &shared.dir;
    let hook = shared.hook();
    let mut buf: Vec<u8> = Vec::new();
    let mut scratch: Vec<u8> = Vec::new();
    let mut seq: u64 = 0;
    let mut cur_file: Option<File> = None;
    let mut cur_idx = 0usize;
    let mut cur_len: u64 = 0;
    let mut txid = candidate.last_txid;
    for ops in frame_ops {
        buf.clear();
        txid += 1;
        let locs = encode_frame_into(&mut buf, &mut scratch, txid, ops)?;
        let frame_len = buf.len() as u64;
        if cur_file.is_some() && cur_len > 0 && cur_len + frame_len > shared.options.segment_bytes {
            let name = created[cur_idx].clone();
            if let Some(hook) = hook {
                hook.on_sync(&dir.join(&name))?;
            }
            if let Some(file) = &cur_file {
                file.sync_all()?;
            }
            cur_file = None;
        }
        if cur_file.is_none() {
            seq += 1;
            let name = crate::segment::segment_name(generation, seq);
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(&name))?;
            sync_dir(dir)?;
            candidate.register_segment(name.clone());
            cur_idx = created.len();
            created.push(name);
            cur_file = Some(file);
            cur_len = 0;
        }
        let frame_offset = cur_len;
        let seg_name = created[cur_idx].clone();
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
                .ok_or_else(|| Error::Codec("compaction put without value".into()))?;
            let new_ref = if value.len() <= shared.options.inline_max {
                ValueRef::Inline {
                    bytes: value.clone(),
                    segment: cur_idx,
                    record_len: loc.record_len,
                    offset: frame_offset + HEADER_LEN + loc.value_offset.unwrap_or_default(),
                    frame_offset,
                    frame_len,
                }
            } else {
                ValueRef::File {
                    segment: cur_idx,
                    offset: frame_offset + HEADER_LEN + loc.value_offset.unwrap_or_default(),
                    len: value.len() as u64,
                    record_len: loc.record_len,
                    frame_offset,
                    frame_len,
                }
            };
            candidate
                .data
                .entry(op.table_id)
                .or_default()
                .insert(op.key.clone(), new_ref);
            candidate.segments[cur_idx].live_bytes += loc.record_len;
        }
        cur_len += frame_len;
        candidate.segments[cur_idx].len = cur_len;
        candidate.last_txid = txid;
    }
    if let (Some(file), Some(name)) = (&cur_file, created.last()) {
        if let Some(hook) = hook {
            hook.on_sync(&dir.join(name))?;
        }
        file.sync_all()?;
    }
    Ok(())
}
