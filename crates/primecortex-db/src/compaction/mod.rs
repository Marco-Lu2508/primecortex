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
//! total above `Options::compact_soft_bytes` either way — runs a
//! segment-selective compaction (closed segments at least 25% dead,
//! worst first, bounded by `Options::compact_max_bytes_per_run`)
//! without blocking readers (it runs after the triggering commit
//! lands, under the admin+gate locks readers never take). Hard
//! watermark — dead bytes above 75% of total with total above
//! `Options::compact_hard_bytes` — throttles writers with a bounded
//! sleep per commit; it never fails a write. `Db::compact()` forces
//! a full rewrite of every live record.

pub mod run;
pub mod selective;

pub(crate) use run::compact_locked;
pub(crate) use selective::selective_locked;

use std::collections::HashMap;
use std::path::Path;

use crate::codec::frame::Op;
use crate::db::catch_up::catch_up_inner;
use crate::db::{Db, DbInner, DbShared};
use crate::error::Result;
use crate::hint;
use crate::lock::ExclusiveLock;
use crate::manifest::{retry_trash, write_atomic};
use crate::options::Options;
use crate::snapshot::{build_snapshot, encode_snapshot, snapshot_name};
use crate::state::State;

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
/// `max(snapshot_every_bytes, 4 * last snapshot size)` (0 disables).
/// The 4x term keeps a large bulk window from paying repeated
/// full-index serializations: once a snapshot exists, the next one
/// is due only after four times its own size in new log bytes
/// (steady-state small writers see no change while the last
/// snapshot is smaller than a quarter of the base cadence).
pub(crate) fn snapshot_due(inner: &DbInner, options: &Options) -> bool {
    options.snapshot_every_bytes > 0
        && inner.appended_since_snapshot
            >= options
                .snapshot_every_bytes
                .max(inner.last_snapshot_size.saturating_mul(4))
}

/// Plan a segment-selective compaction run: closed segments (never
/// the active last segment) whose dead ratio is at least 25%, worst
/// (highest dead ratio, then most dead bytes) first, bounded by
/// `Options::compact_max_bytes_per_run` cumulative segment bytes
/// (the single worst segment always runs; 0 = no byte limit).
/// Returns segment indexes in ascending order for the rewrite.
pub(crate) fn plan_selective(state: &State, options: &Options) -> Vec<usize> {
    let closed = state.segments.len().saturating_sub(1);
    let mut candidates: Vec<usize> = (0..closed)
        .filter(|&i| {
            let meta = &state.segments[i];
            meta.len > 0 && meta.dead_bytes().saturating_mul(100) >= meta.len.saturating_mul(25)
        })
        .collect();
    candidates.sort_by(|&a, &b| {
        let (ma, mb) = (&state.segments[a], &state.segments[b]);
        let lhs = mb.dead_bytes().saturating_mul(ma.len);
        let rhs = ma.dead_bytes().saturating_mul(mb.len);
        lhs.cmp(&rhs)
            .then_with(|| mb.dead_bytes().cmp(&ma.dead_bytes()))
    });
    if options.compact_max_bytes_per_run == 0 {
        candidates.sort_unstable();
        return candidates;
    }
    let mut plan: Vec<usize> = Vec::new();
    let mut total: u64 = 0;
    for idx in candidates {
        let len = state.segments[idx].len;
        if !plan.is_empty() && total.saturating_add(len) > options.compact_max_bytes_per_run {
            break;
        }
        plan.push(idx);
        total = total.saturating_add(len);
    }
    plan.sort_unstable();
    plan
}

/// Chunk ops into frames of at most ~1 MiB / 1024 ops.
pub(crate) fn chunk_ops(ops: Vec<Op>) -> Vec<Vec<Op>> {
    let mut frames: Vec<Vec<Op>> = Vec::new();
    let mut cur_est: usize = 0;
    for op in ops {
        let est = op.key.len() + op.value.as_ref().map_or(0, Vec::len) + 16;
        let fits = match frames.last() {
            Some(last) => last.len() < 1024 && cur_est + est <= 1024 * 1024,
            None => false,
        };
        if !fits {
            frames.push(Vec::new());
            cur_est = 0;
        }
        if let Some(last) = frames.last_mut() {
            last.push(op);
        }
        cur_est += est;
    }
    frames
}

/// Retry deferred segment deletions at compaction start, persisting
/// the shrunk trash list. Returns the remaining trash.
pub(crate) fn retry_trash_persist(shared: &DbShared, inner: &mut DbInner) -> Vec<String> {
    let mut trash = inner.manifest.trash.clone();
    if retry_trash(&shared.dir, &mut trash, shared.hook()) {
        inner.manifest.trash = trash.clone();
        let _ = inner.manifest.store(&shared.dir, shared.hook());
        shared.refresh_stamp(inner);
        shared.note_epoch_bump(&inner.state);
    }
    trash
}

fn collect_blobs(inner: &DbInner) -> Vec<(String, u64, Vec<u8>)> {
    let mut ordinals: HashMap<String, u64> = HashMap::new();
    let mut blobs = Vec::new();
    for (name, maintainer) in &inner.maintainers {
        let ordinal = *ordinals.entry(name.clone()).or_insert(0);
        // DB-1: a panicking snapshot callback simply stores no
        // blob; loaders rebuild from values as when absent.
        let bytes =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| maintainer.snapshot(name)))
                .ok()
                .flatten();
        if let Some(bytes) = bytes {
            blobs.push((name.clone(), ordinal, bytes));
        }
        *ordinals.entry(name.clone()).or_insert(0) += 1;
    }
    for (name, bytes) in inner.fts_maintainer.snapshot_all() {
        blobs.push((name, crate::snapshot::FTS_BLOB_ORDINAL, bytes));
    }
    for (name, bytes) in inner.vector_maintainer.snapshot_all() {
        blobs.push((name, crate::snapshot::VECTOR_BLOB_ORDINAL, bytes));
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
    inner.snapshot_pending = false;
    inner.snapshot_ignored = false;
    shared
        .snapshots_taken
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    shared.refresh_stamp(inner);
    // The MANIFEST changed without a commit advancing the
    // sequence: peers must not trust their mirrored snapshot name.
    shared.note_epoch_bump(&inner.state);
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
///
/// A periodic snapshot that first becomes due is only ARMED
/// (`snapshot_pending`) by the triggering commit and taken after
/// the NEXT commit: the triggering commit never pays the
/// full-index serialization (measured ~10% of a 1M-put bulk
/// transaction at scale, and far more at small scales where the
/// snapshot lands inside a short window). Durability is
/// unaffected — snapshots are an open-time accelerator, every
/// frame is already synced per its durability mode before its
/// writer is acked — and open replay grows by at most one
/// commit's frames beyond the cadence threshold. Selective
/// compaction still runs in the triggering commit's maintenance.
pub(crate) fn maybe_maintain(db: &Db) -> Result<()> {
    let shared = db.shared_ref();
    if !shared.options.auto_compact {
        return Ok(());
    }
    // Fast path: decide from the local applied state, without the
    // file lock. Maintenance not due locally costs one read-lock
    // snapshot check per commit instead of a lock + catch-up
    // round trip. A peer commit that makes maintenance due is
    // picked up by the next local commit, whose Phase B catch-up
    // refreshed this state first.
    let (selective_due, snapshot_due_now, snapshot_armed) = {
        let inner = shared.lock_state_read();
        (
            !plan_selective(&inner.state, &shared.options).is_empty(),
            snapshot_due(&inner, &shared.options),
            inner.snapshot_pending,
        )
    };
    if !selective_due && !snapshot_armed {
        if snapshot_due_now {
            // Arm only: the snapshot lands after the next commit.
            let mut inner = shared.lock_state_write();
            inner.snapshot_pending = true;
        }
        return Ok(());
    }
    let _admin = shared.lock_admin();
    let _gate = shared.lock_gate();
    let _file = ExclusiveLock::acquire(&shared.lock_file)?;
    catch_up_locked(shared)?;
    enum Action {
        Selective(Vec<usize>),
        Snapshot,
        None,
    }
    let action = {
        let inner = shared.lock_state_read();
        let plan = if soft_needed(&inner.state, &shared.options) {
            plan_selective(&inner.state, &shared.options)
        } else {
            Vec::new()
        };
        if !plan.is_empty() {
            Action::Selective(plan)
        } else if inner.snapshot_pending && snapshot_due(&inner, &shared.options) {
            // Armed by an earlier commit and still due after
            // catch-up: take it now (after this commit, not the
            // triggering one).
            Action::Snapshot
        } else {
            Action::None
        }
    };
    let mut inner = shared.lock_state_write();
    match action {
        Action::Selective(plan) => selective_locked(shared, &mut inner, &plan),
        Action::Snapshot => write_snapshot_locked(shared, &mut inner),
        Action::None => {
            // No selective work and no armed snapshot to take.
            // Re-evaluate under the write lock: arm a freshly due
            // snapshot for the next commit, or disarm a stale one
            // (a reload reset the cadence counters) so the next
            // due re-arms cleanly instead of snapshotting at once.
            inner.snapshot_pending = snapshot_due(&inner, &shared.options);
            Ok(())
        }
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
