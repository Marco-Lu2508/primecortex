//! In-memory state: ordered per-table indexes over value references.
//!
//! `ValueRef::Inline` keeps small values in memory; `File` points at the
//! value bytes inside a segment frame. Every ref carries its segment index
//! and encoded record length so per-segment live/dead counters stay exact
//! enough for stats and (later) compaction triggers.

use std::collections::BTreeMap;
use std::ops::Bound;

use crate::codec::frame::{HEADER_LEN, Op, OpKind, OpLoc};
use crate::segment::SegmentMeta;

pub use crate::point_index::{FastMap, POINT_INLINE_MAX_BYTES, PointEntry, PointLoc};

/// Table id of the system table mapping names to ids.
pub const SYSTEM_TABLE_ID: u64 = 0;
/// Name of the system table.
pub const SYSTEM_TABLE_NAME: &str = "__tables";

/// Where a value lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueRef {
    /// Bytes held in memory.
    Inline {
        /// The value bytes.
        bytes: Vec<u8>,
        /// Index into [`State::segments`].
        segment: usize,
        /// Encoded op length in the segment (live accounting).
        record_len: u64,
        /// Absolute offset of the value bytes in the segment file
        /// (the snapshot stores this position instead of the bytes).
        offset: u64,
        /// Absolute offset of the containing frame header.
        frame_offset: u64,
        /// Total containing frame length including the 12-byte header.
        frame_len: u64,
    },
    /// Bytes held in a segment at a known offset.
    File {
        /// Index into [`State::segments`].
        segment: usize,
        /// Absolute offset of the value bytes in the segment file.
        offset: u64,
        /// Value length in bytes.
        len: u64,
        /// Encoded op length in the segment (live accounting).
        record_len: u64,
        /// Absolute offset of the containing frame header (lazy CRC:
        /// the frame is re-read and verified on first materialization).
        frame_offset: u64,
        /// Total containing frame length including the 12-byte header.
        frame_len: u64,
    },
}

impl ValueRef {
    /// Segment index this ref's record occupies.
    #[must_use]
    pub const fn segment(&self) -> usize {
        match self {
            Self::Inline { segment, .. } | Self::File { segment, .. } => *segment,
        }
    }

    /// Encoded record length in its segment.
    #[must_use]
    pub const fn record_len(&self) -> u64 {
        match self {
            Self::Inline { record_len, .. } | Self::File { record_len, .. } => *record_len,
        }
    }

    /// Inline bytes, when present.
    #[must_use]
    pub fn inline_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Inline { bytes, .. } => Some(bytes),
            Self::File { .. } => None,
        }
    }
}

/// One applied op captured during replay for maintainer delivery
/// after snapshot restore (old value materialized pre-apply).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedOp {
    /// Numeric table id.
    pub table_id: u64,
    /// Operation kind.
    pub kind: OpKind,
    /// Key bytes (or prefix for delete-prefix).
    pub key: Vec<u8>,
    /// Value before this op, if any.
    pub old: Option<Vec<u8>>,
    /// New value for puts, if any.
    pub new_value: Option<Vec<u8>>,
    /// `(key, old value)` pairs removed by a delete-prefix.
    pub removed: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Replaced refs from [`State::apply_op_owned`], for value-cache
/// invalidation by the caller.
#[derive(Debug)]
pub struct ApplyOutcome {
    /// Ref replaced by a put/delete, if any.
    pub replaced: Option<ValueRef>,
    /// Refs replaced by a delete-prefix, in key order.
    pub replaced_prefix: Vec<ValueRef>,
}

fn read_segment_at(
    dir: &std::path::Path,
    name: &str,
    offset: u64,
    len: u64,
) -> crate::error::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let len = usize::try_from(len)
        .map_err(|_| crate::error::Error::Codec("value length overflow".into()))?;
    let mut file = std::fs::File::open(dir.join(name))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Full in-memory view of the database at `applied_*`.
#[derive(Debug)]
pub struct State {
    /// Table name → id.
    pub tables_by_name: FastMap<String, u64>,
    /// Table id → name.
    pub tables_by_id: FastMap<u64, String>,
    /// Per-table ordered key → value-ref maps (scans, ranges).
    pub data: FastMap<u64, BTreeMap<Vec<u8>, ValueRef>>,
    /// Per-table hash point index: key → [`PointEntry`] mirror of
    /// `data` for O(1) point lookups (T1I: a random `BTreeMap`
    /// descent over 200k keys measured ~1.1 us vs ~0.2 us for a
    /// hash probe on the bench host, which capped `point_get`
    /// near 2x SQLite). Inline values up to
    /// [`POINT_INLINE_MAX_BYTES`] are duplicated as owned bytes
    /// (cloned once when an entry is built, after the ordered
    /// maps; reads clone them directly); larger inline values
    /// and file-backed values store only a copy-only
    /// [`PointLoc`] and read back through the verified-frame
    /// path. Maintained at every
    /// `data` mutation site (`apply_op_owned`, `apply_hint_op`,
    /// `remove_key`) and rebuilt wholesale where state maps are
    /// assembled directly (snapshot parse, hint-apply undo,
    /// compaction candidates) via [`State::rebuild_point_index`];
    /// frame-granular apply paths maintain it in a second phase
    /// after the ordered maps (see [`State::apply_index_plan`]):
    /// interleaving index allocations with tree allocations
    /// during bulk apply scattered the tree's heap layout and
    /// measurably slowed scans (~30% on the bench host). Point
    /// reads fall back to `data` on a miss, so a missing entry
    /// can only cost time, never correctness — a stale entry
    /// would, which is why every mutation site is enumerated in
    /// the T1I report and covered by model-based tests.
    pub point_index: FastMap<u64, FastMap<Vec<u8>, PointEntry>>,
    /// True while `point_index` is stale-empty because the state
    /// was assembled wholesale without maintaining it (snapshot
    /// load, T1I): index maintenance paths skip their work and
    /// point reads fall back to `data` until the index is rebuilt
    /// from `data` (lazily, on the first read through `Db::read`
    /// — snapshot-open latency measured ~500ms of index building
    /// on 1M entries, which the open path should not pay). Cleared
    /// only by [`State::rebuild_point_index`].
    pub(crate) point_index_pending: bool,
    /// Segments in replay order.
    pub segments: Vec<SegmentMeta>,
    /// Segment name → index into `segments`.
    pub seg_index: FastMap<String, usize>,
    /// Index of the segment `applied_offset` points into.
    pub applied_segment: usize,
    /// Byte offset just past the last applied frame.
    pub applied_offset: u64,
    /// Highest transaction id applied (0 before the first commit).
    pub last_txid: u64,
    /// Next table id to allocate (0 is the system table).
    pub next_table_id: u64,
}

impl State {
    /// Empty state over the given segment names.
    #[must_use]
    pub fn new(segment_names: &[String]) -> Self {
        let mut state = Self {
            tables_by_name: FastMap::default(),
            tables_by_id: FastMap::default(),
            data: FastMap::default(),
            point_index: FastMap::default(),
            point_index_pending: false,
            segments: Vec::new(),
            seg_index: FastMap::default(),
            applied_segment: 0,
            applied_offset: 0,
            last_txid: 0,
            next_table_id: 1,
        };
        for name in segment_names {
            state.register_segment(name.clone());
        }
        state
    }

    /// Append a segment meta and index it.
    pub fn register_segment(&mut self, name: String) {
        let idx = self.segments.len();
        self.seg_index.insert(name.clone(), idx);
        self.segments.push(SegmentMeta::new(name));
    }

    /// Rebuild the name → index map after `segments` changed length.
    pub fn rebuild_seg_index(&mut self) {
        self.seg_index.clear();
        for (idx, meta) in self.segments.iter().enumerate() {
            self.seg_index.insert(meta.name.clone(), idx);
        }
    }

    /// Table id for `name`, if registered.
    #[must_use]
    pub fn table_id(&self, name: &str) -> Option<u64> {
        self.tables_by_name.get(name).copied()
    }

    /// Table name for `id`, if known.
    #[must_use]
    pub fn table_name(&self, id: u64) -> Option<&str> {
        self.tables_by_id.get(&id).map(String::as_str)
    }

    /// Segment names in replay order.
    #[must_use]
    pub fn segments_names(&self) -> Vec<String> {
        self.segments.iter().map(|m| m.name.clone()).collect()
    }

    /// Total number of live keys across all tables (including `__tables`).
    #[must_use]
    pub fn key_count(&self) -> usize {
        self.data.values().map(BTreeMap::len).sum()
    }

    /// Look up one value reference in the ordered maps.
    #[must_use]
    pub fn get_ref(&self, table_id: u64, key: &[u8]) -> Option<&ValueRef> {
        self.data.get(&table_id)?.get(key)
    }

    pub(crate) fn adjust_live(&mut self, segment: usize, delta: i64) {
        if let Some(meta) = self.segments.get_mut(segment) {
            meta.live_bytes =
                (i64::try_from(meta.live_bytes).unwrap_or(i64::MAX) + delta).max(0) as u64;
        }
    }

    pub(crate) fn make_ref_owned(
        value: Vec<u8>,
        loc: &OpLoc,
        segment: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> ValueRef {
        let value_offset = frame_offset + HEADER_LEN + loc.value_offset.unwrap_or_default();
        if value.len() <= inline_max {
            ValueRef::Inline {
                bytes: value,
                segment,
                record_len: loc.record_len,
                offset: value_offset,
                frame_offset,
                frame_len,
            }
        } else {
            ValueRef::File {
                segment,
                offset: value_offset,
                len: value.len() as u64,
                record_len: loc.record_len,
                frame_offset,
                frame_len,
            }
        }
    }

    fn remove_key(&mut self, table_id: u64, key: &[u8]) -> Option<ValueRef> {
        self.remove_key_inner(table_id, key, true)
    }

    /// Apply one op to the state by reference (clones payloads into
    /// the index; see [`Self::apply_op_owned`] for the zero-clone
    /// path used by commit/replay). `seg_idx`/`frame_offset`/
    /// `frame_len` locate the op's frame; `loc` gives
    /// payload-relative value/record locations. Maintainer
    /// notification is the caller's job (it needs the old value
    /// bytes materialized before this mutation).
    pub fn apply_op(
        &mut self,
        op: &Op,
        loc: &OpLoc,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) {
        self.apply_op_owned(
            op.clone(),
            loc,
            seg_idx,
            frame_offset,
            frame_len,
            inline_max,
        );
    }

    /// Apply one owned op to the state, moving the key (and the
    /// value, for inline refs) into the index instead of cloning.
    /// Returns the replaced refs for cache invalidation. The
    /// point index is maintained inline; frame-granular callers
    /// use [`Self::apply_op_owned_deferred`] plus
    /// [`Self::apply_index_plan`] instead (see the `point_index`
    /// field doc).
    pub fn apply_op_owned(
        &mut self,
        op: Op,
        loc: &OpLoc,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> ApplyOutcome {
        self.apply_op_owned_inner(op, loc, seg_idx, frame_offset, frame_len, inline_max, true)
    }

    /// Materialize one current value from a ref (for replay capture).
    pub(crate) fn value_at(
        &self,
        dir: &std::path::Path,
        table_id: u64,
        key: &[u8],
    ) -> crate::error::Result<Option<Vec<u8>>> {
        match self.get_ref(table_id, key) {
            None => Ok(None),
            Some(ValueRef::Inline { bytes, .. }) => Ok(Some(bytes.clone())),
            Some(ValueRef::File {
                segment,
                offset,
                len,
                ..
            }) => {
                let name = self
                    .segments
                    .get(*segment)
                    .map(|m| m.name.clone())
                    .ok_or_else(|| crate::error::Error::Corruption {
                        segment: format!("<segment {segment}>"),
                        offset: *offset,
                    })?;
                Ok(Some(read_segment_at(dir, &name, *offset, *len)?))
            }
        }
    }

    /// Capture the op about to be applied (pre-images for maintainer
    /// delivery after snapshot restore). `new_value` is the put value.
    pub(crate) fn capture_op(
        &self,
        dir: &std::path::Path,
        table_id: u64,
        kind: OpKind,
        key: &[u8],
        new_value: Option<Vec<u8>>,
    ) -> crate::error::Result<AppliedOp> {
        let (old, removed) = match kind {
            OpKind::DeletePrefix => {
                let mut removed = Vec::new();
                if let Some(map) = self.data.get(&table_id) {
                    for existing in map
                        .range::<[u8], _>((Bound::Included(key), Bound::Unbounded))
                        .take_while(|(k, _)| k.starts_with(key))
                        .map(|(k, _)| k)
                    {
                        if let Some(value) = self.value_at(dir, table_id, existing)? {
                            removed.push((existing.clone(), value));
                        }
                    }
                }
                (None, removed)
            }
            _ => (self.value_at(dir, table_id, key)?, Vec::new()),
        };
        Ok(AppliedOp {
            table_id,
            kind,
            key: key.to_vec(),
            old,
            new_value,
            removed,
        })
    }

    /// Apply one hint-file entry (recovered without decoding frames).
    /// `kind` is the op kind byte; for puts `new_ref` is the file ref
    /// and `system_value` carries the value bytes for `__tables`
    /// entries (needed to rebuild table name/id maps). Live-byte
    /// accounting matches [`Self::apply_op`].
    pub(crate) fn apply_hint_op(
        &mut self,
        table_id: u64,
        kind: OpKind,
        key: &[u8],
        new_ref: Option<ValueRef>,
        system_value: Option<&[u8]>,
    ) {
        match kind {
            OpKind::Put => {
                let Some(new_ref) = new_ref else {
                    return;
                };
                if table_id == SYSTEM_TABLE_ID
                    && let Some(value) = system_value
                {
                    self.register_system_entry(key, value);
                }
                let (seg, record_len) = (new_ref.segment(), new_ref.record_len());
                self.index_insert(table_id, key, &new_ref);
                let map = self.data.entry(table_id).or_default();
                if let Some(old) = map.insert(key.to_vec(), new_ref) {
                    let (old_seg, old_len) = (old.segment(), old.record_len());
                    self.adjust_live(old_seg, -(old_len as i64));
                }
                self.adjust_live(seg, record_len as i64);
            }
            OpKind::Delete => {
                self.remove_key(table_id, key);
            }
            OpKind::DeletePrefix => {
                let keys: Vec<Vec<u8>> = match self.data.get(&table_id) {
                    Some(map) => map
                        .range::<[u8], _>((Bound::Included(key), Bound::Unbounded))
                        .take_while(|(k, _)| k.starts_with(key))
                        .map(|(k, _)| k.clone())
                        .collect(),
                    None => Vec::new(),
                };
                for key in keys {
                    self.remove_key(table_id, &key);
                }
            }
        }
    }

    pub(crate) fn register_system_entry(&mut self, name_bytes: &[u8], value: &[u8]) {
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            return;
        };
        if value.len() != 8 {
            return;
        }
        let id = u64::from_le_bytes(value.try_into().unwrap_or_default());
        // DB-12: reject the system id and u64::MAX (whose +1 would
        // wrap next_table_id to 0 and hand the system id to user
        // data), and reject name/id aliasing that would corrupt one
        // of the two maps. Idempotent re-registration is accepted.
        if id == SYSTEM_TABLE_ID || id.checked_add(1).is_none() {
            return;
        }
        if self
            .tables_by_name
            .get(name)
            .is_some_and(|existing| *existing != id)
        {
            return;
        }
        if self
            .tables_by_id
            .get(&id)
            .is_some_and(|existing| existing != name)
        {
            return;
        }
        self.tables_by_name.insert(name.to_string(), id);
        self.tables_by_id.insert(id, name.to_string());
        if id >= self.next_table_id {
            self.next_table_id = id + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::State;

    fn register(state: &mut State, name: &[u8], id: u64) {
        state.register_system_entry(name, &id.to_le_bytes());
    }

    #[test]
    fn system_entry_rejects_max_id_and_aliasing() {
        // DB-12: id == u64::MAX must not wrap next_table_id to 0
        // (or panic in debug); duplicate name/id aliasing must not
        // corrupt either map.
        let mut state = State::new(&[]);
        register(&mut state, b"bad", u64::MAX);
        assert_eq!(state.next_table_id, 1);
        assert!(state.tables_by_name.is_empty());
        assert!(state.tables_by_id.is_empty());

        register(&mut state, b"a", 5);
        assert_eq!(state.next_table_id, 6);
        // Same id, different name: rejected, maps unchanged.
        register(&mut state, b"b", 5);
        assert_eq!(state.table_id("b"), None);
        assert_eq!(state.table_name(5), Some("a"));
        // Same name, different id: rejected.
        register(&mut state, b"a", 7);
        assert_eq!(state.table_id("a"), Some(5));
        assert_eq!(state.table_name(7), None);
        // Idempotent re-registration of the same pair is fine.
        register(&mut state, b"a", 5);
        assert_eq!(state.table_id("a"), Some(5));
        // System id remains rejected.
        register(&mut state, b"sys", 0);
        assert_eq!(state.table_id("sys"), None);
    }
}
