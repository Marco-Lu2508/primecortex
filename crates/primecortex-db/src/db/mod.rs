//! Database handle, shared state, and administrative operations.
//!
//! Lock order (never inverted): `admin` → `writer_gate` → file lock
//! (`LOCK`) → `commit_serial` → `group` (Mutex) → `state` (RwLock).
//! Readers take only `group` + `state` (inside catch-up). Group commit
//! details live in `write`/`commit`; catch-up in `catch_up`; the read
//! view in `read`.

pub mod admin;
pub mod apply;
pub mod bulk_apply;
pub mod catch_up;
pub mod commit;
pub mod open_ro;
pub mod read;
pub mod read_batch;
pub mod rotate;
pub mod seqfile;
pub mod tx;
pub mod verify;
pub mod view;
pub mod write;

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, RwLock};

pub use tx::Tx;

use crate::cache::ShardedCache;
use crate::codec::frame::{Op, OpLoc};
use crate::error::{Error, Result};
use crate::lock::ExclusiveLock;
use crate::maintainer::{IndexMaintainer, Maintainer, TableDef};
use crate::manifest::Manifest;
use crate::options::{IoHook, Options};
use crate::state::State;

/// One prepared op inside a group-commit frame, with the pre-image
/// captured at transaction time for maintainer notification.
#[derive(Debug, Clone)]
pub struct FrameOp {
    /// The frame op to encode/apply.
    pub op: Op,
    /// Value before this op (put/delete), if any.
    pub old: Option<Vec<u8>>,
    /// `(key, old value)` pairs removed by a delete-prefix, in key order.
    pub removed: Vec<(Vec<u8>, Vec<u8>)>,
}

/// One encoded transaction frame awaiting group write/apply.
#[derive(Debug)]
pub struct PreparedFrame {
    /// Start offset of this frame inside the group buffer.
    pub start: usize,
    /// Frame length in bytes.
    pub len: usize,
    /// Global monotonic txid (order check only; identity is position).
    pub txid: u64,
    /// Buffer generation this frame belongs to.
    pub generation: u64,
    /// Ops with pre-images.
    pub ops: Vec<FrameOp>,
    /// Estimated encoded size (group cap accounting).
    pub est: usize,
    /// Per-op payload locations from encoding.
    pub locs: Vec<OpLoc>,
    /// Segment name chosen at write time.
    pub seg_name: String,
    /// Frame offset within its segment, chosen at write time.
    pub frame_offset: u64,
    /// Completion channel notified once the group commits or rolls back.
    pub completed: Option<std::sync::mpsc::Sender<std::result::Result<(), String>>>,
    /// Whether this frame's writes were materialized into the
    /// group overlay at queue time. Unmaterialized frames (the
    /// single-writer fast path) are counted in
    /// `GroupInner::unmaterialized_frames` until applied, and
    /// follower closures wait for that count to drain.
    pub overlay_done: bool,
}

/// Fast non-cryptographic hasher (FxHash-style multiply-xor over
/// 8-byte chunks) for the short-lived transaction overlay maps.
/// Overlays are per-transaction scratch space keyed by the
/// caller's own keys and are discarded at commit: worst case for
/// adversarial keys is a slower single transaction, never wrong
/// results (the map still resolves collisions by equality).
/// SipHash measured ~2x the hashing cost on bulk overlays.
/// Public only because [`OverlayMap`] names it in its type.
#[derive(Default)]
pub struct FastHasher(u64);

impl std::hash::Hasher for FastHasher {
    fn finish(&self) -> u64 {
        // SplitMix64-style avalanche: the multiply-xor core alone
        // leaves sequential keys (differing only in trailing
        // bytes) clustered in the low bits hashbrown indexes by
        // (measured 30x bulk slowdown on `k%08d` keys without
        // this). Three multiply-xors restore full-bit spread.
        let mut hash = self.0;
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        hash ^= hash >> 33;
        hash
    }

    fn write(&mut self, bytes: &[u8]) {
        const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;
        let mut hash = self.0;
        let (chunks, remainder) = bytes.as_chunks::<8>();
        for chunk in chunks {
            hash = (hash.rotate_left(5) ^ u64::from_le_bytes(*chunk)).wrapping_mul(SEED);
        }
        if !remainder.is_empty() {
            let mut tail = [0u8; 8];
            tail[..remainder.len()].copy_from_slice(remainder);
            hash = (hash.rotate_left(5) ^ u64::from_le_bytes(tail)).wrapping_mul(SEED);
        }
        self.0 = hash;
    }
}

/// Visible unapplied writes for queued generations, grouped by
/// table: `table_id -> key -> (generation, value)`. Per-table
/// inner maps let transaction reads probe with a borrowed key
/// slice (no owned-key allocation per lookup); hash maps keep
/// bulk-transaction overlay inserts O(1) instead of tree descents.
pub type OverlayMap = BTreeMap<
    u64,
    HashMap<Vec<u8>, (u64, Option<Vec<u8>>), std::hash::BuildHasherDefault<FastHasher>>,
>;

/// In-flight group-commit accumulation (writers encode under this lock).
#[derive(Debug)]
pub struct GroupInner {
    /// Visible-but-unapplied writes: `(table_id, key) -> (generation, value)`.
    pub overlay: OverlayMap,
    /// Tables created by not-yet-applied frames: `(id, name, generation)`.
    pub new_tables: Vec<(u64, String, u64)>,
    /// Next table id to allocate (monotonic, gaps allowed). Allocated
    /// only while this process holds the file lock for a generation, so
    /// ids cannot collide across processes.
    pub next_table_id: u64,
    /// Estimated encoded bytes of queued frames (group size cap).
    pub est_bytes: usize,
    /// Queued/in-flight frames whose writes were NOT materialized
    /// into `overlay` at queue time (single-writer generations).
    /// Follower closures wait on `gen_cond` while this is non-zero
    /// so they never read state missing a queued write; the leader
    /// decrements it as generations apply or roll back.
    pub unmaterialized_frames: usize,
    /// Reusable leader write buffer (encoded frames of one generation).
    pub buf: Vec<u8>,
    /// Reusable payload staging buffer for frame encoding.
    pub scratch: Vec<u8>,
    /// Prepared frames of the current generation.
    pub frames: Vec<PreparedFrame>,
    /// Current buffer generation id.
    pub generation: u64,
    /// A leader is currently writing/applying a taken generation.
    pub leader_active: bool,
    /// A generator thread owns the current file-lock generation
    /// (between writer-gate acquisition and loop end). Followers may
    /// encode only while this is set.
    pub generation_open: bool,
    /// The generator has acquired the exclusive file lock. Followers
    /// wait on the condvar until this is set, guaranteeing their
    /// catch-up + closure run while no peer can commit.
    pub file_held: bool,
    /// The last catch-up of this file-lock tenure was deferred (a
    /// peer generation change could not be reloaded while local
    /// frames were in flight), so `caught_up_in_flock` stays false
    /// and readers must not advance their sequence watermark.
    pub catch_up_deferred: bool,
    /// State was caught up with the on-disk log during the current
    /// file-lock tenure and no peer can commit until the tenure
    /// ends, so later catch-ups in the same tenure can skip the
    /// manifest/segment checks. Cleared at tenure end.
    pub caught_up_in_flock: bool,
}

/// Database state behind the `state` RwLock.
pub struct DbInner {
    /// Replayed/applied in-memory state.
    pub state: State,
    /// Manifest mirror (segment list + generation).
    pub manifest: Manifest,
    /// `(len, mtime)` of MANIFEST as last seen; catch-up re-reads the
    /// file only when this stamp changes.
    pub manifest_stamp: Option<(u64, std::time::SystemTime)>,
    /// Built-in secondary-index maintainer.
    pub index_maintainer: Arc<IndexMaintainer>,
    /// Built-in full-text maintainer.
    pub fts_maintainer: Arc<crate::fts::FtsMaintainer>,
    /// Built-in vector maintainer.
    pub vector_maintainer: Arc<crate::vector::VectorMaintainer>,
    /// Custom maintainers by table name.
    pub maintainers: Vec<(String, Arc<dyn Maintainer>)>,
    /// Table ids with at least one maintainer to notify (a def
    /// with indexes/FTS/vector, or a custom maintainer). Tables
    /// absent here skip maintainer notification entirely — the
    /// common case for plain KV tables. Maintained by
    /// [`DbShared::refresh_observed`] at registration points.
    pub observed_tables: std::collections::HashSet<u64>,
    /// Names of observed tables whose id was not yet known at
    /// registration time (maintainer registered before the table
    /// was created); `apply_one` promotes them to
    /// `observed_tables` on first sight of the id.
    pub observed_names: std::collections::HashSet<String>,
    /// Registered table definitions (for rebuilds after reload).
    pub table_defs: HashMap<String, TableDef>,
    /// Log bytes appended since the last snapshot this process wrote
    /// or loaded (periodic snapshot cadence accounting).
    pub appended_since_snapshot: u64,
    /// Size of the last snapshot written or loaded (0 = none).
    pub last_snapshot_size: u64,
    /// A periodic snapshot became due at an earlier commit and is
    /// armed to be taken after the next commit instead of inside
    /// the triggering commit's maintenance (see `maybe_maintain`).
    pub snapshot_pending: bool,
    /// A recorded snapshot was ignored at load (corrupt or unknown
    /// version); the log replayed in full instead.
    pub snapshot_ignored: bool,
    /// Maintainer blobs from the loaded snapshot awaiting delivery
    /// to maintainers as they register: `(table, ordinal, blob)`.
    pub pending_maintainer_snapshots: Vec<(String, u64, Vec<u8>)>,
    /// Ops replayed after that snapshot, for delivery to restored
    /// maintainers (see [`crate::state::AppliedOp`]).
    pub pending_tail_ops: Vec<crate::state::AppliedOp>,
    /// `last_txid` at the moment the pending blobs/tail were
    /// captured; snapshot restore is only exact while the state
    /// head still equals it (otherwise maintainers rebuild).
    pub maintainer_restore_head: Option<u64>,
}

/// One segment reader slot: a plain file handle (active segment,
/// positioned reads) or a read-only mapping of a closed segment
/// at its logical length (the file handle is retained alongside
/// the mapping for Windows, where the mapping needs it).
pub enum SegReader {
    /// File handle served by positioned reads.
    File(File),
    /// Mapping of a closed (immutable) segment at its logical len.
    Mapped {
        /// The mapping; cloned out for lock-free slicing in reads
        /// outside the readers lock.
        map: Arc<memmap2::Mmap>,
        /// Backing handle kept open for the mapping's lifetime.
        _file: File,
    },
}

/// All shared database state. `Db` clones are cheap `Arc` handles.
pub struct DbShared {
    /// Database directory.
    pub dir: PathBuf,
    /// Open options for this handle.
    pub options: Options,
    /// In-memory state (reads under read lock, writes under write lock).
    pub state: RwLock<DbInner>,
    /// Group-commit accumulation.
    pub group: Mutex<GroupInner>,
    /// Serializes physical write+apply of generations.
    pub commit_serial: Mutex<()>,
    /// Serializes admin operations (define/flush/backup).
    pub admin: Mutex<()>,
    /// Held by the generator thread for a whole file-lock generation
    /// (flock acquisition → encode → write → apply → unlock). Followers
    /// never take it; they encode under the generator's flock instead.
    pub writer_gate: Mutex<()>,
    /// Signalled when `file_held` / generation flags change.
    pub gen_cond: std::sync::Condvar,
    /// Sharded LRU value cache keyed by `ValueRef` identity.
    pub cache: ShardedCache,
    /// Frames whose CRC this process has already verified:
    /// `(segment_idx, frame_offset, frame_len)`. First read of any
    /// value in a frame verifies the whole frame; later values skip
    /// straight to their bytes (a frame must not be re-CRC'd per
    /// value — group frames can hold thousands). Cleared when the
    /// segment layout changes (compaction swap, reload).
    pub verified_frames: Mutex<
        std::collections::HashSet<(usize, u64, u64), std::hash::BuildHasherDefault<FastHasher>>,
    >,
    /// `LOCK` file handle for inter-process locking.
    pub lock_file: File,
    /// Shared commit-sequence mapping (`COMMITSEQ`), when the
    /// platform/filesystem supports it. `None` disables the fast
    /// catch-up checks (every read runs the full scan checks).
    pub(crate) seq_file: Option<seqfile::SeqFile>,
    /// `(epoch, seq)` pair this handle's applied state is known to
    /// match; valid only when `seq_seen_valid` is set.
    pub seq_seen_epoch: AtomicU64,
    /// `seq` half of the seen pair (see `seq_seen_epoch`).
    pub seq_seen_seq: AtomicU64,
    /// Whether the seen pair is meaningful (sequence file present
    /// and a sync completed since open).
    pub seq_seen_valid: AtomicBool,
    /// Mirror of `state.point_index_pending` for the read fast
    /// path: while true, `Db::read` takes the write lock once to
    /// rebuild the deferred snapshot-load point index (T1I).
    /// Only ever cleared under the state write lock after
    /// checking the state flag (a stale `true` costs one check).
    pub point_index_pending: AtomicBool,
    /// Cached append handle for the active segment, reused across
    /// commit generations (name-checked on take: a rotation or
    /// rollback that changed the active segment reopens instead
    /// of writing through a stale handle). The `u64` is the
    /// zero-written allocation high-water mark of that segment
    /// (see `rotate::ensure_zero_ahead`); it is only meaningful
    /// alongside its file handle and is forgotten whenever the
    /// handle is.
    pub writer_file: Mutex<Option<(String, File, u64)>>,
    /// Read handles for segment files, indexed by segment position:
    /// slot `i` serves `state.segments[i]` (name-checked on use, so
    /// a layout change without a clear reopens instead of reading
    /// the wrong file). Closed segments (all but the active last)
    /// are memory-mapped at their logical length since T1F; the
    /// active segment always uses a file handle + `pread` because
    /// appends may still land in it. Mappings are dropped by
    /// [`Self::clear_segment_readers`] on every layout change
    /// (compaction swaps, reloads) before old segment files are
    /// unlinked — required on Windows, where unlinking a mapped
    /// file fails. Repair truncation at open runs under the
    /// exclusive lock with no mappings in the repairing process;
    /// peer mappings to a truncated segment are invalidated for
    /// peers by the epoch bump published at open (their next read
    /// reloads and unmaps), but a peer concurrently reading the
    /// truncated tail is the operator's responsibility (stop peers
    /// before a repair open).
    pub seg_readers: Mutex<Vec<Option<(String, SegReader)>>>,
    /// Segment count the reader slots were last ensured for (0 =
    /// not ensured / just cleared): lets the read path skip the
    /// reader mutex entirely when slots already cover the state.
    pub seg_reader_slots: AtomicUsize,
    /// Bytes dropped by recovery during `open` (torn tail or repair).
    pub repaired_bytes: u64,
    /// Commits delayed by the hard-watermark writer throttle.
    pub throttled_commits: AtomicU64,
    /// Compactions completed by this handle.
    pub compactions: AtomicU64,
    /// Snapshots written by this handle.
    pub snapshots_taken: AtomicU64,
}

/// CortexDB handle. Cloneable; all clones share one database.
#[derive(Clone)]
pub struct Db {
    shared: Arc<DbShared>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").field("dir", &self.shared.dir).finish()
    }
}

/// Point-in-time counters returned by [`Db::stats`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// Current generation.
    pub generation: u64,
    /// Number of segment files.
    pub segments: usize,
    /// Total valid segment bytes.
    pub total_bytes: u64,
    /// Encoded bytes belonging to live records.
    pub live_bytes: u64,
    /// `total_bytes - live_bytes`.
    pub dead_bytes: u64,
    /// Live keys across all tables (including `__tables`).
    pub keys: usize,
    /// Registered tables (including `__tables` once created).
    pub tables: usize,
    /// Highest txid applied by this process.
    pub last_txid: u64,
    /// Active segment length in bytes.
    pub active_segment_bytes: u64,
    /// Cached file-backed values.
    pub cache_entries: usize,
    /// Cached value bytes.
    pub cache_bytes: u64,
    /// Bytes dropped by recovery at open.
    pub repaired_bytes: u64,
    /// Approximate resident bytes of full-text inverted indexes.
    pub fts_bytes: u64,
    /// Approximate resident bytes of stored vectors.
    pub vector_bytes: u64,
    /// Values rejected from vector indexing for wrong dimensionality.
    pub vector_wrong_dims: u64,
    /// Values rejected from vector indexing as zero/non-finite vectors.
    pub vector_zero_vectors: u64,
    /// A recorded snapshot was ignored at load (corrupt/unknown
    /// version) and the full log replayed instead.
    pub snapshot_ignored: bool,
    /// Segment files awaiting deletion (manifest trash list).
    pub trash_files: usize,
    /// Commits delayed by the hard-watermark writer throttle.
    pub throttled_commits: u64,
    /// Compactions completed by this handle.
    pub compactions: u64,
    /// Snapshots written by this handle.
    pub snapshots_taken: u64,
    /// Size of the last snapshot written or loaded (0 = none).
    pub last_snapshot_bytes: u64,
    /// Log bytes appended since that snapshot.
    pub bytes_since_snapshot: u64,
}

/// Validate a user table name (system tables use the `__` prefix).
/// The migration marker table `__migration` is the one reserved name
/// embedders may write (additive: it was rejected before, existing
/// names keep their validation).
pub(crate) fn validate_table_name(name: &str) -> Result<()> {
    if name.is_empty() || (name.starts_with("__") && name != "__migration") {
        return Err(Error::InvalidTable(name.to_string()));
    }
    Ok(())
}

/// `(len, mtime)` stamp of the MANIFEST file, if present.
pub(crate) fn manifest_stamp_of(dir: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::metadata(dir.join("MANIFEST")).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

impl DbShared {
    pub(crate) fn lock_state_write(&self) -> std::sync::RwLockWriteGuard<'_, DbInner> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn lock_state_read(&self) -> std::sync::RwLockReadGuard<'_, DbInner> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn lock_group(&self) -> std::sync::MutexGuard<'_, GroupInner> {
        self.group.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn lock_serial(&self) -> std::sync::MutexGuard<'_, ()> {
        self.commit_serial.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn lock_admin(&self) -> std::sync::MutexGuard<'_, ()> {
        self.admin.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn lock_gate(&self) -> std::sync::MutexGuard<'_, ()> {
        self.writer_gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn hook(&self) -> Option<&dyn IoHook> {
        self.options.io_hook.as_deref()
    }

    /// Run a maintainer/extractor callback isolated from tenure
    /// state (DB-1): a panicking callback is swallowed so the
    /// commit/apply it was observing still completes consistently.
    /// The maintainer's own structures may lag until the next
    /// rebuild (define/reload), which is recoverable; a wedged
    /// writer tenure holding the flock forever is not.
    pub(crate) fn call_guarded<F>(f: F)
    where
        F: FnOnce(),
    {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    }

    /// [`Self::call_guarded`] for callbacks returning a verdict
    /// (snapshot restore): a panic declines the restore, so the
    /// caller rebuilds from values instead.
    pub(crate) fn call_guarded_bool<F>(f: F) -> bool
    where
        F: FnOnce() -> bool,
    {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(false)
    }

    /// Refresh the cheap MANIFEST stamp after a load/store.
    pub(crate) fn refresh_stamp(&self, inner: &mut DbInner) {
        inner.manifest_stamp = manifest_stamp_of(&self.dir);
    }

    /// Current `(epoch, seq)` pair from the shared sequence file.
    pub(crate) fn seq_snapshot(&self) -> Option<(u64, u64)> {
        self.seq_file.as_ref().map(seqfile::SeqFile::load)
    }

    /// Verified `(epoch, seq, seg, seg_len)` head snapshot, when
    /// the sequence file supports it and the read is not torn.
    pub(crate) fn seq_full_snapshot(&self) -> Option<(u64, u64, u64, u64)> {
        self.seq_file
            .as_ref()
            .and_then(seqfile::SeqFile::load_full_verified)
    }

    /// Take the cached append handle for `segment_name`, opening a
    /// fresh one when the cache holds a different segment (or
    /// nothing). Returns the handle plus its zero-written
    /// allocation high-water mark when the cached handle was
    /// reused (`None` after a fresh open: the caller seeds the
    /// mark from the segment's logical length). The leader stores
    /// it back via [`Self::store_append_handle`] on success. The
    /// handle is positioned-read/write (never `O_APPEND`):
    /// preallocated segments hold a zero tail past the logical
    /// end, so the leader writes at explicit offsets.
    pub(crate) fn take_append_handle(&self, segment_name: &str) -> Result<(File, Option<u64>)> {
        let mut slot = self.writer_file.lock().unwrap_or_else(|e| e.into_inner());
        match slot.take() {
            Some((name, file, allocated)) if name == segment_name => Ok((file, Some(allocated))),
            _ => Ok((
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(self.dir.join(segment_name))?,
                None,
            )),
        }
    }

    /// Return an append handle to the cache for the next generation.
    pub(crate) fn store_append_handle(&self, segment_name: String, file: File, allocated: u64) {
        let mut slot = self.writer_file.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some((segment_name, file, allocated));
    }

    /// Whether applied state is known to match the shared sequence
    /// (no peer commit or layout change since the last sync): the
    /// read fast path. False when sequence support is absent.
    pub(crate) fn seq_matches_seen(&self) -> bool {
        if !self
            .seq_seen_valid
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return false;
        }
        match self.seq_snapshot() {
            Some((epoch, seq)) => {
                epoch
                    == self
                        .seq_seen_epoch
                        .load(std::sync::atomic::Ordering::Relaxed)
                    && seq == self.seq_seen_seq.load(std::sync::atomic::Ordering::Relaxed)
            }
            None => false,
        }
    }

    /// Record the sequence pair applied state now matches.
    pub(crate) fn seq_mark_seen(&self, epoch: u64, seq: u64) {
        self.seq_seen_epoch
            .store(epoch, std::sync::atomic::Ordering::Relaxed);
        self.seq_seen_seq
            .store(seq, std::sync::atomic::Ordering::Relaxed);
        self.seq_seen_valid
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Forget the seen pair (next check runs the full catch-up).
    pub(crate) fn seq_invalidate(&self) {
        self.seq_seen_valid
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Publish a just-applied commit generation: `seq` becomes
    /// `last_txid`, epoch unchanged, head segment/length from
    /// `state`. Caller holds the file lock.
    pub(crate) fn note_commit_seq(&self, state: &State) {
        if let Some(file) = &self.seq_file {
            let epoch = file.load().0;
            file.store_full(
                epoch,
                state.last_txid,
                state.applied_segment as u64,
                state.applied_offset,
            );
            self.seq_mark_seen(epoch, state.last_txid);
        }
    }

    /// Publish a layout change that stores a new MANIFEST without
    /// a commit advancing `seq` (compaction, snapshot record,
    /// rotation, rollback): advance the epoch. Caller holds the
    /// file lock.
    pub(crate) fn note_epoch_bump(&self, state: &State) {
        if let Some(file) = &self.seq_file {
            let pair = file.bump_epoch(
                state.last_txid,
                state.applied_segment as u64,
                state.applied_offset,
            );
            self.seq_mark_seen(pair.0, pair.1);
        }
    }

    /// Recompute whether `table` needs maintainer notification
    /// (its def has indexes/FTS/vector, or a custom maintainer is
    /// registered) and update the observed sets. Called at every
    /// registration point (define, add_maintainer, reload).
    pub(crate) fn refresh_observed(inner: &mut DbInner, table: &str) {
        let has_def = inner.table_defs.get(table).is_some_and(|def| {
            !def.indexes.is_empty() || def.fts.is_some() || def.vector.is_some()
        });
        let has_custom = inner.maintainers.iter().any(|(name, _)| name == table);
        if has_def || has_custom {
            inner.observed_names.insert(table.to_string());
            if let Some(id) = inner.state.table_id(table) {
                inner.observed_tables.insert(id);
            }
        } else {
            inner.observed_names.remove(table);
            if let Some(id) = inner.state.table_id(table) {
                inner.observed_tables.remove(&id);
            }
        }
    }

    /// Ordinal of a maintainer among those registered for `table`
    /// (registration order), matching snapshot blob ordinals.
    pub(crate) fn maintainer_ordinal(inner: &DbInner, table: &str) -> u64 {
        inner
            .maintainers
            .iter()
            .filter(|(name, _)| name == table)
            .count() as u64
    }

    /// Take (consume) the pending snapshot blob for
    /// `(table, ordinal)`, if any.
    pub(crate) fn take_pending(inner: &mut DbInner, table: &str, ordinal: u64) -> Option<Vec<u8>> {
        let pos = inner
            .pending_maintainer_snapshots
            .iter()
            .position(|(t, o, _)| t == table && *o == ordinal)?;
        Some(inner.pending_maintainer_snapshots.remove(pos).2)
    }

    /// Deliver a pending snapshot blob for `(table, ordinal)` to a
    /// maintainer. The blob is consumed whether or not `restore`
    /// accepts it; returns the `restore` verdict (false = rebuild
    /// from values, as when no blob exists).
    pub(crate) fn try_restore_maintainer(
        inner: &mut DbInner,
        table: &str,
        ordinal: u64,
        maintainer: &dyn Maintainer,
    ) -> bool {
        match Self::take_pending(inner, table, ordinal) {
            // DB-1: a panicking restore declines (rebuild follows).
            Some(blob) => Self::call_guarded_bool(|| maintainer.restore(table, &blob)),
            None => false,
        }
    }

    /// Drop a pending blob without delivering it (stale head).
    pub(crate) fn discard_pending(inner: &mut DbInner, table: &str, ordinal: u64) {
        inner
            .pending_maintainer_snapshots
            .retain(|(t, o, _)| !(t == table && *o == ordinal));
    }

    /// Deliver captured post-snapshot ops for `table` to a maintainer
    /// that just restored its snapshot blob, in replay order.
    pub(crate) fn deliver_tail_ops(inner: &DbInner, table: &str, maintainer: &dyn Maintainer) {
        use crate::codec::frame::OpKind;
        for op in &inner.pending_tail_ops {
            if inner.state.table_name(op.table_id) != Some(table) {
                continue;
            }
            match op.kind {
                OpKind::Put => {
                    if let Some(new) = &op.new_value {
                        // DB-1: maintainer callbacks are isolated; a
                        // panic neither aborts tail delivery nor the
                        // caller's catch-up/write tenure.
                        Self::call_guarded(|| {
                            maintainer.on_put(table, &op.key, op.old.as_deref(), new);
                        });
                    }
                }
                OpKind::Delete => {
                    if let Some(old) = &op.old {
                        Self::call_guarded(|| {
                            maintainer.on_delete(table, &op.key, old);
                        });
                    }
                }
                OpKind::DeletePrefix => {
                    Self::call_guarded(|| {
                        maintainer.on_delete_prefix(table, &op.key, &op.removed);
                    });
                }
            }
        }
    }

    /// Total valid log bytes and live bytes across segments.
    pub(crate) fn totals(state: &State) -> (u64, u64) {
        let total: u64 = state.segments.iter().map(|m| m.len).sum();
        let live: u64 = state.segments.iter().map(|m| m.live_bytes).sum();
        (total, live)
    }

    /// Open (and cache) a read handle for every segment in `state`,
    /// ignoring failures. Handles are opened proactively so that a
    /// peer compaction unlinking old segments cannot break reads
    /// through refs resolved just before: on Unix an open fd keeps
    /// the unlinked file readable, and on Windows the delete fails
    /// while held open and lands in the trash list instead. Closed
    /// segments (all but the last) are mapped at their logical
    /// length; a slot holding a file handle for a segment that has
    /// since closed is upgraded to a mapping here.
    pub(crate) fn ensure_segment_readers(&self, state: &State) {
        if self
            .seg_reader_slots
            .load(std::sync::atomic::Ordering::Relaxed)
            == state.segments.len()
        {
            return;
        }
        let mut readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
        readers.resize_with(state.segments.len(), || None);
        for (idx, meta) in state.segments.iter().enumerate() {
            let closed = idx + 1 < state.segments.len();
            let needs = match &readers[idx] {
                None => true,
                Some((name, reader)) => {
                    name != &meta.name || (closed && matches!(reader, SegReader::File(_)))
                }
            };
            if needs && let Some(opened) = self.open_seg_reader(state, idx, meta) {
                readers[idx] = Some(opened);
            }
        }
        self.seg_reader_slots
            .store(state.segments.len(), std::sync::atomic::Ordering::Relaxed);
    }

    /// Clone (dup) of the plain file handle serving segment `idx`
    /// when the reader slot holds one for the segment `state`
    /// names there (the active segment always does; closed
    /// segments are mapped and return `None`). Catch-up scans use
    /// the clone for positioned reads instead of reopening the
    /// segment file per scan. Lock order matches
    /// [`Self::ensure_segment_readers`] (state lock first, then
    /// this mutex); callers hold the state lock.
    pub(crate) fn seg_reader_file(&self, state: &crate::state::State, idx: usize) -> Option<File> {
        let meta = state.segments.get(idx)?;
        let readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
        match readers.get(idx) {
            Some(Some((name, SegReader::File(file)))) if name == &meta.name => {
                file.try_clone().ok()
            }
            _ => None,
        }
    }

    /// Open one segment reader (mapping when `idx` is closed in
    /// `state`, file handle otherwise), ignoring failures via
    /// `None` so callers fall back to opening on demand.
    pub(crate) fn open_seg_reader(
        &self,
        state: &State,
        idx: usize,
        meta: &crate::segment::SegmentMeta,
    ) -> Option<(String, SegReader)> {
        let path = self.dir.join(&meta.name);
        let closed = idx + 1 < state.segments.len();
        if closed
            && let Ok(logical) = usize::try_from(meta.len)
            && logical > 0
            && let Ok(file) = File::open(&path)
        {
            // SAFETY: only closed segments are mapped, and closed
            // segments are immutable under the append protocol (no
            // writer appends to them; rollback/repair truncation
            // unmaps first via clear_segment_readers / runs at open
            // under the exclusive lock). The mapping length is the
            // segment's logical length, never the preallocated
            // physical size. `file` is retained in the slot for the
            // mapping's lifetime (Windows requirement).
            let mapped = unsafe { memmap2::MmapOptions::new().len(logical).map(&file) };
            if let Ok(map) = mapped {
                return Some((
                    meta.name.clone(),
                    SegReader::Mapped {
                        map: Arc::new(map),
                        _file: file,
                    },
                ));
            }
        }
        File::open(&path)
            .ok()
            .map(|file| (meta.name.clone(), SegReader::File(file)))
    }

    /// Drop all cached segment readers and mark them unensured
    /// (segment layout changed meaning).
    pub(crate) fn clear_segment_readers(&self) {
        let mut readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
        readers.clear();
        drop(readers);
        self.seg_reader_slots
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether this frame's CRC was already verified by this process.
    pub(crate) fn frame_verified(&self, key: &(usize, u64, u64)) -> bool {
        self.verified_frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    }

    /// Record a frame as CRC-verified (bounded: clears when full).
    pub(crate) fn mark_frame_verified(&self, key: (usize, u64, u64)) {
        let mut set = self
            .verified_frames
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if set.len() >= 16_384 {
            set.clear();
        }
        set.insert(key);
    }

    /// Forget all verified frames (segment layout changed).
    pub(crate) fn clear_verified_frames(&self) {
        self.verified_frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Catch up regardless of `read_catch_up` (used to retry a read
    /// that hit a stale generation after a peer compaction).
    pub(crate) fn force_catch_up(&self) -> Result<()> {
        let mut group = self.lock_group();
        let mut inner = self.lock_state_write();
        let result = crate::db::catch_up::catch_up_inner(self, &mut inner, &mut group);
        if result.is_ok() {
            // The watermark relation to the shared sequence is
            // unclear after a forced reload; the next read takes
            // the full path once and re-marks it.
            self.seq_invalidate();
        }
        result
    }
}

impl Db {
    /// Open (creating if needed) the database at `dir`.
    ///
    /// Recovery runs under the exclusive `LOCK` file lock so a torn tail
    /// is truncated only while no peer writer is mid-append.
    pub fn open(dir: impl AsRef<Path>, options: Options) -> Result<Db> {
        // E20: read-only opens share the lock and mutate nothing
        // (see `open_ro`); the directory must already exist.
        if options.read_only {
            return Self::open_read_only(dir, options);
        }
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let mut lock_opts = std::fs::OpenOptions::new();
        lock_opts
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        // E19 residue: LOCK is owner-only like the other db files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            lock_opts.mode(0o600);
        }
        let lock_file = lock_opts.open(dir.join("LOCK"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(dir.join("LOCK"), std::fs::Permissions::from_mode(0o600));
        }
        let seq_file = seqfile::SeqFile::open(&dir);
        let (outcome, seq_seen) = {
            let _guard = ExclusiveLock::acquire(&lock_file)?;
            let outcome = crate::recovery::load(&dir, &options, true)?;
            // Reset the shared sequence from the recovered head
            // while still holding the exclusive lock: peers that
            // were mid-read see an epoch mismatch and take the
            // full catch-up path.
            let seen = seq_file.as_ref().map(|file| {
                file.reset(
                    outcome.state.last_txid,
                    outcome.state.applied_segment as u64,
                    outcome.state.applied_offset,
                )
            });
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
                fts_maintainer: Arc::new(crate::fts::FtsMaintainer::new()),
                vector_maintainer: Arc::new(crate::vector::VectorMaintainer::new()),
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

    /// Database directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.shared.dir
    }

    /// Shared internals for crate-internal maintenance modules.
    pub(crate) fn shared_ref(&self) -> &DbShared {
        &self.shared
    }

    /// Bytes dropped by recovery during `open`.
    #[must_use]
    pub fn repaired_bytes(&self) -> u64 {
        self.shared.repaired_bytes
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::hash::{BuildHasher, BuildHasherDefault};

    use super::FastHasher;

    /// Regression pin (T1G): sequential keys must spread across
    /// hashbrown's low-bit bucket index. The un-avalanched
    /// multiply-xor core clustered `k%08d` keys catastrophically
    /// (measured 30x bulk slowdown); `finish()` must avalanche.
    #[test]
    fn fast_hasher_spreads_sequential_keys() {
        let hasher = BuildHasherDefault::<FastHasher>::default();
        let mut buckets = HashSet::new();
        for i in 0..100_000u64 {
            let key = format!("k{i:08}").into_bytes();
            buckets.insert(hasher.hash_one(&key) & 0x1F_FFFF);
        }
        assert!(
            buckets.len() > 90_000,
            "only {} distinct low-21 buckets",
            buckets.len()
        );
    }
}
