//! Compaction, snapshot writing, and commit-time maintenance.
//!
//! Compaction runs under the exclusive `LOCK` file lock: live
//! records are rewritten as frames into generation G+1 segments,
//! hints are written for the closed new segments, a snapshot of the
//! new state is stored, the new MANIFEST is swapped in atomically
//! (tmp + `sync_all` + rename + directory fsync), and only then are
//! the old segments deleted. A failed delete lands in the MANIFEST
//! trash list and is retried on the next compaction/open. Any
//! failure before the MANIFEST swap aborts with the new files
//! removed and the old generation untouched.
//!
//! Policy (evaluated at commit time): soft watermark — worst
//! segment at least 25% dead, or total dead above 50%, with the
//! total above `Options::compact_soft_bytes` either way — compacts
//! without blocking readers (it runs after the triggering commit
//! lands, under the admin+gate locks readers never take). Hard
//! watermark — dead bytes above 75% of total with total above
//! `Options::compact_hard_bytes` — throttles writers with a bounded
//! sleep per commit; it never fails a write. `Db::compact()` forces
//! a full compaction.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::codec::frame::{HEADER_LEN, Op, encode_frame_into};
use crate::db::catch_up::catch_up_inner;
use crate::db::{Db, DbInner, DbShared};
use crate::error::{Error, Result};
use crate::hint;
use crate::lock::ExclusiveLock;
use crate::manifest::{Manifest, retry_trash, sync_dir, write_atomic};
use crate::options::{FORMAT_VERSION, Options};
use crate::snapshot::{build_snapshot, encode_snapshot, snapshot_name};
use crate::state::{State, ValueRef};

/// True when the soft watermark fires for `state`: worst segment at
/// least 25% dead, or total dead above 50% — either way the total
/// log must exceed `compact_soft_bytes` (16 MiB by default), so
/// small databases never compact at commit time.
pub(crate) fn soft_needed(state: &State, options: &Options) -> bool {
    let (total, live) = DbShared::totals(state);
    if total <= options.compact_soft_bytes {
        return false;
    }
    let dead = total.saturating_sub(live);
    dead.saturating_mul(100) > total.saturating_mul(50)
        || state
            .segments
            .iter()
            .any(|m| m.len > 0 && m.dead_bytes().saturating_mul(100) >= m.len.saturating_mul(25))
}

/// True when the hard (writer-throttling) watermark fires.
pub(crate) fn hard_needed(state: &State, options: &Options) -> bool {
    let (total, live) = DbShared::totals(state);
    total > options.compact_hard_bytes
        && total.saturating_sub(live).saturating_mul(100) > total.saturating_mul(75)
}

/// True when enough log has been appended since the last snapshot:
/// `max(snapshot_every_bytes, last snapshot size)` (0 disables).
pub(crate) fn snapshot_due(inner: &DbInner, options: &Options) -> bool {
    options.snapshot_every_bytes > 0
        && inner.appended_since_snapshot
            >= options.snapshot_every_bytes.max(inner.last_snapshot_size)
}

fn collect_blobs(inner: &DbInner) -> Vec<(String, u64, Vec<u8>)> {
    let mut ordinals: HashMap<String, u64> = HashMap::new();
    let mut blobs = Vec::new();
    for (name, maintainer) in &inner.maintainers {
        let ordinal = ordinals.entry(name.clone()).or_insert(0);
        if let Some(bytes) = maintainer.snapshot(name) {
            blobs.push((name.clone(), *ordinal, bytes));
        }
        *ordinal += 1;
    }
    blobs
}

fn remove_files(dir: &Path, names: &[String], snapshot: Option<&str>) {
    for name in names {
        let _ = std::fs::remove_file(dir.join(name));
        hint::remove_hint(dir, name);
    }
    if let Some(name) = snapshot {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

fn delete_one(shared: &DbShared, name: &str) -> bool {
    let path = shared.dir.join(name);
    if let Some(hook) = shared.hook()
        && hook.on_delete(&path).is_err()
    {
        return false;
    }
    match std::fs::remove_file(&path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Write a snapshot of the current state and record it in the
/// MANIFEST. Caller holds admin+gate+file locks and has caught up.
pub(crate) fn write_snapshot_locked(shared: &DbShared, inner: &mut DbInner) -> Result<()> {
    let blobs = collect_blobs(inner);
    let data = build_snapshot(&inner.state, inner.manifest.generation, blobs);
    let name = snapshot_name(inner.manifest.generation, inner.state.last_txid);
    let bytes = encode_snapshot(&data);
    write_atomic(&shared.dir, &name, &bytes, shared.hook())?;
    let previous = inner.manifest.snapshot.clone();
    let mut new_manifest = inner.manifest.clone();
    new_manifest.snapshot = Some(name.clone());
    if let Err(e) = new_manifest.store(&shared.dir, shared.hook()) {
        if previous.as_deref() != Some(name.as_str()) {
            let _ = std::fs::remove_file(shared.dir.join(&name));
        }
        return Err(e);
    }
    inner.manifest = new_manifest;
    inner.last_snapshot_size = bytes.len() as u64;
    inner.appended_since_snapshot = 0;
    inner.snapshot_ignored = false;
    shared
        .snapshots_taken
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    shared.refresh_stamp(inner);
    Ok(())
}

/// Catch up under locks already held by the caller pattern: takes
/// group+state briefly. Caller holds admin+gate+file locks.
fn catch_up_locked(shared: &DbShared) -> Result<()> {
    let mut group = shared.lock_group();
    let mut inner = shared.lock_state_write();
    catch_up_inner(shared, &mut inner, &mut group)
}

/// `Db::snapshot()` body: admin+gate+file locks, catch up, write.
pub(crate) fn snapshot_db(db: &Db) -> Result<()> {
    let shared = db.shared_ref();
    let _admin = shared.lock_admin();
    let _gate = shared.lock_gate();
    let _file = ExclusiveLock::acquire(&shared.lock_file)?;
    catch_up_locked(shared)?;
    let mut inner = shared.lock_state_write();
    write_snapshot_locked(shared, &mut inner)
}

/// `Db::compact()` body: admin+gate+file locks, catch up, compact.
pub(crate) fn compact_db(db: &Db) -> Result<()> {
    let shared = db.shared_ref();
    let _admin = shared.lock_admin();
    let _gate = shared.lock_gate();
    let _file = ExclusiveLock::acquire(&shared.lock_file)?;
    catch_up_locked(shared)?;
    let mut inner = shared.lock_state_write();
    compact_locked(shared, &mut inner)
}

/// Post-commit maintenance: compact at the soft watermark, else
/// snapshot when due. Best effort — the triggering commit has
/// already landed, so callers ignore errors here.
pub(crate) fn maybe_maintain(db: &Db) -> Result<()> {
    let shared = db.shared_ref();
    if !shared.options.auto_compact {
        return Ok(());
    }
    let _admin = shared.lock_admin();
    let _gate = shared.lock_gate();
    let _file = ExclusiveLock::acquire(&shared.lock_file)?;
    catch_up_locked(shared)?;
    enum Action {
        Compact,
        Snapshot,
        None,
    }
    let action = {
        let inner = shared.lock_state_read();
        if soft_needed(&inner.state, &shared.options) {
            Action::Compact
        } else if snapshot_due(&inner, &shared.options) {
            Action::Snapshot
        } else {
            Action::None
        }
    };
    let mut inner = shared.lock_state_write();
    match action {
        Action::Compact => compact_locked(shared, &mut inner),
        Action::Snapshot => write_snapshot_locked(shared, &mut inner),
        Action::None => Ok(()),
    }
}

/// Hard-watermark writer throttle: when dead bytes exceed the hard
/// watermark, record the throttle and sleep a bounded time. Never
/// fails; called at the start of every write transaction.
pub(crate) fn throttle_if_needed(db: &Db) {
    let shared = db.shared_ref();
    let throttled = {
        let inner = shared.lock_state_read();
        hard_needed(&inner.state, &shared.options)
    };
    if throttled {
        shared
            .throttled_commits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let ms = shared.options.writer_throttle_ms;
        if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
}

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
