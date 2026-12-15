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
    /// [`crate::Error::Corruption`]. Dropped bytes are reported via
    /// [`crate::Stats::repaired_bytes`]. A torn tail of the last segment
    /// is truncated in both modes.
    pub repair: bool,
    /// Reserved for the snapshot writer (a later slice): append this many
    /// log bytes between index snapshots. Currently unused; snapshots are
    /// not written yet.
    pub snapshot_every_bytes: u64,
    /// Optional fault-injection hook consulted at every physical write,
    /// sync and atomic rename. `None` in production.
    pub io_hook: Option<Arc<dyn IoHook>>,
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
}
