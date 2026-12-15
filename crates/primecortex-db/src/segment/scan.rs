//! Streamed segment frame scan (see the parent module): parses
//! frames one at a time from positioned reads, stops at the
//! logical end (physical EOF or a preallocated zero tail), and
//! classifies damage only after the streamed parse fails.

use std::path::Path;

use super::{ScanEnd, ScanOutcome, ScannedFrame, valid_chain_to_eof};
use crate::codec::crc;
use crate::codec::frame::{HEADER_LEN, MAGIC, MIN_PAYLOAD_LEN, decode_payload};
use crate::error::Result;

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
/// `from`, up to physical EOF (or a zero tail).
pub fn scan_frames(path: &Path, from: u64) -> Result<ScanOutcome> {
    scan_inner(path, from, None)
}

/// Like [`scan_frames`] but stops at absolute offset `upto` (the
/// publisher-known logical end; catch-up scans a peer's active
/// segment without touching the preallocated zero tail beyond it).
pub fn scan_frames_upto(path: &Path, from: u64, upto: u64) -> Result<ScanOutcome> {
    scan_inner(path, from, Some(upto))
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

fn scan_inner(path: &Path, from: u64, upto: Option<u64>) -> Result<ScanOutcome> {
    let file = std::fs::File::open(path)?;
    let file_len = file.metadata()?.len();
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
            read_at_file(&file, pos, &mut buf)?;
            break if buf.iter().all(|b| *b == 0) {
                ScanEnd::Eof
            } else {
                ScanEnd::TornTail { at: pos }
            };
        }
        let mut header = [0u8; 12];
        read_at_file(&file, pos, &mut header)?;
        if header.iter().all(|b| *b == 0) && remainder_all_zero(&file, pos, effective)? {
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
            read_at_file(&file, pos + header_len as u64, &mut payload)?;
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
            None => break damage_end(&file, pos, effective)?,
        }
    };
    Ok(ScanOutcome {
        valid_len: pos,
        frames,
        end,
        file_len,
    })
}
