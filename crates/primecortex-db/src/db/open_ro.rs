//! Read-only open (E20): shared-lock load with no file mutation.
//!
//! The directory (and its `LOCK`, `MANIFEST`, segments and
//! `COMMITSEQ`) must already exist — opening a missing database
//! read-only is an error, never a creation. The initial load runs
//! under a shared `LOCK` so no writer generation is in flight
//! while the log replays to its logical end; afterwards the lock
//! is released and freshness comes from the ordinary read-only
//! catch-up reloads (published-head bounded). Nothing here
//! creates, truncates, deletes, stores or resets anything.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, RwLock};

use super::{Db, DbInner, DbShared, GroupInner, manifest_stamp_of};
use crate::cache::ShardedCache;
use crate::error::{Error, Result};
use crate::fts::FtsMaintainer;
use crate::lock::SharedLock;
use crate::maintainer::IndexMaintainer;
use crate::options::Options;
use crate::vector::VectorMaintainer;

impl Db {
    /// Open the existing database at `dir` read-only (see
    /// [`Options::read_only`]). `options.read_only` must be set by
    /// the caller (`Db::open` dispatches here).
    pub(crate) fn open_read_only(dir: impl AsRef<Path>, options: Options) -> Result<Db> {
        let dir = dir.as_ref().to_path_buf();
        if !dir.is_dir() {
            return Err(Error::Corruption {
                segment: "MANIFEST".into(),
                offset: 0,
            });
        }
        // Existing LOCK only: never created, never chmodded. A
        // missing LOCK means this directory was never a database
        // (or was emptied); fail instead of creating lock state.
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .open(dir.join("LOCK"))?;
        let seq_file = super::seqfile::SeqFile::open_readonly(&dir);
        let (outcome, seq_seen) = {
            let _guard = SharedLock::acquire(&lock_file)?;
            // Capture the published pair under the shared lock:
            // no writer can commit or publish while it is held, so
            // the pair describes exactly the log being loaded.
            let seen = seq_file.as_ref().map(|file| file.load());
            let outcome = crate::recovery::load_readonly_open(&dir, &options)?;
            (outcome, seen)
        };
        let stamp = manifest_stamp_of(&dir);
        let point_index_pending = outcome.state.point_index_pending;
        let restore_head = if outcome.snapshot_size > 0 {
            Some(outcome.state.last_txid)
        } else {
            None
        };
        let shared = Arc::new(DbShared {
            group: Mutex::new(GroupInner {
                overlay: BTreeMap::new(),
                new_tables: Vec::new(),
                next_table_id: outcome.state.next_table_id,
                est_bytes: 0,
                unmaterialized_frames: 0,
                buf: Vec::new(),
                scratch: Vec::new(),
                frames: Vec::new(),
                generation: 0,
                leader_active: false,
                generation_open: false,
                file_held: false,
                catch_up_deferred: false,
                caught_up_in_flock: false,
            }),
            state: RwLock::new(DbInner {
                state: outcome.state,
                manifest: outcome.manifest,
                manifest_stamp: stamp,
                index_maintainer: Arc::new(IndexMaintainer::new()),
                fts_maintainer: Arc::new(FtsMaintainer::new()),
                vector_maintainer: Arc::new(VectorMaintainer::new()),
                maintainers: Vec::new(),
                observed_tables: std::collections::HashSet::new(),
                observed_names: std::collections::HashSet::new(),
                table_defs: HashMap::new(),
                appended_since_snapshot: outcome.bytes_since_snapshot,
                last_snapshot_size: outcome.snapshot_size,
                snapshot_pending: false,
                snapshot_ignored: outcome.snapshot_ignored,
                pending_maintainer_snapshots: outcome.maintainer_snapshots,
                pending_tail_ops: outcome.tail_ops,
                maintainer_restore_head: restore_head,
            }),
            commit_serial: Mutex::new(()),
            admin: Mutex::new(()),
            writer_gate: Mutex::new(()),
            gen_cond: std::sync::Condvar::new(),
            cache: ShardedCache::new(options.cache_bytes),
            verified_frames: Mutex::new(std::collections::HashSet::default()),
            seq_file,
            seq_seen_epoch: AtomicU64::new(seq_seen.map_or(0, |(epoch, _)| epoch)),
            seq_seen_seq: AtomicU64::new(seq_seen.map_or(0, |(_, seq)| seq)),
            seq_seen_valid: AtomicBool::new(seq_seen.is_some()),
            point_index_pending: AtomicBool::new(point_index_pending),
            writer_file: Mutex::new(None),
            seg_readers: Mutex::new(Vec::new()),
            seg_reader_slots: AtomicUsize::new(0),
            repaired_bytes: outcome.repaired_bytes,
            throttled_commits: AtomicU64::new(0),
            compactions: AtomicU64::new(0),
            snapshots_taken: AtomicU64::new(0),
            dir,
            options,
            lock_file,
        });
        {
            let inner = shared.lock_state_read();
            shared.ensure_segment_readers(&inner.state);
        }
        Ok(Self { shared })
    }
}
