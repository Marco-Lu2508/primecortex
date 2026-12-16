//! Hash point index mirroring the ordered per-table maps (T1I).
//!
//! `State::point_index` holds one entry per key: inline values
//! duplicated as owned bytes, file values as copy-only locators.
//! Maintenance is two-phase at frame granularity (see
//! `point_plan`): interleaving index allocations with tree
//! allocations during apply scattered the tree heap layout and
//! slowed prefix scans (measured). Entries deliberately clone
//! plain `Vec` bytes; converting to `Arc` anywhere in
//! apply/replay regressed scans ~2x (interleaved A/B).

use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use crate::db::FastHasher;
use crate::state::{State, ValueRef};

/// Per-table maps keyed with the fast non-cryptographic hasher
/// (see [`FastHasher`]): table names/ids and user keys here are
/// developer- or workload-chosen identifiers where hash-flooding
/// only slows the caller's own operations (the maps still resolve
/// collisions by equality), while SipHash measured as a per-op
/// cost on apply and lookup paths (T1I).
pub type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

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

/// Largest inline value the point index duplicates as owned
/// bytes; anything larger stores only a [`PointLoc`] (T1I
/// review: measured point_get/RSS at 20/200/2048 B — ≤64 B clone
/// reads stay lock/syscall-free and cheap, while duplicating
/// 200 B bulk values cost +200 B/key live heap (bulk1m index
/// delta +362 B/key → ~+162 with locators) for no measured
/// point_get gain once the value cache admits locator reads).
pub const POINT_INLINE_MAX_BYTES: usize = 64;

/// One point-index entry: small inline values are duplicated as
/// owned bytes (mirroring copies once, at index-build time after
/// the ordered maps are built; reads clone them straight back,
/// no locks or syscalls); larger inline values and file-backed
/// values store only their [`PointLoc`]. Entries deliberately
/// clone plain `Vec` bytes:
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
    /// Entry mirroring `value_ref`: inline bytes up to
    /// [`POINT_INLINE_MAX_BYTES`] clone as owned bytes; larger
    /// values (and all file-backed values) store only a locator.
    #[must_use]
    pub fn from_ref(value_ref: &ValueRef) -> Self {
        match value_ref {
            ValueRef::Inline { bytes, .. } if bytes.len() <= POINT_INLINE_MAX_BYTES => {
                Self::Inline(bytes.clone())
            }
            _ => Self::Loc(PointLoc::from_ref(value_ref)),
        }
    }
}

impl State {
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
    pub(crate) fn index_insert(&mut self, table_id: u64, key: &[u8], value_ref: &ValueRef) {
        if self.point_index_pending {
            return;
        }
        self.point_index
            .entry(table_id)
            .or_default()
            .insert(key.to_vec(), PointEntry::from_ref(value_ref));
    }

    /// Drop one point-index entry (paired with `data` removal).
    pub(crate) fn index_remove(&mut self, table_id: u64, key: &[u8]) {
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
}

impl crate::db::DbShared {
    /// Rebuild a deferred snapshot-load point index once, under
    /// the write lock (T1I; called from `Db::read`). No-op unless
    /// the state flag is actually pending, so a stale mirror flag
    /// costs exactly one check.
    pub(crate) fn ensure_point_index(&self) {
        if !self
            .point_index_pending
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let mut inner = self.lock_state_write();
        if inner.state.point_index_pending {
            inner.state.rebuild_point_index();
        }
        self.point_index_pending
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}
