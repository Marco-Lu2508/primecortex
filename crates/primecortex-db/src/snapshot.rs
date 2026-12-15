//! Versioned index snapshots (`snap-GGGGGG-TTTTTT.idx`): all tables'
//! key → [`ValueRef`] maps, counters, table ids and `applied_upto`,
//! plus opaque maintainer blobs (see [`crate::Maintainer::snapshot`]).
//!
//! Layout (little-endian, CRC-32C trailer over all preceding bytes):
//! `magic "CDBS" | version u32 | generation u64 | last_txid u64 |
//! next_table_id u64 | applied_segment varint | applied_offset varint |
//! segment_count varint | (name, len, live_bytes)* |
//! table_count varint | (id, name)* |
//! entry_count varint | (table_id, key, ref)* |
//! blob_count varint | (table, ordinal, bytes)* | crc32c u32`.
//! A `ref` is `kind u8`: 0 = inline `(segment varint, record_len
//! varint, bytes)`, 1 = file `(segment, offset, len, record_len,
//! frame_offset, frame_len varints)`; segment indexes the snapshot's
//! own segment list. A corrupt or unknown-version snapshot is never
//! an open error: the loader ignores it and replays the full log.

use crate::codec::crc::crc32c;
use crate::codec::varint::{decode_u64, encode_u64};
use crate::error::{Error, Result};
use crate::state::{State, ValueRef};

/// Snapshot format version written and accepted.
pub const SNAPSHOT_VERSION: u32 = 1;

const MAGIC: [u8; 4] = *b"CDBS";

/// Per-segment counters captured in a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSnap {
    /// Segment file name.
    pub name: String,
    /// Valid bytes in the segment at snapshot time.
    pub len: u64,
    /// Encoded live bytes at snapshot time.
    pub live_bytes: u64,
}

/// Parsed snapshot contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotData {
    /// Database generation the snapshot belongs to.
    pub generation: u64,
    /// Segments in replay order at snapshot time.
    pub segments: Vec<SegmentSnap>,
    /// Index into `segments` of the segment `applied_offset` is in.
    pub applied_segment: usize,
    /// Byte offset just past the last frame the snapshot covers.
    pub applied_offset: u64,
    /// Highest txid covered.
    pub last_txid: u64,
    /// Next table id to allocate.
    pub next_table_id: u64,
    /// `(table_id, name)` pairs (system table 0 excluded).
    pub tables: Vec<(u64, String)>,
    /// `(table_id, key, ref)` entries; ref segment indexes `segments`.
    pub entries: Vec<(u64, Vec<u8>, ValueRef)>,
    /// `(table, ordinal, blob)` maintainer snapshots; `ordinal` is the
    /// maintainer's index among maintainers registered for that table.
    pub maintainer_blobs: Vec<(String, u64, Vec<u8>)>,
}

/// Snapshot file name for `(generation, last_txid)`.
#[must_use]
pub fn snapshot_name(generation: u64, last_txid: u64) -> String {
    format!("snap-{generation:06}-{last_txid:06}.idx")
}

/// Capture `state` as snapshot data for `generation`.
#[must_use]
pub fn build_snapshot(
    state: &State,
    generation: u64,
    maintainer_blobs: Vec<(String, u64, Vec<u8>)>,
) -> SnapshotData {
    let segments: Vec<SegmentSnap> = state
        .segments
        .iter()
        .map(|m| SegmentSnap {
            name: m.name.clone(),
            len: m.len,
            live_bytes: m.live_bytes,
        })
        .collect();
    let mut tables: Vec<(u64, String)> = state
        .tables_by_id
        .iter()
        .map(|(id, name)| (*id, name.clone()))
        .collect();
    tables.sort();
    let mut entries: Vec<(u64, Vec<u8>, ValueRef)> = Vec::new();
    let mut table_ids: Vec<u64> = state.data.keys().copied().collect();
    table_ids.sort_unstable();
    for tid in table_ids {
        if let Some(map) = state.data.get(&tid) {
            for (key, value_ref) in map {
                entries.push((tid, key.clone(), value_ref.clone()));
            }
        }
    }
    SnapshotData {
        generation,
        segments,
        applied_segment: state.applied_segment,
        applied_offset: state.applied_offset,
        last_txid: state.last_txid,
        next_table_id: state.next_table_id,
        tables,
        entries,
        maintainer_blobs,
    }
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    encode_u64(name.len() as u64, out);
    out.extend_from_slice(name.as_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    encode_u64(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn put_ref(out: &mut Vec<u8>, value_ref: &ValueRef) {
    match value_ref {
        ValueRef::Inline {
            bytes,
            segment,
            record_len,
        } => {
            out.push(0);
            encode_u64(*segment as u64, out);
            encode_u64(*record_len, out);
            put_bytes(out, bytes);
        }
        ValueRef::File {
            segment,
            offset,
            len,
            record_len,
            frame_offset,
            frame_len,
        } => {
            out.push(1);
            encode_u64(*segment as u64, out);
            encode_u64(*offset, out);
            encode_u64(*len, out);
            encode_u64(*record_len, out);
            encode_u64(*frame_offset, out);
            encode_u64(*frame_len, out);
        }
    }
}

/// Encode a snapshot.
#[must_use]
pub fn encode_snapshot(data: &SnapshotData) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    out.extend_from_slice(&data.generation.to_le_bytes());
    out.extend_from_slice(&data.last_txid.to_le_bytes());
    out.extend_from_slice(&data.next_table_id.to_le_bytes());
    encode_u64(data.applied_segment as u64, &mut out);
    encode_u64(data.applied_offset, &mut out);
    encode_u64(data.segments.len() as u64, &mut out);
    for seg in &data.segments {
        put_name(&mut out, &seg.name);
        encode_u64(seg.len, &mut out);
        encode_u64(seg.live_bytes, &mut out);
    }
    encode_u64(data.tables.len() as u64, &mut out);
    for (id, name) in &data.tables {
        encode_u64(*id, &mut out);
        put_name(&mut out, name);
    }
    encode_u64(data.entries.len() as u64, &mut out);
    for (tid, key, value_ref) in &data.entries {
        encode_u64(*tid, &mut out);
        put_bytes(&mut out, key);
        put_ref(&mut out, value_ref);
    }
    encode_u64(data.maintainer_blobs.len() as u64, &mut out);
    for (table, ordinal, blob) in &data.maintainer_blobs {
        put_name(&mut out, table);
        encode_u64(*ordinal, &mut out);
        put_bytes(&mut out, blob);
    }
    let crc = crc32c(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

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

/// Rebuild a [`State`] over `manifest_segments` from snapshot data,
/// remapping segment indexes by name. `None` when the snapshot refers
/// to a segment the manifest does not list (caller falls back to a
/// full replay). The returned index is the applied segment's position
/// in the manifest list.
#[must_use]
pub fn state_from_snapshot(
    data: &SnapshotData,
    manifest_segments: &[String],
) -> Option<(State, usize)> {
    let mut remap: Vec<usize> = Vec::with_capacity(data.segments.len());
    for seg in &data.segments {
        let idx = manifest_segments
            .iter()
            .position(|name| name == &seg.name)?;
        remap.push(idx);
    }
    let applied = *remap.get(data.applied_segment)?;
    let mut state = State::new(manifest_segments);
    for (snap_seg, &idx) in data.segments.iter().zip(&remap) {
        if let Some(meta) = state.segments.get_mut(idx) {
            meta.len = snap_seg.len;
            meta.live_bytes = snap_seg.live_bytes;
        }
    }
    for (id, name) in &data.tables {
        state.tables_by_name.insert(name.clone(), *id);
        state.tables_by_id.insert(*id, name.clone());
    }
    state.next_table_id = data.next_table_id;
    state.last_txid = data.last_txid;
    state.applied_segment = applied;
    state.applied_offset = data.applied_offset;
    for (tid, key, value_ref) in &data.entries {
        let remapped = match value_ref {
            ValueRef::Inline {
                bytes,
                segment,
                record_len,
            } => ValueRef::Inline {
                bytes: bytes.clone(),
                segment: *remap.get(*segment)?,
                record_len: *record_len,
            },
            ValueRef::File {
                segment,
                offset,
                len,
                record_len,
                frame_offset,
                frame_len,
            } => ValueRef::File {
                segment: *remap.get(*segment)?,
                offset: *offset,
                len: *len,
                record_len: *record_len,
                frame_offset: *frame_offset,
                frame_len: *frame_len,
            },
        };
        state
            .data
            .entry(*tid)
            .or_default()
            .insert(key.clone(), remapped);
    }
    Some((state, applied))
}

#[cfg(test)]
mod tests {
    use super::{SNAPSHOT_VERSION, SnapshotData, encode_snapshot, parse_snapshot};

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
