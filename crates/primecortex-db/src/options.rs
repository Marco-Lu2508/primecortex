//! Open options and durability modes.

use std::path::Path;
use std::sync::Arc;

/// Fault-injection seam for writers, used by tests (and available to
/// embedders for chaos testing). Every physical write, sync and manifest
/// rename in the engine passes through the installed hook; the default
/// hook changes nothing.
pub trait IoHook: Send + Sync {
    /// Called before a frame (or frame chunk) is written at `offset` in
    /// `segment`. Return `Some(Err(..))` to fail the write (the hook may
    /// first partially write `data` itself to simulate a torn write);
    /// return `None` for the normal `write_all`.
    fn on_write(&self, _segment: &Path, _offset: u64, _data: &[u8]) -> Option<std::io::Result<()>> {
        None
    }

    /// Called before a segment `sync_all`/`sync_data`. Return `Err` to
    /// fail the sync.
    fn on_sync(&self, _segment: &Path) -> std::io::Result<()> {
        Ok(())
    }

    /// Called before an atomic rename (`MANIFEST` and later, snapshots).
    /// Return `Err` to fail the rename without performing it.
    fn on_rename(&self, _from: &Path, _to: &Path) -> std::io::Result<()> {
        Ok(())
    }

    /// Called before a compaction deletes an old segment file. Return
    /// `Err` to simulate a failed delete (the file is then recorded in
    /// the manifest `trash` list and retried later).
    fn on_delete(&self, _path: &Path) -> std::io::Result<()> {
        Ok(())
    }
}

/// On-disk format version written into `MANIFEST` and segment frames.
pub const FORMAT_VERSION: u32 = 1;

/// Per-commit durability, modelled on SQLite WAL `synchronous` modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Durability {
    /// `sync_data()` on every commit: power-loss safe.
    Full,
    /// No per-commit sync (process-crash safe); sync on rotation,
    /// `flush()` and close. Default, analogous to SQLite `NORMAL`.
    #[default]
    Normal,
}

/// Options for [`crate::Db::open`].
#[derive(Clone)]
pub struct Options {
    /// Rotate the active segment after it grows past this many bytes.
    /// A single frame larger than this still lands in its own segment.
    /// New segments are created preallocated at this length (the
    /// logical log end stays the last frame end); `0` disables both
    /// preallocation and rotation (append-grown, one unbounded
    /// segment — the pre-T1F on-disk shape).
    pub segment_bytes: u64,
    /// Values up to this length are stored inline in the in-memory index.
    pub inline_max: usize,
    /// Byte budget for the bounded LRU value cache (file-backed values).
    /// `0` disables the cache.
    pub cache_bytes: usize,
    /// Per-commit durability mode for this handle.
    pub durability: Durability,
    /// When true, `Db::read` first applies frames other processes appended.
    /// Set false only for single-process hot paths that manage freshness
    /// themselves.
    pub read_catch_up: bool,
    /// When true, recovery truncates at the first bad frame anywhere in
    /// the log (dropping later segments) instead of returning
    /// [`crate::Error::Corruption`]. Repair mode frame-scans every
    /// segment (hint files and snapshot coverage are not trusted),
    /// so middle-segment damage inside hint-covered closed segments
    /// is found here rather than lazily at read. Dropped bytes are
    /// reported via [`crate::Stats::repaired_bytes`]. A torn tail of
    /// the last segment is truncated in both modes.
    pub repair: bool,
    /// Append this many log bytes between index snapshots. A snapshot is
    /// taken after every `max(snapshot_every_bytes, 4 * last snapshot
    /// size)` appended bytes (T1F bulk-window cadence; 0 disables
    /// periodic snapshots; explicit `Db::snapshot` and compaction
    /// still write one).
    pub snapshot_every_bytes: u64,
    /// Optional fault-injection hook consulted at every physical write,
    /// sync and atomic rename. `None` in production.
    pub io_hook: Option<Arc<dyn IoHook>>,
    /// Total log bytes above which the soft compaction watermark can
    /// fire (worst segment at least 25% dead). Default 16 MiB.
    pub compact_soft_bytes: u64,
    /// Total log bytes above which the hard watermark can throttle
    /// writers when dead bytes exceed 75% of the total. Default
    /// 256 MiB.
    pub compact_hard_bytes: u64,
    /// Bounded sleep applied per commit while over the hard watermark.
    /// `0` disables the sleep (the throttle counter still records).
    pub writer_throttle_ms: u64,
    /// When true, commits may trigger soft compaction and periodic
    /// snapshots after they land. Explicit `compact()`/`snapshot()`
    /// always run regardless.
    pub auto_compact: bool,
    /// Open read-only (E20): the database directory must already
    /// exist; the open takes a shared `LOCK` instead of the
    /// exclusive one, creates and modifies no file (no `LOCK` /
    /// `COMMITSEQ` creation, no `MANIFEST` rebuild or store, no
    /// torn-tail truncation, no `COMMITSEQ` reset), and every
    /// mutating operation (`write` puts/deletes,
    /// `flush`, `snapshot`, `compact`, creating a table) returns
    /// [`crate::Error::Unsupported`]. Reads catch up with peer
    /// commits through the read-only reload path. `repair` is
    /// ignored in this mode (recovery never truncates). Multiple
    /// read-only opens may coexist with one writer.
    pub read_only: bool,
    /// Byte budget per automatic (soft-watermark) compaction run:
    /// only closed segments at least 25% dead are rewritten, worst
    /// first, until the cumulative rewritten segment bytes would
    /// exceed this budget (the single worst segment always runs).
    /// `0` means no per-run byte limit. Explicit `Db::compact()`
    /// always rewrites the whole log regardless of this budget.
    pub compact_max_bytes_per_run: u64,
    /// Initial zero-written segment window (T1J; the step
    /// doubles to `prealloc_max_bytes`). `0` = default 256 KiB.
    pub prealloc_initial_bytes: u64,
    /// Maximum zero-ahead window step. `0` = default 8 MiB.
    pub prealloc_max_bytes: u64,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("segment_bytes", &self.segment_bytes)
            .field("inline_max", &self.inline_max)
            .field("cache_bytes", &self.cache_bytes)
            .field("durability", &self.durability)
            .field("read_catch_up", &self.read_catch_up)
            .field("repair", &self.repair)
            .field("snapshot_every_bytes", &self.snapshot_every_bytes)
            .field("io_hook", &self.io_hook.is_some())
            .field("compact_soft_bytes", &self.compact_soft_bytes)
            .field("compact_hard_bytes", &self.compact_hard_bytes)
            .field("writer_throttle_ms", &self.writer_throttle_ms)
            .field("auto_compact", &self.auto_compact)
            .field("read_only", &self.read_only)
            .field("compact_max_bytes_per_run", &self.compact_max_bytes_per_run)
            .field("prealloc_initial_bytes", &self.prealloc_initial_bytes)
            .field("prealloc_max_bytes", &self.prealloc_max_bytes)
            .finish()
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            segment_bytes: 64 * 1024 * 1024,
            inline_max: 512,
            cache_bytes: 64 * 1024 * 1024,
            durability: Durability::Normal,
            read_catch_up: true,
            repair: false,
            snapshot_every_bytes: 32 * 1024 * 1024,
            io_hook: None,
            compact_soft_bytes: 16 * 1024 * 1024,
            compact_hard_bytes: 256 * 1024 * 1024,
            writer_throttle_ms: 2,
            auto_compact: true,
            read_only: false,
            compact_max_bytes_per_run: 32 * 1024 * 1024,
            prealloc_initial_bytes: 0,
            prealloc_max_bytes: 0,
        }
    }
}

impl Options {
    /// Default options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the segment rotation threshold in bytes.
    #[must_use]
    pub fn segment_bytes(mut self, value: u64) -> Self {
        self.segment_bytes = value;
        self
    }

    /// Set the inline value threshold in bytes.
    #[must_use]
    pub fn inline_max(mut self, value: usize) -> Self {
        self.inline_max = value;
        self
    }

    /// Set the value cache budget in bytes.
    #[must_use]
    pub fn cache_bytes(mut self, value: usize) -> Self {
        self.cache_bytes = value;
        self
    }

    /// Set the durability mode.
    #[must_use]
    pub fn durability(mut self, value: Durability) -> Self {
        self.durability = value;
        self
    }

    /// Enable or disable repair-on-open truncation.
    #[must_use]
    pub fn repair(mut self, value: bool) -> Self {
        self.repair = value;
        self
    }

    /// Enable or disable catch-up before reads.
    #[must_use]
    pub fn read_catch_up(mut self, value: bool) -> Self {
        self.read_catch_up = value;
        self
    }

    /// Install a fault-injection hook (tests/embedders).
    #[must_use]
    pub fn io_hook(mut self, hook: Arc<dyn IoHook>) -> Self {
        self.io_hook = Some(hook);
        self
    }

    /// Set the soft compaction watermark total-bytes floor.
    #[must_use]
    pub fn compact_soft_bytes(mut self, value: u64) -> Self {
        self.compact_soft_bytes = value;
        self
    }

    /// Set the hard (writer-throttling) watermark total-bytes floor.
    #[must_use]
    pub fn compact_hard_bytes(mut self, value: u64) -> Self {
        self.compact_hard_bytes = value;
        self
    }

    /// Set the bounded per-commit throttle sleep in milliseconds.
    #[must_use]
    pub fn writer_throttle_ms(mut self, value: u64) -> Self {
        self.writer_throttle_ms = value;
        self
    }

    /// Enable or disable commit-time automatic compaction/snapshots.
    #[must_use]
    pub fn auto_compact(mut self, value: bool) -> Self {
        self.auto_compact = value;
        self
    }

    /// Set the periodic snapshot cadence in appended log bytes.
    #[must_use]
    pub fn snapshot_every_bytes(mut self, value: u64) -> Self {
        self.snapshot_every_bytes = value;
        self
    }

    /// Set the per-run byte budget for automatic segment-selective
    /// compaction (`0` = no per-run limit).
    #[must_use]
    pub fn compact_max_bytes_per_run(mut self, value: u64) -> Self {
        self.compact_max_bytes_per_run = value;
        self
    }

    /// Open read-only: no file is created or modified and every
    /// write returns [`crate::Error::Unsupported`] (see the
    /// `read_only` field docs).
    #[must_use]
    pub fn read_only(mut self, value: bool) -> Self {
        self.read_only = value;
        self
    }

    /// Set `prealloc_initial_bytes` (`0` = default 256 KiB).
    #[must_use]
    pub fn prealloc_initial_bytes(mut self, value: u64) -> Self {
        self.prealloc_initial_bytes = value;
        self
    }

    /// Set `prealloc_max_bytes` (`0` = default 8 MiB).
    #[must_use]
    pub fn prealloc_max_bytes(mut self, value: u64) -> Self {
        self.prealloc_max_bytes = value;
        self
    }
}
