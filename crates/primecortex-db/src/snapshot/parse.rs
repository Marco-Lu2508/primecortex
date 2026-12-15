//! Snapshot parsing (see the parent module for the format layout).

use crate::codec::crc::crc32c;
use crate::codec::varint::decode_u64;
use crate::error::{Error, Result};
use crate::state::ValueRef;

use super::{SNAPSHOT_VERSION, SegmentSnap, SnapshotData};

const MAGIC: [u8; 4] = *b"CDBS";

fn get_name(data: &[u8], pos: &mut usize) -> Option<String> {
    let len = usize::try_from(decode_u64(data, pos).ok()?).ok()?;
    let end = pos.checked_add(len)?;
    let bytes = data.get(*pos..end)?;
    *pos = end;
    String::from_utf8(bytes.to_vec()).ok()
}

fn get_bytes(data: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len = usize::try_from(decode_u64(data, pos).ok()?).ok()?;
    let end = pos.checked_add(len)?;
    let bytes = data.get(*pos..end)?;
    *pos = end;
    Some(bytes.to_vec())
}

fn get_var(data: &[u8], pos: &mut usize) -> Option<u64> {
    decode_u64(data, pos).ok()
}

fn get_ref(data: &[u8], pos: &mut usize) -> Option<ValueRef> {
    let kind = *data.get(*pos)?;
    *pos += 1;
    let segment = usize::try_from(get_var(data, pos)?).ok()?;
    match kind {
        0 => {
            let record_len = get_var(data, pos)?;
            let bytes = get_bytes(data, pos)?;
            Some(ValueRef::Inline {
                bytes,
                segment,
                record_len,
            })
        }
        1 => Some(ValueRef::File {
            segment,
            offset: get_var(data, pos)?,
            len: get_var(data, pos)?,
            record_len: get_var(data, pos)?,
            frame_offset: get_var(data, pos)?,
            frame_len: get_var(data, pos)?,
        }),
        _ => None,
    }
}

/// Parse and validate a snapshot (magic, version, CRC, structure).
pub fn parse_snapshot(data: &[u8]) -> Result<SnapshotData> {
    let bad = || Error::Codec("bad snapshot".into());
    if data.len() < 4 + 4 + 24 + 4 {
        return Err(bad());
    }
    let (body, crc_bytes) = data.split_at(data.len() - 4);
    let stored = u32::from_le_bytes(crc_bytes.try_into().unwrap_or_default());
    if crc32c(body) != stored || body[..4] != MAGIC {
        return Err(bad());
    }
    let version = u32::from_le_bytes(body[4..8].try_into().unwrap_or_default());
    if version != SNAPSHOT_VERSION {
        return Err(Error::Codec(format!(
            "unsupported snapshot version {version}"
        )));
    }
    let fixed = |at: usize| -> Option<u64> {
        Some(u64::from_le_bytes(body.get(at..at + 8)?.try_into().ok()?))
    };
    let generation = fixed(8).ok_or_else(bad)?;
    let last_txid = fixed(16).ok_or_else(bad)?;
    let next_table_id = fixed(24).ok_or_else(bad)?;
    let mut pos = 32usize;
    let applied_segment =
        usize::try_from(get_var(body, &mut pos).ok_or_else(bad)?).map_err(|_| bad())?;
    let applied_offset = get_var(body, &mut pos).ok_or_else(bad)?;
    let seg_count = get_var(body, &mut pos).ok_or_else(bad)?;
    let mut segments = Vec::new();
    for _ in 0..seg_count {
        let name = get_name(body, &mut pos).ok_or_else(bad)?;
        let len = get_var(body, &mut pos).ok_or_else(bad)?;
        let live_bytes = get_var(body, &mut pos).ok_or_else(bad)?;
        segments.push(SegmentSnap {
            name,
            len,
            live_bytes,
        });
    }
    if applied_segment >= segments.len() && !segments.is_empty() {
        return Err(bad());
    }
    let table_count = get_var(body, &mut pos).ok_or_else(bad)?;
    let mut tables = Vec::new();
    for _ in 0..table_count {
        let id = get_var(body, &mut pos).ok_or_else(bad)?;
        let name = get_name(body, &mut pos).ok_or_else(bad)?;
        tables.push((id, name));
    }
    let entry_count = get_var(body, &mut pos).ok_or_else(bad)?;
    let mut entries = Vec::new();
    for _ in 0..entry_count {
        let tid = get_var(body, &mut pos).ok_or_else(bad)?;
        let key = get_bytes(body, &mut pos).ok_or_else(bad)?;
        let value_ref = get_ref(body, &mut pos).ok_or_else(bad)?;
        entries.push((tid, key, value_ref));
    }
    let blob_count = get_var(body, &mut pos).ok_or_else(bad)?;
    let mut maintainer_blobs = Vec::new();
    for _ in 0..blob_count {
        let table = get_name(body, &mut pos).ok_or_else(bad)?;
        let ordinal = get_var(body, &mut pos).ok_or_else(bad)?;
        let blob = get_bytes(body, &mut pos).ok_or_else(bad)?;
        maintainer_blobs.push((table, ordinal, blob));
    }
    if pos != body.len() {
        return Err(bad());
    }
    Ok(SnapshotData {
        generation,
        segments,
        applied_segment,
        applied_offset,
        last_txid,
        next_table_id,
        tables,
        entries,
        maintainer_blobs,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{SNAPSHOT_VERSION, SnapshotData, encode_snapshot};
    use super::parse_snapshot;

    fn sample() -> SnapshotData {
        SnapshotData {
            generation: 3,
            segments: Vec::new(),
            applied_segment: 0,
            applied_offset: 0,
            last_txid: 9,
            next_table_id: 2,
            tables: vec![(1, "t".into())],
            entries: Vec::new(),
            maintainer_blobs: vec![("t".into(), 0, b"blob".to_vec())],
        }
    }

    #[test]
    fn round_trip_and_reject_unknown_version() {
        let data = sample();
        let encoded = encode_snapshot(&data);
        assert_eq!(parse_snapshot(&encoded).unwrap(), data);
        // Unknown version with a recomputed CRC must still be rejected.
        let mut bad = encoded.clone();
        bad[4..8].copy_from_slice(&999u32.to_le_bytes());
        let crc = crate::codec::crc::crc32c(&bad[..bad.len() - 4]);
        let n = bad.len();
        bad[n - 4..].copy_from_slice(&crc.to_le_bytes());
        assert!(parse_snapshot(&bad).is_err());
        assert_eq!(SNAPSHOT_VERSION, 1);
    }
}
