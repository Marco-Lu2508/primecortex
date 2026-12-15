//! Streamed segment frame scan (see the parent module): parses
//! frames one at a time from positioned reads, stops at the
//! logical end (physical EOF or a preallocated zero tail), and
//! classifies damage only after the streamed parse fails.

use std::path::Path;

use super::{ScanEnd, ScanOutcome, ScannedFrame, valid_chain_to_eof};
use crate::codec::crc;
use crate::codec::frame::{HEADER_LEN, MAGIC, MIN_PAYLOAD_LEN, decode_payload};
use crate::error::Result;

/// Zero-run length the fast scan variants require before treating
/// a zero header as end-of-log (one `remainder_all_zero` chunk).
/// Preallocated segments are physically 64 MiB of mostly zeros, so
/// a strict all-the-way-to-physical-EOF zero check costs ~1,000
/// positioned reads per open; the writer protocol only ever
/// appends contiguously from the logical end, so a torn frame
/// always shows nonzero bytes in its header, and nonzero garbage
/// beyond this window in the preallocated tail (unreachable by the
/// protocol's own writes) is detected later, when the stricter
/// [`scan_frames`] runs (verify/repair) or when appends reach it.
const ZERO_TAIL_WINDOW: u64 = 65_536;

/// Read `buf.len()` bytes at absolute `offset` (positioned read).
fn read_at_file(file: &std::fs::File, offset: u64, buf: &mut [u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let mut done = 0usize;
        while done < buf.len() {
            let n = file.read_at(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(crate::error::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "short read in segment scan",
                )));
            }
            done += n;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = file;
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)?;
        Ok(())
    }
}

/// True when every byte in `from..end` of `file` is zero, checked
/// in chunks (a preallocated tail is paged zeros; catch-up scans
/// are bounded by the published logical end and never pay this on
/// the active segment).
fn remainder_all_zero(file: &std::fs::File, from: u64, end: u64) -> Result<bool> {
    chunk_all_zero(file, from, end)
}

fn chunk_all_zero(file: &std::fs::File, from: u64, end: u64) -> Result<bool> {
    let mut buf = [0u8; 65536];
    let mut cur = from;
    while cur < end {
        let want = ((end - cur) as usize).min(buf.len());
        read_at_file(file, cur, &mut buf[..want])?;
        if buf[..want].iter().any(|b| *b != 0) {
            return Ok(false);
        }
        cur += want as u64;
    }
    Ok(true)
}

/// Scan frames in the segment at `path` starting at absolute offset
/// `from`, up to physical EOF (or a zero tail). The zero-tail check
/// is strict: every byte to physical EOF must be zero for `Eof`.
pub fn scan_frames(path: &Path, from: u64) -> Result<ScanOutcome> {
    scan_inner(path, from, None, None)
}

/// Like [`scan_frames`] but stops at absolute offset `upto` (the
/// publisher-known logical end; catch-up scans a peer's active
/// segment without touching the preallocated zero tail beyond it).
pub fn scan_frames_upto(path: &Path, from: u64, upto: u64) -> Result<ScanOutcome> {
    scan_inner(path, from, Some(upto), None)
}

/// Fast-path scan for replay/catch-up/hint building: like
/// [`scan_frames`], but a zero header followed by
/// [`ZERO_TAIL_WINDOW`] zero bytes already classifies as the
/// logical end (see the constant's docs for the deferred-detection
/// trade-off). Frame bytes, CRC checks, and damage classification
/// within the window are identical to the strict scan; for any
/// state the writer protocol can produce, outcomes match exactly.
pub fn scan_frames_fast(path: &Path, from: u64) -> Result<ScanOutcome> {
    scan_inner(path, from, None, Some(ZERO_TAIL_WINDOW))
}

fn damage_end(file: &std::fs::File, at: u64, end: u64) -> Result<ScanEnd> {
    let len = usize::try_from(end - at)
        .map_err(|_| crate::error::Error::Codec("segment scan overflow".into()))?;
    let mut data = vec![0u8; len];
    read_at_file(file, at, &mut data)?;
    Ok(if valid_chain_to_eof(&data, 1) {
        ScanEnd::Corrupt { at }
    } else {
        ScanEnd::TornTail { at }
    })
}

fn scan_inner(
    path: &Path,
    from: u64,
    upto: Option<u64>,
    zero_window: Option<u64>,
) -> Result<ScanOutcome> {
    let file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
    scan_inner_file(&file, file_len, from, upto, zero_window)
}

/// Scan frames from an already-open segment handle (catch-up
/// reuses the cached reader handle instead of reopening the file
/// per scan; positioned reads make the shared handle safe).
/// `file_len` is the physical length the caller observed (scans
/// bounded by `upto` never read past it).
pub fn scan_frames_upto_file(
    file: &std::fs::File,
    file_len: u64,
    from: u64,
    upto: u64,
) -> Result<ScanOutcome> {
    scan_inner_file(file, file_len, from, Some(upto), None)
}

fn scan_inner_file(
    file: &std::fs::File,
    file_len: u64,
    from: u64,
    upto: Option<u64>,
    zero_window: Option<u64>,
) -> Result<ScanOutcome> {
    let effective = upto.map_or(file_len, |u| u.min(file_len));
    if from > effective {
        let end = if upto.is_some() {
            ScanEnd::Eof
        } else {
            ScanEnd::TornTail { at: file_len }
        };
        return Ok(ScanOutcome {
            frames: Vec::new(),
            end,
            file_len,
            valid_len: effective,
        });
    }
    let header_len = HEADER_LEN as usize;
    let mut frames = Vec::new();
    let mut pos = from;
    let end = loop {
        if pos == effective {
            break ScanEnd::Eof;
        }
        let remaining = effective - pos;
        if remaining < header_len as u64 {
            let mut buf = vec![0u8; remaining as usize];
            read_at_file(file, pos, &mut buf)?;
            break if buf.iter().all(|b| *b == 0) {
                ScanEnd::Eof
            } else {
                ScanEnd::TornTail { at: pos }
            };
        }
        let mut header = [0u8; 12];
        read_at_file(file, pos, &mut header)?;
        // Strict scans verify zeros to the effective end; fast
        // scans stop after one zero window (see ZERO_TAIL_WINDOW).
        let zero_end = match zero_window {
            Some(window) => effective.min(pos.saturating_add(window)),
            None => effective,
        };
        if header.iter().all(|b| *b == 0) && remainder_all_zero(file, pos, zero_end)? {
            break ScanEnd::Eof;
        }
        let payload_len = u32::from_le_bytes(header[4..8].try_into().unwrap_or_default());
        let frame_end = (header_len as u64)
            .checked_add(u64::from(payload_len))
            .and_then(|n| n.checked_add(pos));
        let parsed = if header[..4] == MAGIC
            && payload_len >= MIN_PAYLOAD_LEN
            && let Some(frame_end) = frame_end.filter(|e| *e <= effective)
        {
            let mut payload = vec![0u8; payload_len as usize];
            read_at_file(file, pos + header_len as u64, &mut payload)?;
            let stored = u32::from_le_bytes(header[8..12].try_into().unwrap_or_default());
            let mut hasher = crc::Crc32c::new();
            hasher.update(&header[4..8]);
            hasher.update(&payload);
            if hasher.finish() == stored {
                decode_payload(&payload)
                    .ok()
                    .map(|(txid, ops, locs)| (frame_end, txid, ops, locs, payload_len as u64))
            } else {
                None
            }
        } else {
            None
        };
        match parsed {
            Some((next, txid, ops, locs, frame_len)) => {
                frames.push(ScannedFrame {
                    offset: pos,
                    frame_len: header_len as u64 + frame_len,
                    txid,
                    ops,
                    locs,
                });
                pos = next;
            }
            None => break damage_end(file, pos, effective)?,
        }
    };
    Ok(ScanOutcome {
        valid_len: pos,
        frames,
        end,
        file_len,
    })
}

#[cfg(test)]
mod tests {
    use super::{ZERO_TAIL_WINDOW, scan_frames, scan_frames_fast};
    use crate::codec::frame::{Op, encode_frame};
    use crate::segment::ScanEnd;

    fn segment_with_tail_garbage(garbage_at: u64) -> (std::path::PathBuf, u64) {
        let dir = std::env::temp_dir().join(format!(
            "pcx5-scan-fast-{}-{}",
            std::process::id(),
            garbage_at
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (frame, _) = encode_frame(7, &[Op::put(1, b"k".to_vec(), b"v".to_vec())]).unwrap();
        let frame_len = frame.len() as u64;
        let mut bytes = frame;
        bytes.resize((garbage_at + 16) as usize, 0);
        bytes[garbage_at as usize] = 0xFF;
        let path = dir.join("seg-000001-000001.log");
        std::fs::write(&path, bytes).unwrap();
        (path, frame_len)
    }

    #[test]
    fn fast_scan_defers_garbage_beyond_zero_window() {
        // Garbage past the fast window: strict scan reports damage,
        // fast scan ends cleanly at the logical end (the garbage is
        // in preallocated tail space no protocol writer addressed).
        let (path, frame_len) = segment_with_tail_garbage(frame_len_probe() + ZERO_TAIL_WINDOW + 1);
        let fast = scan_frames_fast(&path, 0).unwrap();
        assert_eq!(fast.end, ScanEnd::Eof);
        assert_eq!(fast.valid_len, frame_len);
        assert_eq!(fast.frames.len(), 1);
        let strict = scan_frames(&path, 0).unwrap();
        assert_ne!(strict.end, ScanEnd::Eof);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn frame_len_probe() -> u64 {
        let (frame, _) = encode_frame(7, &[Op::put(1, b"k".to_vec(), b"v".to_vec())]).unwrap();
        frame.len() as u64
    }

    #[test]
    fn fast_scan_still_classifies_garbage_inside_window() {
        let (path, frame_len) = segment_with_tail_garbage(frame_len_probe() + 8);
        let fast = scan_frames_fast(&path, 0).unwrap();
        assert_ne!(fast.end, ScanEnd::Eof);
        assert_eq!(fast.valid_len, frame_len);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn fast_scan_clean_zero_tail_is_eof() {
        let dir = std::env::temp_dir().join(format!("pcx5-scan-fast-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (frame, _) = encode_frame(3, &[Op::put(1, b"k".to_vec(), b"v".to_vec())]).unwrap();
        let frame_len = frame.len() as u64;
        let mut bytes = frame;
        bytes.resize(300_000, 0);
        let path = dir.join("seg-000001-000001.log");
        std::fs::write(&path, bytes).unwrap();
        let fast = scan_frames_fast(&path, 0).unwrap();
        assert_eq!(fast.end, ScanEnd::Eof);
        assert_eq!(fast.valid_len, frame_len);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
