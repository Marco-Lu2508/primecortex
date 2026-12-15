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
//! own segment list. Version 2 encodes inline refs as kind 1 using
//! their segment position (the bytes stay in the segment and are
//! lazy-CRC-verified on read), which keeps snapshots position-only
//! and small; kind 0 remains readable for completeness. A corrupt
//! or unknown-version snapshot is never an open error: the loader
//! ignores it and replays the full log.

pub mod parse;

pub use parse::parse_snapshot;

use crate::codec::crc::crc32c;
use crate::codec::varint::encode_u64;
use crate::state::{State, ValueRef};

/// Snapshot format version written and accepted. Version 1 stored
/// inline value bytes; version 2 stores positions only (v1 files are
/// ignored at open and the log replays, never an error).
pub const SNAPSHOT_VERSION: u32 = 2;

/// Blob ordinal reserved for the built-in FTS maintainer's blob.
pub const FTS_BLOB_ORDINAL: u64 = u64::MAX;
/// Blob ordinal reserved for the built-in vector maintainer's blob.
pub const VECTOR_BLOB_ORDINAL: u64 = u64::MAX - 1;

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
    /// maintainer's index among custom maintainers registered for
    /// that table, or [`FTS_BLOB_ORDINAL`]/[`VECTOR_BLOB_ORDINAL`]
    /// for the built-in maintainers.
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
                // Inline refs with a segment position encode
                // position-only (kind 1) and load back as file
                // refs, so store the file form directly instead
                // of cloning the inline bytes into the snapshot
                // buffer first (the bulk-write snapshot path).
                let snap_ref = match value_ref {
                    ValueRef::Inline {
                        bytes,
                        segment,
                        record_len,
                        offset,
                        frame_offset,
                        frame_len,
                    } if *frame_len > 0 => ValueRef::File {
                        segment: *segment,
                        offset: *offset,
                        len: bytes.len() as u64,
                        record_len: *record_len,
                        frame_offset: *frame_offset,
                        frame_len: *frame_len,
                    },
                    other => other.clone(),
                };
                entries.push((tid, key.clone(), snap_ref));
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
            offset,
            frame_offset,
            frame_len,
        } if *frame_len > 0 => {
            // Position-only encoding: the bytes stay in the segment
            // (lazy-CRC-verified on read); the snapshot stores just
            // the file location. Falls back to kind 0 below only for
            // refs without a known segment position.
            out.push(1);
            encode_u64(*segment as u64, out);
            encode_u64(*offset, out);
            encode_u64(bytes.len() as u64, out);
            encode_u64(*record_len, out);
            encode_u64(*frame_offset, out);
            encode_u64(*frame_len, out);
        }
        ValueRef::Inline {
            bytes,
            segment,
            record_len,
            ..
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
    let capacity = 256usize
        .saturating_add(data.entries.len().saturating_mul(32))
        .saturating_add(data.segments.len().saturating_mul(32));
    let mut out = Vec::with_capacity(capacity);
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
        // DB-12: same validation as the parse-and-build path.
        if *id == 0
            || *id == u64::MAX
            || state
                .tables_by_name
                .get(name)
                .is_some_and(|existing| existing != id)
            || state
                .tables_by_id
                .get(id)
                .is_some_and(|existing| existing != name)
        {
            return None;
        }
        state.tables_by_name.insert(name.clone(), *id);
        state.tables_by_id.insert(*id, name.clone());
    }
    if data.next_table_id == 0 {
        return None;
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
                offset,
                frame_offset,
                frame_len,
            } => ValueRef::Inline {
                bytes: bytes.clone(),
                segment: *remap.get(*segment)?,
                record_len: *record_len,
                offset: *offset,
                frame_offset: *frame_offset,
                frame_len: *frame_len,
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
