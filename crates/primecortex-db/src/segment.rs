//! Segment file naming and frame scanning.
//!
//! Segments are append-only files `seg-GGGGGG-NNNNNN.log` (generation,
//! sequence). Since T1F a segment is created preallocated at the
//! full `segment_bytes` length (one `create_segment_file` call:
//! `create_new` + `set_len` + `sync_all` + directory sync); the
//! *logical* end of the log is the end of the last valid frame and
//! the preallocated tail beyond it reads as zeroes. Writers never
//! use `O_APPEND` on such files: they write at explicit logical
//! offsets, so the physical size never changes after creation
//! (an oversized frame may extend it, once). `SegmentMeta.len` and
//! [`ScanOutcome::valid_len`] always carry the logical end, never
//! the physical file length.
//!
//! T1I: `create_segment_file` also *zero-writes* the first
//! preallocation window (see [`prealloc_window`]) and syncs it, and
//! the commit writer zero-writes further windows ahead of the
//! logical end as it approaches them (see
//! `db::rotate::ensure_zero_ahead`). Measured reason: writing a
//! frame into a sparse hole makes the commit's `fdatasync` carry
//! block-allocation (extent) metadata in its journal transaction
//! (~350 us at 20 KB on the bench host, growing with frame size),
//! while writing into already-allocated, already-written blocks
//! keeps `fdatasync` at the ~140 us journal-commit floor at every
//! size. The zeroed tail is byte-identical to the sparse tail, so
//! the logical format, recovery, and downgrade behaviour below are
//! unchanged; allocated-but-never-framed blocks are lost harmlessly
//! if a crash discards their allocation (the region reads as
//! zeroes either way).
//!
//! [`scan_frames`] parses frames from an offset and classifies the
//! end: clean EOF at the physical end or at a zero tail (the
//! preallocated region past the last frame), a torn tail (incomplete
//! or bad final frame with no valid frame after it — a crashed
//! write), or corruption (a bad frame with a valid frame chain
//! after it, which a torn write cannot produce).
//!
//! Downgrade note (reviewed, not tested against the old binary): a
//! pre-T1F binary treats the zero tail as a torn tail. On the last
//! segment that truncates cleanly to the logical end (data frames
//! intact, preallocation lost); a closed preallocated segment
//! without a covering snapshot reports corruption instead, because
//! the old replay rejects a torn tail in a non-last segment. Opening
//! a preallocated directory with the old binary therefore needs a
//! snapshot covering the closed segments, or truncating their
//! tails to the logical end first.

use std::path::Path;

use crate::codec::crc;
use crate::codec::frame::{HEADER_LEN, MAGIC, MIN_PAYLOAD_LEN, Op, OpLoc, decode_payload};
use crate::error::Result;

/// Format a segment file name for `(generation, seq)`.
#[must_use]
pub fn segment_name(generation: u64, seq: u64) -> String {
    format!("seg-{generation:06}-{seq:06}.log")
}

/// Parse a segment file name into `(generation, seq)`.
#[must_use]
pub fn parse_segment_name(name: &str) -> Option<(u64, u64)> {
    let rest = name.strip_prefix("seg-")?.strip_suffix(".log")?;
    let (generation, seq) = rest.split_once('-')?;
    Some((generation.parse().ok()?, seq.parse().ok()?))
}

/// Maximum zero-written allocation window at the head of a newly
/// created segment (and per ahead-step the writer maintains). The
/// window caps the zero-write + sync cost paid at segment creation
/// (open/rotation/compaction) regardless of `segment_bytes`; the
/// writer extends it in steps as the logical end approaches.
pub(crate) const PREALLOC_WINDOW_BYTES: u64 = 8 * 1024 * 1024;

/// Zero-written allocation window for a segment of
/// `segment_bytes` preallocated length (0 = append-grown, no
/// window). See the module doc for why the blocks must be
/// *written* (not just reserved via `set_len`/`fallocate`):
/// unwritten extents convert at frame-write time and charge the
/// same allocation metadata to that commit's `fdatasync`.
#[must_use]
pub(crate) fn prealloc_window(segment_bytes: u64) -> u64 {
    if segment_bytes == 0 {
        0
    } else {
        segment_bytes.min(PREALLOC_WINDOW_BYTES)
    }
}

/// Create a new segment file at full preallocated length `bytes`
/// (`0` = append-grown, no preallocation) and return its handle
/// positioned at offset 0. The first [`prealloc_window`] bytes are
/// zero-written (allocating their blocks), the size is synced
/// (`sync_all`) and the directory entry is synced before return,
/// so a MANIFEST may reference the segment as soon as this call
/// succeeds and the first frames land in already-allocated blocks.
/// On Unix the file is created `0600`. Every segment creation site
/// goes through here.
pub(crate) fn create_segment_file(dir: &Path, name: &str, bytes: u64) -> Result<std::fs::File> {
    use std::io::{Seek, SeekFrom, Write};
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(dir.join(name))?;
    if bytes > 0 {
        file.set_len(bytes)?;
        let window = prealloc_window(bytes);
        let mut done = 0u64;
        let zeros = vec![0u8; 1024 * 1024];
        while done < window {
            let take = ((window - done) as usize).min(zeros.len());
            file.write_all(&zeros[..take])?;
            done += take as u64;
        }
        file.seek(SeekFrom::Start(0))?;
    }
    file.sync_all()?;
    crate::manifest::sync_dir(dir)?;
    Ok(file)
}

/// List segment files in `dir`, sorted by `(generation, seq)`.
pub fn list_segment_files(dir: &Path) -> Result<Vec<String>> {
    let mut names: Vec<(u64, u64, String)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some((generation, seq)) = parse_segment_name(&name) {
            names.push((generation, seq, name));
        }
    }
    names.sort();
    Ok(names.into_iter().map(|(_, _, name)| name).collect())
}

/// Per-segment byte accounting mirrored in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentMeta {
    /// File name.
    pub name: String,
    /// Valid bytes in the file (after torn-tail truncation).
    pub len: u64,
    /// Encoded bytes belonging to live records.
    pub live_bytes: u64,
}

impl SegmentMeta {
    /// Bytes not belonging to any live record.
    #[must_use]
    pub fn dead_bytes(&self) -> u64 {
        self.len.saturating_sub(self.live_bytes)
    }

    /// Zeroed meta for a newly listed segment.
    #[must_use]
    pub fn new(name: String) -> Self {
        Self {
            name,
            len: 0,
            live_bytes: 0,
        }
    }
}

/// One validated frame found by [`scan_frames`].
#[derive(Debug, Clone)]
pub struct ScannedFrame {
    /// Absolute offset of the frame header in the segment.
    pub offset: u64,
    /// Total frame length including the 12-byte header.
    pub frame_len: u64,
    /// Transaction id from the payload.
    pub txid: u64,
    /// Decoded operations.
    pub ops: Vec<Op>,
    /// Per-op payload-relative locations.
    pub locs: Vec<OpLoc>,
}

/// How a scan terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanEnd {
    /// Ended exactly at EOF.
    Eof,
    /// Bad/incomplete frame at `at` with no valid frame after it:
    /// consistent with a writer that died mid-append.
    TornTail {
        /// Absolute offset of the bad frame.
        at: u64,
    },
    /// Bad frame at `at` with a valid frame chain after it: damage.
    Corrupt {
        /// Absolute offset of the bad frame.
        at: u64,
    },
}

/// Result of [`scan_frames`].
#[derive(Debug)]
pub struct ScanOutcome {
    /// Valid frames in order.
    pub frames: Vec<ScannedFrame>,
    /// Termination classification.
    pub end: ScanEnd,
    /// Physical file length observed (preallocated size or more).
    pub file_len: u64,
    /// Logical end of the log: offset just past the last valid
    /// frame (the offset a bad frame starts at, for torn/corrupt
    /// ends). This, not `file_len`, is a segment's logical length.
    pub valid_len: u64,
}

fn parse_frame_at(data: &[u8], pos: usize) -> Option<(usize, u64, Vec<Op>, Vec<OpLoc>)> {
    let header = HEADER_LEN as usize;
    if data.len() - pos < header || data[pos..pos + 4] != MAGIC {
        return None;
    }
    let payload_len = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
    if (payload_len as u32) < MIN_PAYLOAD_LEN {
        return None;
    }
    let end = pos + header + payload_len;
    if end > data.len() {
        return None;
    }
    let stored_crc = u32::from_le_bytes(data[pos + 8..pos + 12].try_into().ok()?);
    let payload = &data[pos + header..end];
    // CRC covers payload_len ‖ payload (header-inclusive).
    let mut hasher = crc::Crc32c::new();
    hasher.update(&data[pos + 4..pos + 8]);
    hasher.update(payload);
    if hasher.finish() != stored_crc {
        return None;
    }
    let (txid, ops, locs) = decode_payload(payload).ok()?;
    Some((end, txid, ops, locs))
}

/// True when a valid frame chain starting at some offset in
/// `start..data.len()` runs to a clean end (physical EOF or a zero
/// tail). A torn write cannot leave a valid frame after garbage;
/// finding a chain proves damage instead.
pub(super) fn valid_chain_to_eof(data: &[u8], start: usize) -> bool {
    let mut cand = start;
    while cand + 4 <= data.len() {
        if data[cand..cand + 4] == MAGIC
            && let Some((mut pos, _, _, _)) = parse_frame_at(data, cand)
        {
            loop {
                if pos == data.len() || data[pos..].iter().all(|b| *b == 0) {
                    return true;
                }
                match parse_frame_at(data, pos) {
                    Some((next, _, _, _)) => pos = next,
                    None => break,
                }
            }
        }
        cand += 1;
    }
    false
}

mod scan;

pub use scan::{scan_frames, scan_frames_fast, scan_frames_upto, scan_frames_upto_file};
