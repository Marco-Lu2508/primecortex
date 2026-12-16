//! Shared commit-sequence file (`COMMITSEQ`): the in-process
//! analogue of SQLite's `-shm` index. Two `u64` slots in a
//! page-sized memory-mapped file, visible to every process that has
//! the database open:
//!
//! - slot 0 (`epoch`): bumped whenever the on-disk layout changes
//!   without a commit advancing `last_txid` (compaction, snapshot
//!   record, segment rotation, rollback, open-time reset), so a
//!   reader whose applied state matches both slots knows its
//!   mirrored manifest is current;
//! - slot 1 (`seq`): the `last_txid` of the most recent committed
//!   generation, stored by the commit leader after the frames are
//!   written (and synced, for `Full`) and applied, before the
//!   writers are released.
//! - slots 2/3 (`seg`, `seg_len`): segment index and logical length
//!   of the applied head at that publish (T1F: with preallocated
//!   segments the physical file length no longer tells a reader
//!   where the log ends, so catch-up scans only up to `seg_len`).
//!   Publishers store slots 2/3 before slots 0/1; readers verifying
//!   a full snapshot reload slots 0/1 and accept only a stable pair
//!   (a torn full snapshot falls back to the full catch-up checks,
//!   which never apply active-segment frames past a published head).
//!
//! Readers compare the pair against what they last applied: equal
//! means "nothing new anywhere", and the read takes no write lock
//! and makes no syscall. Any mismatch falls back to the full
//! catch-up scan. The sequence is advisory coherence state only —
//! it is reset from the recovered `last_txid` at every open (under
//! the exclusive file lock), so a stale value after a power loss
//! can only cause one extra catch-up, never a skipped one that
//! matters: equality is only ever reached by a process whose
//! applied state genuinely matches the committed head it saw.

use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Sequence file name inside the database directory.
pub(crate) const SEQ_FILE_NAME: &str = "COMMITSEQ";
/// Mapped size: one page covers both slots on every platform.
const SEQ_FILE_LEN: usize = 4096;
/// Slot holding the layout epoch.
const EPOCH_SLOT: usize = 0;
/// Slot holding the committed `last_txid`.
const SEQ_SLOT: usize = 1;
/// Slot holding the applied head segment index.
const SEG_SLOT: usize = 2;
/// Slot holding the applied head logical segment length.
const SEG_LEN_SLOT: usize = 3;

/// Memory-mapped view of the `COMMITSEQ` file.
pub(crate) struct SeqFile {
    // Kept alive so the mapping's backing file handle stays open
    // for the mapping's lifetime on Windows.
    _file: File,
    map: SeqMap,
}

/// Mutable (writer) or immutable (read-only open) mapping. Loads
/// work on both; stores only ever run on the mutable variant
/// (publishers hold the exclusive lock; a read-only handle never
/// publishes — store entry points are no-ops on the read variant).
enum SeqMap {
    Mut(memmap2::MmapMut),
    Read(memmap2::Mmap),
}

impl std::fmt::Debug for SeqFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeqFile").finish_non_exhaustive()
    }
}

impl SeqFile {
    /// Open (creating and sizing when absent) and map the sequence
    /// file. `None` on any failure: callers fall back to always
    /// running the full catch-up, exactly as before this file
    /// existed.
    pub(crate) fn open(dir: &Path) -> Option<Self> {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        // T1F item 5: created 0600 on Unix (existing file untouched).
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(dir.join(SEQ_FILE_NAME)).ok()?;
        if file.metadata().ok()?.len() < SEQ_FILE_LEN as u64 {
            file.set_len(SEQ_FILE_LEN as u64).ok()?;
        }
        // SAFETY (memmap2 owns the mapping lifetime in `Self`; the
        // file handle is retained alongside it above).
        let map = unsafe { memmap2::MmapMut::map_mut(&file).ok()? };
        Some(Self {
            _file: file,
            map: SeqMap::Mut(map),
        })
    }

    /// Open the existing sequence file read-only (E20): no file is
    /// created or sized, and the mapping is immutable. `None` when
    /// the file is absent or mapping fails — the handle then falls
    /// back to full catch-up checks, exactly as a writer without
    /// sequence support does.
    pub(crate) fn open_readonly(dir: &Path) -> Option<Self> {
        let file = std::fs::File::open(dir.join(SEQ_FILE_NAME)).ok()?;
        if file.metadata().ok()?.len() < SEQ_FILE_LEN as u64 {
            return None;
        }
        // SAFETY (memmap2 owns the mapping lifetime in `Self`; the
        // file handle is retained alongside it above). The mapping
        // is read-only and slots are only loaded through it.
        let map = unsafe { memmap2::Mmap::map(&file).ok()? };
        Some(Self {
            _file: file,
            map: SeqMap::Read(map),
        })
    }

    fn slot(&self, index: usize) -> &AtomicU64 {
        let base = match &self.map {
            SeqMap::Mut(map) => map.as_ptr(),
            SeqMap::Read(map) => map.as_ptr(),
        };
        let ptr = base.wrapping_add(index * 8) as *const AtomicU64;
        // SAFETY: the mapping is page-aligned, so slots at byte
        // offsets 0 and 8 are 8-byte aligned; the file is sized to
        // a full page before mapping and never truncated while
        // mapped (only this module sizes it, before mapping), so
        // both slots always denote initialized file-backed memory.
        // Cross-process access goes through the shared mapping:
        // atomic loads/stores on these slots are the intended
        // communication mechanism between processes.
        unsafe { &*ptr }
    }

    /// Current `(epoch, seq)` pair.
    pub(crate) fn load(&self) -> (u64, u64) {
        (
            self.slot(EPOCH_SLOT).load(Ordering::Acquire),
            self.slot(SEQ_SLOT).load(Ordering::Acquire),
        )
    }

    /// Publish `(epoch, seq, seg, seg_len)`. Callers hold the
    /// exclusive file lock (commit leaders and layout changers), so
    /// stores from two writers cannot interleave. Stores go
    /// seg/len first and epoch/seq last (see module doc).
    pub(crate) fn store_full(&self, epoch: u64, seq: u64, seg: u64, seg_len: u64) {
        // Read-only handles never publish (callers hold the
        // exclusive lock, which a read-only handle never takes);
        // storing through an immutable mapping would fault.
        if matches!(self.map, SeqMap::Read(_)) {
            return;
        }
        self.slot(SEG_SLOT).store(seg, Ordering::Release);
        self.slot(SEG_LEN_SLOT).store(seg_len, Ordering::Release);
        self.slot(SEQ_SLOT).store(seq, Ordering::Release);
        self.slot(EPOCH_SLOT).store(epoch, Ordering::Release);
    }

    /// Verified `(epoch, seq, seg, seg_len)` snapshot: slots 0/1
    /// are loaded before and after slots 2/3 and must be stable,
    /// otherwise the snapshot may tear across a publish and `None`
    /// tells the caller to run the full catch-up checks instead.
    pub(crate) fn load_full_verified(&self) -> Option<(u64, u64, u64, u64)> {
        for _ in 0..8 {
            let epoch = self.slot(EPOCH_SLOT).load(Ordering::Acquire);
            let seq = self.slot(SEQ_SLOT).load(Ordering::Acquire);
            let seg = self.slot(SEG_SLOT).load(Ordering::Acquire);
            let seg_len = self.slot(SEG_LEN_SLOT).load(Ordering::Acquire);
            let epoch2 = self.slot(EPOCH_SLOT).load(Ordering::Acquire);
            let seq2 = self.slot(SEQ_SLOT).load(Ordering::Acquire);
            if epoch == epoch2 && seq == seq2 {
                return Some((epoch, seq, seg, seg_len));
            }
        }
        None
    }

    /// Reset at open (caller holds the exclusive lock): advance the
    /// epoch past anything a previous, possibly crashed, holder
    /// published, and set `seq` to the recovered head. Returns the
    /// stored pair.
    pub(crate) fn reset(&self, seq: u64, seg: u64, seg_len: u64) -> (u64, u64) {
        let (epoch, _) = self.load();
        let pair = (epoch.wrapping_add(1), seq);
        self.store_full(pair.0, pair.1, seg, seg_len);
        pair
    }

    /// Advance the epoch (layout changed without a new commit),
    /// keeping `seq`. Returns the stored pair.
    pub(crate) fn bump_epoch(&self, seq: u64, seg: u64, seg_len: u64) -> (u64, u64) {
        if matches!(self.map, SeqMap::Read(_)) {
            // Unreachable on a read-only handle (see `store_full`);
            // report the observed pair without storing.
            return self.load();
        }
        let (epoch, _) = self.load();
        let pair = (epoch.wrapping_add(1), seq);
        self.store_full(pair.0, pair.1, seg, seg_len);
        pair
    }
}

#[cfg(test)]
mod tests {
    use super::SEQ_FILE_LEN;
    use crate::db::seqfile::SeqFile;

    #[test]
    fn two_mappings_observe_each_others_stores() {
        let dir = std::env::temp_dir().join(format!(
            "pcx3-seqfile-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let a = SeqFile::open(&dir);
        let b = SeqFile::open(&dir);
        if let (Some(a), Some(b)) = (a, b) {
            assert_eq!(a.load(), (0, 0));
            a.store_full(7, 42, 3, 4096);
            assert_eq!(b.load(), (7, 42));
            assert_eq!(b.load_full_verified(), Some((7, 42, 3, 4096)));
            let pair = b.bump_epoch(43, 3, 8192);
            assert_eq!(pair, (8, 43));
            assert_eq!(a.load(), (8, 43));
            let pair = a.reset(100, 0, 0);
            assert_eq!(pair, (9, 100));
            assert_eq!(b.load(), (9, 100));
        }
        // The file is page-sized regardless of mapping support.
        let len = std::fs::metadata(dir.join(crate::db::seqfile::SEQ_FILE_NAME))
            .unwrap()
            .len();
        assert_eq!(len, SEQ_FILE_LEN as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
