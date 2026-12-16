//! In-memory state: ordered per-table indexes over value references.
//!
//! `ValueRef::Inline` keeps small values in memory; `File` points at the
//! value bytes inside a segment frame. Every ref carries its segment index
//! and encoded record length so per-segment live/dead counters stay exact
//! enough for stats and (later) compaction triggers.

use std::collections::{BTreeMap, HashMap};
use std::hash::BuildHasherDefault;
use std::ops::Bound;

use crate::codec::frame::{HEADER_LEN, Op, OpKind, OpLoc};
use crate::db::FastHasher;
use crate::segment::SegmentMeta;

/// Per-table maps keyed with the fast non-cryptographic hasher
/// (see [`FastHasher`]): table names/ids and user keys here are
/// developer- or workload-chosen identifiers where hash-flooding
/// only slows the caller's own operations (the maps still resolve
/// collisions by equality), while SipHash measured as a per-op
/// cost on apply and lookup paths (T1I).
pub type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

/// Table id of the system table mapping names to ids.
pub const SYSTEM_TABLE_ID: u64 = 0;
/// Name of the system table.
pub const SYSTEM_TABLE_NAME: &str = "__tables";

/// One point-index update collected before a frame is applied
/// (phase 0 of the two-phase frame apply, see
/// [`State::apply_index_plan`]). Put steps carry the cloned
/// entry when the frame's total inline bytes fit the plan cap
/// (see [`State::build_index_plan`]); otherwise entries are
/// derived from the post-frame ordered maps at replay time.
/// Inline plan entries hold plain clones, inserted as-is at
/// replay (no conversion churn in the apply/replay allocation
/// pattern — see [`PointEntry`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexPlan {
    /// Insert/refresh `key`'s entry (`None` = derive at replay).
    Insert(u64, Vec<u8>, Option<PointEntry>),
    /// Drop `key`'s entry.
    Remove(u64, Vec<u8>),
    /// Drop every entry whose key starts with the prefix.
    Prefix(u64, Vec<u8>),
}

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

/// Copy-only locator for one value's bytes inside its segment
/// frame: the point index ([`State::point_index`]) stores these
/// instead of cloned refs, so maintaining the index copies no
/// value bytes (inline values included) and inserts allocate
/// only the key. Both ref variants carry every field; for inline
/// refs `len` is the byte length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointLoc {
    /// Index into [`State::segments`].
    pub segment: usize,
    /// Absolute offset of the value bytes in the segment file.
    pub offset: u64,
    /// Value length in bytes.
    pub len: u64,
    /// Absolute offset of the containing frame header.
    pub frame_offset: u64,
    /// Total containing frame length including the 12-byte header.
    pub frame_len: u64,
}

impl PointLoc {
    /// Locator for `value_ref`'s bytes.
    #[must_use]
    pub fn from_ref(value_ref: &ValueRef) -> Self {
        match value_ref {
            ValueRef::Inline {
                bytes,
                segment,
                offset,
                frame_offset,
                frame_len,
                ..
            } => Self {
                segment: *segment,
                offset: *offset,
                len: bytes.len() as u64,
                frame_offset: *frame_offset,
                frame_len: *frame_len,
            },
            ValueRef::File {
                segment,
                offset,
                len,
                frame_offset,
                frame_len,
                ..
            } => Self {
                segment: *segment,
                offset: *offset,
                len: *len,
                frame_offset: *frame_offset,
                frame_len: *frame_len,
            },
        }
    }

    /// This locator as a file-backed ref (for materialization
    /// through the verified-frame read path).
    #[must_use]
    pub fn to_file_ref(&self) -> ValueRef {
        ValueRef::File {
            segment: self.segment,
            offset: self.offset,
            len: self.len,
            record_len: 0,
            frame_offset: self.frame_offset,
            frame_len: self.frame_len,
        }
    }
}

/// One point-index entry: inline values are duplicated as owned
/// bytes (mirroring copies once, at index-build time after the
/// ordered maps are built; reads clone them straight back, no
/// locks or syscalls); file-backed values store only their
/// [`PointLoc`]. Entries deliberately clone plain `Vec` bytes:
/// converting to `Arc` during apply/replay added per-op
/// alloc/free churn that measurably scattered the tree heap
/// layout and regressed scans ~2x (interleaved A/B, T1I).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PointEntry {
    /// Inline value bytes (≤ the writer's `inline_max`).
    Inline(Vec<u8>),
    /// Segment locator for a file-backed value.
    Loc(PointLoc),
}

impl PointEntry {
    /// Entry mirroring `value_ref` (clones inline bytes).
    #[must_use]
    pub fn from_ref(value_ref: &ValueRef) -> Self {
        match value_ref {
            ValueRef::Inline { bytes, .. } => Self::Inline(bytes.clone()),
            ValueRef::File { .. } => Self::Loc(PointLoc::from_ref(value_ref)),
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
    /// near 2x SQLite). Inline values are duplicated as owned
    /// bytes (cloned once when an entry is built, after the
    /// ordered maps; reads clone them directly); file-backed
    /// values store only a copy-only [`PointLoc`] and read back
    /// through the verified-frame path. Maintained at every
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

    /// Point-index entry for `(table_id, key)`, when indexed.
    /// Point reads use this first and fall back to [`Self::get_ref`]
    /// on a miss (see the `point_index` field doc).
    #[must_use]
    pub fn point_entry(&self, table_id: u64, key: &[u8]) -> Option<&PointEntry> {
        self.point_index.get(&table_id)?.get(key)
    }

    /// Insert (or replace) one point-index entry, cloning the key
    /// and mirroring the ref. Paired with the `data` insert at
    /// every mutation site (see the `point_index` field doc).
    fn index_insert(&mut self, table_id: u64, key: &[u8], value_ref: &ValueRef) {
        if self.point_index_pending {
            return;
        }
        self.point_index
            .entry(table_id)
            .or_default()
            .insert(key.to_vec(), PointEntry::from_ref(value_ref));
    }

    /// Drop one point-index entry (paired with `data` removal).
    fn index_remove(&mut self, table_id: u64, key: &[u8]) {
        if self.point_index_pending {
            return;
        }
        if let Some(inner) = self.point_index.get_mut(&table_id) {
            inner.remove(key);
        }
    }

    /// Rebuild the point index wholesale from `data`. Used where
    /// state maps are assembled directly rather than through the
    /// apply paths (snapshot parse, hint-apply undo, compaction
    /// candidates): rare paths where a full rebuild is cheaper
    /// than tracking individual mutations.
    pub(crate) fn rebuild_point_index(&mut self) {
        self.point_index.clear();
        for (tid, map) in &self.data {
            let mut inner: FastMap<Vec<u8>, PointEntry> =
                HashMap::with_capacity_and_hasher(map.len(), BuildHasherDefault::default());
            for (key, value_ref) in map {
                inner.insert(key.clone(), PointEntry::from_ref(value_ref));
            }
            self.point_index.insert(*tid, inner);
        }
        self.point_index_pending = false;
    }

    /// Collect the point-index updates for one frame's ops, in
    /// op order (phase 0 of the two-phase frame apply; see
    /// [`Self::apply_index_plan`]). Allocations made here (key
    /// clones, and inline-entry byte clones while under the cap)
    /// are batched before the frame's ordered-map inserts so
    /// tree allocations stay contiguous. Frames whose inline
    /// put bytes exceed the cap fall back to key-only steps
    /// (entries derived at replay): cloning a whole huge frame's
    /// values into the plan would double its transient memory
    /// for no correctness gain.
    pub(crate) fn build_index_plan<'a>(
        ops: impl Iterator<Item = &'a Op>,
        locs: &[OpLoc],
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> Vec<IndexPlan> {
        const PLAN_INLINE_CAP_BYTES: usize = 128 * 1024 * 1024;
        let mut plan = Vec::new();
        let mut inline_bytes = 0usize;
        let mut capped = false;
        for (op, loc) in ops.zip(locs.iter()) {
            match op.kind {
                OpKind::Put => {
                    let entry = if capped {
                        None
                    } else if let Some(value) = &op.value {
                        if value.len() <= inline_max {
                            inline_bytes = inline_bytes.saturating_add(value.len());
                            if inline_bytes > PLAN_INLINE_CAP_BYTES {
                                capped = true;
                                None
                            } else {
                                Some(PointEntry::Inline(value.clone()))
                            }
                        } else {
                            Some(PointEntry::Loc(PointLoc {
                                segment: seg_idx,
                                offset: frame_offset
                                    + HEADER_LEN
                                    + loc.value_offset.unwrap_or_default(),
                                len: value.len() as u64,
                                frame_offset,
                                frame_len,
                            }))
                        }
                    } else {
                        None
                    };
                    plan.push(IndexPlan::Insert(op.table_id, op.key.clone(), entry));
                }
                OpKind::Delete => plan.push(IndexPlan::Remove(op.table_id, op.key.clone())),
                OpKind::DeletePrefix => {
                    plan.push(IndexPlan::Prefix(op.table_id, op.key.clone()));
                }
            }
        }
        if capped {
            for step in &mut plan {
                if let IndexPlan::Insert(_, _, entry) = step {
                    *entry = None;
                }
            }
        }
        plan
    }

    /// Replay a frame's [`Self::build_index_plan`] onto the point
    /// index (phase 2), after the ops were applied to `data` with
    /// [`Self::apply_op_owned_deferred`] (phase 1). Insert steps
    /// without a pre-cloned entry derive it from the post-frame
    /// `data` ref: if a later op in the same frame overwrote or
    /// deleted the key, derivation yields the final value (or
    /// nothing), and the later Remove/Prefix steps in plan order
    /// clear any intermediate entry — replaying the plan in op
    /// order converges to the post-frame index exactly.
    pub(crate) fn apply_index_plan(&mut self, plan: Vec<IndexPlan>) {
        if self.point_index_pending {
            return;
        }
        for step in plan {
            match step {
                IndexPlan::Insert(tid, key, entry) => {
                    let entry = entry.or_else(|| {
                        self.data
                            .get(&tid)
                            .and_then(|map| map.get(&key))
                            .map(PointEntry::from_ref)
                    });
                    if let Some(entry) = entry {
                        self.point_index.entry(tid).or_default().insert(key, entry);
                    }
                }
                IndexPlan::Remove(tid, key) => self.index_remove(tid, &key),
                IndexPlan::Prefix(tid, prefix) => {
                    if let Some(inner) = self.point_index.get_mut(&tid) {
                        let keys: Vec<Vec<u8>> = inner
                            .keys()
                            .filter(|k| k.starts_with(&prefix))
                            .cloned()
                            .collect();
                        for key in keys {
                            inner.remove(&key);
                        }
                    }
                }
            }
        }
    }

    /// Bulk-apply a frame's trailing puts by collecting them into
    /// a fresh ordered map (T1I). Valid only when every op is a
    /// put to the same non-system table, keys strictly ascend,
    /// values are present, and the table map is absent/empty —
    /// the shape of bulk loads and seed writes. `collect` bulk-
    /// builds the tree (measured ~100 ns/op vs ~240 ns for
    /// sequential inserts on the bench host). Returns the ops
    /// back untouched on any mismatch (validation completes
    /// before any mutation). The caller owns the observed-table
    /// gate (maintainer notification needs per-op apply) and
    /// installs the point index afterwards via
    /// [`Self::index_from_map`].
    pub(crate) fn try_apply_bulk_puts(
        &mut self,
        ops: Vec<(Op, OpLoc)>,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> Result<(), Vec<(Op, OpLoc)>> {
        let Some((first, _)) = ops.first() else {
            return Ok(());
        };
        let tid = first.table_id;
        if tid == SYSTEM_TABLE_ID {
            return Err(ops);
        }
        let mut prev: Option<&[u8]> = None;
        for (op, _) in &ops {
            if op.kind != OpKind::Put || op.table_id != tid || op.value.is_none() {
                return Err(ops);
            }
            if let Some(p) = prev
                && !(p < op.key.as_slice())
            {
                return Err(ops);
            }
            prev = Some(&op.key);
        }
        if self.data.get(&tid).is_some_and(|map| !map.is_empty()) {
            return Err(ops);
        }
        let mut live = 0u64;
        let map: BTreeMap<Vec<u8>, ValueRef> = ops
            .into_iter()
            .map(|(op, loc)| {
                live += loc.record_len;
                let value = op.value.unwrap_or_default();
                let value_ref =
                    Self::make_ref_owned(value, &loc, seg_idx, frame_offset, frame_len, inline_max);
                (op.key, value_ref)
            })
            .collect();
        self.data.insert(tid, map);
        self.adjust_live(seg_idx, live as i64);
        Ok(())
    }

    /// (Re)build one table's point-index inner map from its
    /// ordered map, with exact capacity (bulk collect path).
    pub(crate) fn index_from_map(&mut self, tid: u64) {
        if self.point_index_pending {
            return;
        }
        if let Some(map) = self.data.get(&tid) {
            let inner: FastMap<Vec<u8>, PointEntry> = map
                .iter()
                .map(|(key, value_ref)| (key.clone(), PointEntry::from_ref(value_ref)))
                .collect();
            self.point_index.insert(tid, inner);
        }
    }

    fn adjust_live(&mut self, segment: usize, delta: i64) {
        if let Some(meta) = self.segments.get_mut(segment) {
            meta.live_bytes =
                (i64::try_from(meta.live_bytes).unwrap_or(i64::MAX) + delta).max(0) as u64;
        }
    }

    fn make_ref_owned(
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

    fn remove_key_inner(
        &mut self,
        table_id: u64,
        key: &[u8],
        maintain_index: bool,
    ) -> Option<ValueRef> {
        let old = self.data.get_mut(&table_id)?.remove(key)?;
        if maintain_index {
            self.index_remove(table_id, key);
        }
        let (seg, len) = (old.segment(), old.record_len());
        self.adjust_live(seg, -(len as i64));
        Some(old)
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

    /// Like [`Self::apply_op_owned`] but without point-index
    /// maintenance (the caller replays a
    /// [`Self::build_index_plan`] afterwards).
    pub(crate) fn apply_op_owned_deferred(
        &mut self,
        op: Op,
        loc: &OpLoc,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> ApplyOutcome {
        self.apply_op_owned_inner(op, loc, seg_idx, frame_offset, frame_len, inline_max, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_op_owned_inner(
        &mut self,
        op: Op,
        loc: &OpLoc,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
        maintain_index: bool,
    ) -> ApplyOutcome {
        match op.kind {
            OpKind::Put => {
                let Some(value) = op.value else {
                    return ApplyOutcome {
                        replaced: None,
                        replaced_prefix: Vec::new(),
                    };
                };
                if op.table_id == SYSTEM_TABLE_ID {
                    self.register_system_entry(&op.key, &value);
                }
                let new_ref =
                    Self::make_ref_owned(value, loc, seg_idx, frame_offset, frame_len, inline_max);
                if maintain_index {
                    self.index_insert(op.table_id, &op.key, &new_ref);
                }
                let map = self.data.entry(op.table_id).or_default();
                let replaced = map.insert(op.key, new_ref);
                if let Some(old) = &replaced {
                    let (seg, len) = (old.segment(), old.record_len());
                    self.adjust_live(seg, -(len as i64));
                }
                self.adjust_live(seg_idx, loc.record_len as i64);
                ApplyOutcome {
                    replaced,
                    replaced_prefix: Vec::new(),
                }
            }
            OpKind::Delete => {
                let replaced = self.remove_key_inner(op.table_id, &op.key, maintain_index);
                ApplyOutcome {
                    replaced,
                    replaced_prefix: Vec::new(),
                }
            }
            OpKind::DeletePrefix => {
                let keys: Vec<Vec<u8>> = match self.data.get(&op.table_id) {
                    Some(map) => map
                        .range::<[u8], _>((Bound::Included(op.key.as_slice()), Bound::Unbounded))
                        .take_while(|(k, _)| k.starts_with(&op.key))
                        .map(|(k, _)| k.clone())
                        .collect(),
                    None => Vec::new(),
                };
                let mut replaced_prefix = Vec::with_capacity(keys.len());
                for key in &keys {
                    if let Some(old) = self.remove_key_inner(op.table_id, key, maintain_index) {
                        replaced_prefix.push(old);
                    }
                }
                ApplyOutcome {
                    replaced: None,
                    replaced_prefix,
                }
            }
        }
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

    fn register_system_entry(&mut self, name_bytes: &[u8], value: &[u8]) {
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
