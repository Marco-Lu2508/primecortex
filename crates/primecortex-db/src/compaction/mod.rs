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

pub mod run;

pub(crate) use run::compact_locked;

use std::collections::HashMap;
use std::path::Path;

use crate::db::catch_up::catch_up_inner;
use crate::db::{Db, DbInner, DbShared};
use crate::error::Result;
use crate::hint;
use crate::lock::ExclusiveLock;
use crate::manifest::write_atomic;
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
