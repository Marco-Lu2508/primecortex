//! Segment file naming and frame scanning.
//!
//! Segments are append-only files `seg-GGGGGG-NNNNNN.log` (generation,
//! sequence). [`scan_frames`] parses frames from an offset to EOF and
//! classifies the end: clean EOF, a torn tail (incomplete or bad final
//! frame with no valid frame after it — a crashed write), or corruption
//! (a bad frame with a valid frame chain after it, which a torn write
//! cannot produce).

use std::io::Read;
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
    /// Physical file length observed.
    pub file_len: u64,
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
/// `start..data.len()` runs exactly to EOF. A torn write cannot leave a
/// valid frame after garbage; finding a chain proves damage instead.
fn valid_chain_to_eof(data: &[u8], start: usize) -> bool {
    let mut cand = start;
    while cand < data.len() {
        if let Some((mut pos, _, _, _)) = parse_frame_at(data, cand) {
            let mut ok = true;
            while pos < data.len() {
                match parse_frame_at(data, pos) {
                    Some((next, _, _, _)) => pos = next,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && pos == data.len() {
                return true;
            }
        }
        cand += 1;
    }
    false
}

/// Scan frames in the segment at `path` starting at absolute offset `from`.
pub fn scan_frames(path: &Path, from: u64) -> Result<ScanOutcome> {
    let mut file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    if from > file_len {
        return Ok(ScanOutcome {
            frames: Vec::new(),
            end: ScanEnd::TornTail { at: file_len },
            file_len,
        });
    }
    use std::io::Seek;
    file.seek(std::io::SeekFrom::Start(from))?;
    let mut data = Vec::with_capacity((file_len - from) as usize);
    file.read_to_end(&mut data)?;
    let mut frames = Vec::new();
    let mut pos = 0usize;
    let end = loop {
        let remaining = data.len() - pos;
        if remaining == 0 {
            break ScanEnd::Eof;
        }
        let at = from + pos as u64;
        match parse_frame_at(&data, pos) {
            Some((next, txid, ops, locs)) => {
                frames.push(ScannedFrame {
                    offset: at,
                    frame_len: (next - pos) as u64,
                    txid,
                    ops,
                    locs,
                });
                pos = next;
            }
            None => {
                break if valid_chain_to_eof(&data, pos + 1) {
                    ScanEnd::Corrupt { at }
                } else {
                    ScanEnd::TornTail { at }
                };
            }
        }
    };
    Ok(ScanOutcome {
        frames,
        end,
        file_len,
    })
}
