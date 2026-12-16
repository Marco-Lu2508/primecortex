//! Snapshot parsing (see the parent module for the format layout).

use std::collections::BTreeMap;

use crate::codec::crc::crc32c;
use crate::codec::varint::decode_u64;
use crate::error::{Error, Result};
use crate::state::{State, ValueRef};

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
                offset: 0,
                frame_offset: 0,
                frame_len: 0,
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

/// Result of [`parse_and_build`]: `(state, applied_segment_idx,
/// generation, maintainer_blobs, covered_bytes)`.
pub(crate) type BuiltSnapshot = (State, usize, u64, Vec<(String, u64, Vec<u8>)>, u64);

/// One-pass parse-and-build used by recovery: validates CRC/version,
/// then builds the [`State`] directly (entries are stored sorted by
/// `(table_id, key)`, so per-table maps bulk-build with
/// `from_iter`) without an intermediate entry list or any cloning
/// of keys/refs. `None` on any mismatch (caller falls back to
/// full replay).
pub(crate) fn parse_and_build(data: &[u8], manifest_segments: &[String]) -> Option<BuiltSnapshot> {
    if data.len() < 4 + 4 + 24 + 4 {
        return None;
    }
    let (body, crc_bytes) = data.split_at(data.len() - 4);
    let stored = u32::from_le_bytes(crc_bytes.try_into().ok()?);
    if crc32c(body) != stored || body[..4] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(body.get(4..8)?.try_into().ok()?);
    if version != SNAPSHOT_VERSION {
        return None;
    }
    let fixed = |at: usize| -> Option<u64> {
        Some(u64::from_le_bytes(body.get(at..at + 8)?.try_into().ok()?))
    };
    let generation = fixed(8)?;
    let last_txid = fixed(16)?;
    let next_table_id = fixed(24)?;
    let mut pos = 32usize;
    let applied_segment = usize::try_from(get_var(body, &mut pos)?).ok()?;
    let applied_offset = get_var(body, &mut pos)?;
    let seg_count = get_var(body, &mut pos)?;
    let mut segments = Vec::new();
    let mut remap: Vec<usize> = Vec::new();
    for _ in 0..seg_count {
        let name = get_name(body, &mut pos)?;
        let len = get_var(body, &mut pos)?;
        let live_bytes = get_var(body, &mut pos)?;
        remap.push(manifest_segments.iter().position(|n| n == &name)?);
        segments.push(SegmentSnap {
            name,
            len,
            live_bytes,
        });
    }
    if applied_segment >= segments.len() && !segments.is_empty() {
        return None;
    }
    let applied = *remap.get(applied_segment)?;
    let mut state = State::new(manifest_segments);
    for (snap_seg, &idx) in segments.iter().zip(&remap) {
        if let Some(meta) = state.segments.get_mut(idx) {
            meta.len = snap_seg.len;
            meta.live_bytes = snap_seg.live_bytes;
        }
    }
    let table_count = get_var(body, &mut pos)?;
    if next_table_id == 0 {
        return None;
    }
    for _ in 0..table_count {
        let id = get_var(body, &mut pos)?;
        let name = get_name(body, &mut pos)?;
        // DB-12: a crafted snapshot must not smuggle the system id,
        // u64::MAX, or name/id aliasing into the rebuilt state.
        if id == 0
            || id == u64::MAX
            || state
                .tables_by_name
                .get(&name)
                .is_some_and(|existing| *existing != id)
            || state
                .tables_by_id
                .get(&id)
                .is_some_and(|existing| existing != &name)
        {
            return None;
        }
        state.tables_by_name.insert(name.clone(), id);
        state.tables_by_id.insert(id, name);
    }
    state.next_table_id = next_table_id;
    state.last_txid = last_txid;
    state.applied_segment = applied;
    state.applied_offset = applied_offset;
    let entry_count = get_var(body, &mut pos)?;
    let mut current_tid: Option<u64> = None;
    let mut buffer: Vec<(Vec<u8>, ValueRef)> = Vec::new();
    for _ in 0..entry_count {
        let tid = get_var(body, &mut pos)?;
        let key = get_bytes(body, &mut pos)?;
        let raw = get_ref(body, &mut pos)?;
        let remapped = match raw {
            ValueRef::Inline {
                bytes,
                segment,
                record_len,
                offset,
                frame_offset,
                frame_len,
            } => ValueRef::Inline {
                bytes,
                segment: *remap.get(segment)?,
                record_len,
                offset,
                frame_offset,
                frame_len,
            },
            ValueRef::File {
                segment,
                offset,
                len,
                record_len,
                frame_offset,
                frame_len,
            } => ValueRef::File {
                segment: *remap.get(segment)?,
                offset,
                len,
                record_len,
                frame_offset,
                frame_len,
            },
        };
        if current_tid != Some(tid) {
            if let Some(finished) = current_tid.take() {
                let map: BTreeMap<Vec<u8>, ValueRef> =
                    std::mem::take(&mut buffer).into_iter().collect();
                state.data.insert(finished, map);
            }
            current_tid = Some(tid);
        }
        buffer.push((key, remapped));
    }
    if let Some(finished) = current_tid.take() {
        let map: BTreeMap<Vec<u8>, ValueRef> = buffer.into_iter().collect();
        state.data.insert(finished, map);
    }
    // Wholesale assembly above bypasses the apply paths: defer
    // the point-index build to the first read (T1I; building it
    // here charged ~500ms to snapshot-open on 1M entries).
    // Maintenance paths skip while pending; `Db::read` rebuilds.
    state.point_index_pending = true;
    let blob_count = get_var(body, &mut pos)?;
    let mut maintainer_blobs = Vec::new();
    for _ in 0..blob_count {
        let table = get_name(body, &mut pos)?;
        let ordinal = get_var(body, &mut pos)?;
        let blob = get_bytes(body, &mut pos)?;
        maintainer_blobs.push((table, ordinal, blob));
    }
    if pos != body.len() {
        return None;
    }
    let covered: u64 = segments
        .iter()
        .enumerate()
        .map(|(i, seg)| {
            if i < applied_segment {
                seg.len
            } else if i == applied_segment {
                applied_offset
            } else {
                0
            }
        })
        .sum();
    Some((state, applied, generation, maintainer_blobs, covered))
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
        assert_eq!(SNAPSHOT_VERSION, 2);
    }
}
