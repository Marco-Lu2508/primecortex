//! Per-segment hint files (`seg-….hint`), written when a segment
//! closes (rotation or compaction) so a cold open can rebuild the
//! index positions from hints instead of decoding whole segments.
//!
//! Format (little-endian, CRC-32C trailer over all preceding bytes):
//! `magic "CDBH" | version u32 | segment_len u64 | entry_count varint |
//! entries* | crc32c u32`; entry: `kind u8 | table_id varint |
//! key_len varint | key | txid varint | value_offset u64 |
//! value_len u64 | record_len u64 | frame_offset u64 | frame_len u64`.
//! Entries mirror segment ops in order (puts, deletes, delete
//! prefixes). A missing/corrupt/stale hint (segment length mismatch)
//! is ignored by the loader, which scans that segment instead. Hint
//! writes never consult the `IoHook`: hints are a rebuildable cache,
//! so a failed hint write must not fail the commit or compaction
//! that closed the segment.

pub mod apply;

pub use apply::{apply_hint, build_hint, load_hint, remove_hint, write_hint};

use crate::codec::crc::crc32c;
use crate::codec::frame::OpKind;
use crate::codec::varint::{decode_u64, encode_u64};
use crate::error::{Error, Result};

/// Hint file format version.
pub const HINT_VERSION: u32 = 1;

const MAGIC: [u8; 4] = *b"CDBH";

/// One hint entry for one segment op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintEntry {
    /// Op kind.
    pub kind: OpKind,
    /// Numeric table id.
    pub table_id: u64,
    /// Key bytes (or prefix for delete-prefix).
    pub key: Vec<u8>,
    /// Transaction id of the containing frame (order check).
    pub txid: u64,
    /// Absolute offset of the value bytes in the segment (0 if none).
    pub value_offset: u64,
    /// Value length in bytes (0 for deletes).
    pub value_len: u64,
    /// Encoded op length in the segment (live accounting).
    pub record_len: u64,
    /// Absolute offset of the containing frame header.
    pub frame_offset: u64,
    /// Total containing frame length.
    pub frame_len: u64,
}

/// Parsed hint file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HintFile {
    /// Segment file length the hint was built for.
    pub segment_len: u64,
    /// Entries in segment order.
    pub entries: Vec<HintEntry>,
}

/// Hint file name for a segment file name.
#[must_use]
pub fn hint_name(segment: &str) -> String {
    match segment.strip_suffix(".log") {
        Some(stem) => format!("{stem}.hint"),
        None => format!("{segment}.hint"),
    }
}

/// Encode a hint file.
#[must_use]
pub fn encode_hint(hint: &HintFile) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&HINT_VERSION.to_le_bytes());
    out.extend_from_slice(&hint.segment_len.to_le_bytes());
    encode_u64(hint.entries.len() as u64, &mut out);
    for entry in &hint.entries {
        out.push(entry.kind as u8);
        encode_u64(entry.table_id, &mut out);
        encode_u64(entry.key.len() as u64, &mut out);
        out.extend_from_slice(&entry.key);
        encode_u64(entry.txid, &mut out);
        out.extend_from_slice(&entry.value_offset.to_le_bytes());
        out.extend_from_slice(&entry.value_len.to_le_bytes());
        out.extend_from_slice(&entry.record_len.to_le_bytes());
        out.extend_from_slice(&entry.frame_offset.to_le_bytes());
        out.extend_from_slice(&entry.frame_len.to_le_bytes());
    }
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

fn read_u64(data: &[u8], pos: &mut usize) -> Option<u64> {
    let bytes = data.get(*pos..*pos + 8)?;
    *pos += 8;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn read_bytes(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len = usize::try_from(decode_u64(data, pos).ok()?).ok()?;
    let end = pos.checked_add(len)?;
    let bytes = data.get(*pos..end)?;
    *pos = end;
    Some(bytes.to_vec())
}

/// Parse and validate a hint file. Any mismatch (bad magic, version,
/// CRC, truncation, unknown kind) is an error the loader treats as
/// "scan the segment instead".
pub fn parse_hint(data: &[u8]) -> Result<HintFile> {
    let corrupt = || Error::Codec("bad hint file".into());
    if data.len() < 4 + 4 + 8 + 1 + 4 {
        return Err(corrupt());
    }
    let (body, crc_bytes) = data.split_at(data.len() - 4);
    let stored = u32::from_le_bytes(crc_bytes.try_into().unwrap_or_default());
    if crc32c(body) != stored || body[..4] != MAGIC {
        return Err(corrupt());
    }
    let version = u32::from_le_bytes(body[4..8].try_into().unwrap_or_default());
    if version != HINT_VERSION {
        return Err(Error::Codec(format!("unsupported hint version {version}")));
    }
    let mut pos = 8usize;
    let segment_len = read_u64(body, &mut pos).ok_or_else(corrupt)?;
    let count = decode_u64(body, &mut pos).map_err(|_| corrupt())?;
    let mut entries = Vec::new();
    for _ in 0..count {
        let kind = match body.get(pos) {
            Some(1) => OpKind::Put,
            Some(2) => OpKind::Delete,
            Some(3) => OpKind::DeletePrefix,
            _ => return Err(corrupt()),
        };
        pos += 1;
        let table_id = decode_u64(body, &mut pos).map_err(|_| corrupt())?;
        let key = read_bytes(body, &mut pos).ok_or_else(corrupt)?;
        let txid = decode_u64(body, &mut pos).map_err(|_| corrupt())?;
        let value_offset = read_u64(body, &mut pos).ok_or_else(corrupt)?;
        let value_len = read_u64(body, &mut pos).ok_or_else(corrupt)?;
        let record_len = read_u64(body, &mut pos).ok_or_else(corrupt)?;
        let frame_offset = read_u64(body, &mut pos).ok_or_else(corrupt)?;
        let frame_len = read_u64(body, &mut pos).ok_or_else(corrupt)?;
        entries.push(HintEntry {
            kind,
            table_id,
            key,
            txid,
            value_offset,
            value_len,
            record_len,
            frame_offset,
            frame_len,
        });
    }
    if pos != body.len() {
        return Err(corrupt());
    }
    Ok(HintFile {
        segment_len,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::{HintEntry, HintFile, encode_hint, hint_name, parse_hint};
    use crate::codec::frame::OpKind;

    #[test]
    fn round_trip_and_reject_corrupt() {
        let hint = HintFile {
            segment_len: 42,
            entries: vec![
                HintEntry {
                    kind: OpKind::Put,
                    table_id: 1,
                    key: b"k".to_vec(),
                    txid: 7,
                    value_offset: 30,
                    value_len: 3,
                    record_len: 6,
                    frame_offset: 12,
                    frame_len: 30,
                },
                HintEntry {
                    kind: OpKind::DeletePrefix,
                    table_id: 1,
                    key: b"s/".to_vec(),
                    txid: 8,
                    value_offset: 0,
                    value_len: 0,
                    record_len: 5,
                    frame_offset: 30,
                    frame_len: 12,
                },
            ],
        };
        let data = encode_hint(&hint);
        assert_eq!(parse_hint(&data).unwrap(), hint);
        let mut bad = data.clone();
        bad[10] ^= 0xFF;
        assert!(parse_hint(&bad).is_err());
        assert_eq!(hint_name("seg-000001-000002.log"), "seg-000001-000002.hint");
    }
}
