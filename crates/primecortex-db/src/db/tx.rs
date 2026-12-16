//! Transaction closure handle: reads see own writes, queued
//! generations, then applied state.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasherDefault;
use std::ops::Bound;
use std::sync::Arc;

use super::{DbShared, FastHasher, FrameOp, OverlayMap, validate_table_name};

/// This transaction's own-write index: `table_id -> key ->
/// (generation, Some(op_index))` for puts (index into
/// [`Tx::ops`]), `None` for tombstones. Storing op indexes instead
/// of value clones keeps a put-only transaction free of overlay
/// value copies (and their frees at commit); the index is built
/// lazily (see `overlay_live` on [`Tx`]).
pub(crate) type OwnOverlayMap =
    BTreeMap<u64, HashMap<Vec<u8>, (u64, Option<usize>), BuildHasherDefault<FastHasher>>>;
use crate::codec::frame::Op;
use crate::error::{Error, Result};
use crate::maintainer::IndexMaintainer;
use crate::state::State;

/// Transaction handle passed to `Db::write` closures. Reads see this
/// transaction's own writes, queued generations ahead of it, and the
/// latest applied state, in that order.
pub struct Tx<'a> {
    pub(crate) shared: &'a DbShared,
    pub(crate) state: &'a State,
    /// Tables with maintainers to notify, by id and by
    /// pre-registration name (see `DbInner`): when neither names
    /// this put's table, no pre-image is captured — apply's
    /// notification gate would skip it anyway. Exactness: the
    /// sets cannot change during the closure (state write lock
    /// held) nor between closure and apply within the generation
    /// (writer gate held; `define` queues behind it).
    pub(crate) observed_tables: &'a std::collections::HashSet<u64>,
    pub(crate) observed_names: &'a std::collections::HashSet<String>,
    pub(crate) group_overlay: &'a OverlayMap,
    pub(crate) group_new_tables: &'a [(u64, String, u64)],
    pub(crate) next_table_id: &'a mut u64,
    /// Own-write index (see [`OwnOverlayMap`]). Populated lazily:
    /// until `overlay_live`, puts append only to `ops` and reads
    /// resolve own writes by scanning `ops` backwards, so
    /// put-only transactions (bulk loads) pay no hash inserts or
    /// value clones. First watched put or bulk read operation
    /// materializes the index from `ops` in O(ops) once.
    pub(crate) own_overlay: OwnOverlayMap,
    /// Whether `own_overlay` currently mirrors `ops`.
    pub(crate) overlay_live: bool,
    /// Single-entry cache of the watched-verdict per table id
    /// (the observed sets cannot change during a closure: the
    /// state write lock is held and registration queues behind
    /// the writer gate).
    pub(crate) watched_cache: Option<(u64, bool)>,
    /// This transaction's group generation, stamped on every
    /// own-overlay entry at insert time so the group merge in
    /// `write` can move whole per-table maps across when the
    /// group overlay has no entry for the table yet.
    pub(crate) generation: u64,
    /// Last table resolved by `ensure_table` (name -> id): bulk
    /// closures put to one table repeatedly, and name->id is
    /// immutable within a transaction, so the cache is exact.
    pub(crate) table_cache: Option<(String, u64)>,
    pub(crate) ops: Vec<FrameOp>,
    pub(crate) new_tables: Vec<(u64, String)>,
    pub(crate) index_maintainer: Arc<IndexMaintainer>,
}

impl<'a> Tx<'a> {
    fn resolve(&self, table: &str) -> Option<u64> {
        if let Some((id, _)) = self.new_tables.iter().find(|(_, n)| n == table) {
            return Some(*id);
        }
        if let Some((id, _, _)) = self.group_new_tables.iter().find(|(_, n, _)| n == table) {
            return Some(*id);
        }
        self.state.table_id(table)
    }

    /// Table id for `table`, if known or created by this transaction.
    #[must_use]
    pub fn table_id(&self, table: &str) -> Option<u64> {
        self.resolve(table)
    }

    /// Resolve or create `table`; a created table is registered in the
    /// same frame (`__tables` put) as its first write.
    pub fn ensure_table(&mut self, table: &str) -> Result<u64> {
        if let Some((name, id)) = &self.table_cache
            && name == table
        {
            return Ok(*id);
        }
        validate_table_name(table)?;
        let id = match self.resolve(table) {
            Some(id) => id,
            None => {
                // E20: a read-only handle may resolve existing
                // tables (index registration on open) but never
                // creates one.
                if self.shared.options.read_only {
                    return Err(Error::Unsupported("read-only database handle".into()));
                }
                // DB-12: never allocate u64::MAX (incrementing past
                // it would wrap); crafted/system state can push the
                // allocator to the top legitimately only by filling
                // every id below it, which this guard reports instead.
                if *self.next_table_id == u64::MAX {
                    return Err(Error::Codec("table id space exhausted".into()));
                }
                let id = *self.next_table_id;
                *self.next_table_id += 1;
                self.new_tables.push((id, table.to_string()));
                id
            }
        };
        self.table_cache = Some((table.to_string(), id));
        Ok(id)
    }

    /// Resolve this transaction's own write for `(table_id, key)`:
    /// `Some(Some(value))` for an own put, `Some(None)` for an own
    /// delete, `None` when own ops never touched the key. With a
    /// live overlay this is a map probe; otherwise a backwards
    /// `ops` scan where the first op affecting the key decides
    /// (puts, deletes and delete-prefixes in program order).
    fn own_visible(&self, table_id: u64, key: &[u8]) -> Option<Option<Vec<u8>>> {
        if self.overlay_live {
            return self
                .own_overlay
                .get(&table_id)
                .and_then(|entries| entries.get(key))
                .map(|&(_, idx)| idx.and_then(|i| self.ops[i].op.value.clone()));
        }
        for fop in self.ops.iter().rev() {
            let op = &fop.op;
            if op.table_id != table_id {
                continue;
            }
            match op.kind {
                crate::codec::frame::OpKind::Put if op.key == key => {
                    return Some(op.value.clone());
                }
                crate::codec::frame::OpKind::Delete if op.key == key => return Some(None),
                crate::codec::frame::OpKind::DeletePrefix if key.starts_with(&op.key) => {
                    return Some(None);
                }
                _ => {}
            }
        }
        None
    }

    /// Build `own_overlay` from `ops` (once per transaction) and
    /// mark it live; later own writes maintain it incrementally.
    fn materialize_overlay(&mut self) {
        if self.overlay_live {
            return;
        }
        // Collect first (own_put_idx needs &mut self while ops are
        // borrowed); key clones here are the map's own keys.
        let mut entries: Vec<(u64, Vec<u8>, Option<usize>)> = Vec::with_capacity(self.ops.len());
        for (idx, fop) in self.ops.iter().enumerate() {
            let op = &fop.op;
            match op.kind {
                crate::codec::frame::OpKind::Put => {
                    entries.push((op.table_id, op.key.clone(), Some(idx)));
                }
                crate::codec::frame::OpKind::Delete => {
                    entries.push((op.table_id, op.key.clone(), None));
                }
                crate::codec::frame::OpKind::DeletePrefix => {
                    for (removed_key, _) in &fop.removed {
                        entries.push((op.table_id, removed_key.clone(), None));
                    }
                }
            }
        }
        for (table_id, key, value) in entries {
            self.own_put_idx(table_id, &key, value);
        }
        self.overlay_live = true;
    }

    fn visible(&self, table_id: u64, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(value) = self.own_visible(table_id, key) {
            return Ok(value);
        }
        if !self.group_overlay.is_empty()
            && let Some((_, value)) = self
                .group_overlay
                .get(&table_id)
                .and_then(|entries| entries.get(key))
        {
            return Ok(value.clone());
        }
        self.shared.materialize(self.state, table_id, key)
    }

    /// Pre-image for `put`: overlay values win; a key absent from
    /// state records `old = None` on existence alone (no value
    /// bytes are read); an existing key materializes exactly as
    /// `visible` does (maintainer notification in `apply` needs
    /// the old bytes for overwrites).
    fn put_old(&self, table_id: u64, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(value) = self.own_visible(table_id, key) {
            return Ok(value);
        }
        if !self.group_overlay.is_empty()
            && let Some((_, value)) = self
                .group_overlay
                .get(&table_id)
                .and_then(|entries| entries.get(key))
        {
            return Ok(value.clone());
        }
        if self.state.get_ref(table_id, key).is_none() {
            return Ok(None);
        }
        self.shared.materialize(self.state, table_id, key)
    }

    fn own_put_idx(&mut self, table_id: u64, key: &[u8], op_idx: Option<usize>) {
        self.own_overlay
            .entry(table_id)
            .or_default()
            .insert(key.to_vec(), (self.generation, op_idx));
    }

    /// Watched-verdict for `table` (maintainer notification on its
    /// table), cached per table id for the closure's duration.
    fn watched(&mut self, table_id: u64, table: &str) -> bool {
        if let Some((id, verdict)) = self.watched_cache
            && id == table_id
        {
            return verdict;
        }
        let verdict =
            self.observed_tables.contains(&table_id) || self.observed_names.contains(table);
        self.watched_cache = Some((table_id, verdict));
        verdict
    }

    /// Fetch the visible value for `(table, key)`.
    pub fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(tid) = self.resolve(table) else {
            return Ok(None);
        };
        self.visible(tid, key)
    }

    /// Insert or replace a value (creating the table on first write).
    pub fn put(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<()> {
        if self.shared.options.read_only {
            return Err(Error::Unsupported("read-only database handle".into()));
        }
        let tid = self.ensure_table(table)?;
        // The pre-image is consumed only by maintainer
        // notification, which apply gates on the observed sets
        // (see the Tx field doc): for plain KV tables skip the
        // overlay/state probes and record no pre-image. A watched
        // put needs O(1) pre-images for the rest of the closure,
        // so it materializes the own index on first use.
        let watched = self.watched(tid, table);
        if watched && !self.overlay_live {
            self.materialize_overlay();
        }
        let old = if watched {
            self.put_old(tid, key)?
        } else {
            None
        };
        let idx = self.ops.len();
        self.ops.push(FrameOp {
            op: Op::put(tid, key.to_vec(), value.to_vec()),
            old,
            removed: Vec::new(),
        });
        if self.overlay_live {
            self.own_put_idx(tid, key, Some(idx));
        }
        Ok(())
    }

    /// JSON-encode and store a value (creating the table on first write).
    pub fn put_json<T: serde::Serialize>(
        &mut self,
        table: &str,
        key: &[u8],
        value: &T,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.put(table, key, &bytes)
    }

    /// Fetch and JSON-decode a value.
    pub fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        table: &str,
        key: &[u8],
    ) -> Result<Option<T>> {
        match self.get(table, key)? {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Delete one key; returns whether a visible value existed.
    pub fn delete(&mut self, table: &str, key: &[u8]) -> Result<bool> {
        if self.shared.options.read_only {
            return Err(Error::Unsupported("read-only database handle".into()));
        }
        let Some(tid) = self.resolve(table) else {
            return Ok(false);
        };
        let old = self.visible(tid, key)?;
        let existed = old.is_some();
        if self.overlay_live {
            self.own_put_idx(tid, key, None);
        }
        if existed {
            self.ops.push(FrameOp {
                op: Op::delete(tid, key.to_vec()),
                old,
                removed: Vec::new(),
            });
        }
        Ok(existed)
    }

    /// Delete every visible key with `prefix`; returns the count removed.
    pub fn delete_prefix(&mut self, table: &str, prefix: &[u8]) -> Result<u64> {
        if self.shared.options.read_only {
            return Err(Error::Unsupported("read-only database handle".into()));
        }
        let Some(tid) = self.resolve(table) else {
            return Ok(0);
        };
        let mut candidates: BTreeSet<Vec<u8>> = BTreeSet::new();
        if let Some(map) = self.state.data.get(&tid) {
            for (key, _) in map
                .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
                .take_while(|(k, _)| k.starts_with(prefix))
            {
                candidates.insert(key.clone());
            }
        }
        if let Some(entries) = self.group_overlay.get(&tid) {
            for (key, (_, value)) in entries {
                if value.is_some() && key.starts_with(prefix) {
                    candidates.insert(key.clone());
                }
            }
        }
        if self.overlay_live {
            if let Some(entries) = self.own_overlay.get(&tid) {
                for (key, (_, idx)) in entries {
                    if idx.is_some() && key.starts_with(prefix) {
                        candidates.insert(key.clone());
                    }
                }
            }
        } else {
            for fop in &self.ops {
                let op = &fop.op;
                if op.table_id != tid {
                    continue;
                }
                match op.kind {
                    crate::codec::frame::OpKind::Put | crate::codec::frame::OpKind::Delete => {
                        if op.key.starts_with(prefix) {
                            candidates.insert(op.key.clone());
                        }
                    }
                    crate::codec::frame::OpKind::DeletePrefix => {
                        for (removed_key, _) in &fop.removed {
                            if removed_key.starts_with(prefix) {
                                candidates.insert(removed_key.clone());
                            }
                        }
                    }
                }
            }
        }
        let mut removed: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for key in &candidates {
            if let Some(value) = self.visible(tid, key)? {
                removed.push((key.clone(), value));
            }
        }
        if self.overlay_live {
            for (key, _) in &removed {
                self.own_put_idx(tid, key, None);
            }
        }
        let count = removed.len() as u64;
        if count > 0 {
            self.ops.push(FrameOp {
                op: Op::delete_prefix(tid, prefix.to_vec()),
                old: None,
                removed,
            });
        }
        Ok(count)
    }

    /// Visible keys of `table` starting with `prefix`, merging applied
    /// state, queued generations, and this transaction's own writes.
    fn visible_keys(&self, tid: u64, prefix: &[u8]) -> BTreeSet<Vec<u8>> {
        let mut keys: BTreeSet<Vec<u8>> = BTreeSet::new();
        if let Some(map) = self.state.data.get(&tid) {
            for (key, _) in map
                .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
                .take_while(|(k, _)| k.starts_with(prefix))
            {
                keys.insert(key.clone());
            }
        }
        if let Some(entries) = self.group_overlay.get(&tid) {
            for (key, (_, value)) in entries {
                if key.starts_with(prefix) {
                    if value.is_some() {
                        keys.insert(key.clone());
                    } else {
                        keys.remove(key);
                    }
                }
            }
        }
        if self.overlay_live {
            if let Some(entries) = self.own_overlay.get(&tid) {
                for (key, (_, idx)) in entries {
                    if key.starts_with(prefix) {
                        if idx.is_some() {
                            keys.insert(key.clone());
                        } else {
                            keys.remove(key);
                        }
                    }
                }
            }
        } else {
            // Replay own ops in order over the candidate set.
            for fop in &self.ops {
                let op = &fop.op;
                if op.table_id != tid {
                    continue;
                }
                match op.kind {
                    crate::codec::frame::OpKind::Put if op.key.starts_with(prefix) => {
                        keys.insert(op.key.clone());
                    }
                    crate::codec::frame::OpKind::Delete if op.key.starts_with(prefix) => {
                        keys.remove(&op.key);
                    }
                    crate::codec::frame::OpKind::DeletePrefix => {
                        keys.retain(|k| !k.starts_with(&op.key));
                    }
                    _ => {}
                }
            }
        }
        keys
    }

    /// Prefix scan over the visible state (applied, queued, own).
    pub fn scan_prefix(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(tid) = self.resolve(table) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for key in self.visible_keys(tid, prefix) {
            if let Some(value) = self.visible(tid, &key)? {
                out.push((key, value));
            }
        }
        Ok(out)
    }

    /// Number of visible keys with `prefix` (values are not read).
    pub fn count_prefix(&self, table: &str, prefix: &[u8]) -> Result<usize> {
        let Some(tid) = self.resolve(table) else {
            return Ok(0);
        };
        Ok(self.visible_keys(tid, prefix).len())
    }

    /// Secondary-index lookup over the visible state: candidate
    /// primaries come from the applied index plus queued/own overlay
    /// keys, then each candidate's visible value is re-extracted so
    /// own writes and deletes are honoured. Ordered by
    /// `(index_key, primary_key)`, like [`super::view::ReadView`].
    pub fn index_scan(
        &self,
        table: &str,
        index: &str,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(tid) = self.resolve(table) else {
            return Err(Error::TableNotFound(table.to_string()));
        };
        let Some(extract) = self.index_maintainer.extractor(table, index) else {
            return Err(Error::IndexNotFound(format!("{table}/{index}")));
        };
        let mut candidates: BTreeSet<Vec<u8>> = BTreeSet::new();
        if let Some(pairs) = self.index_maintainer.scan(table, index, prefix) {
            for (_, primary) in pairs {
                candidates.insert(primary);
            }
        }
        if let Some(entries) = self.group_overlay.get(&tid) {
            for (key, (_, value)) in entries {
                if value.is_some() {
                    let visible_now = self.visible(tid, key)?;
                    if let Some(bytes) = visible_now
                        && extract(&bytes).iter().any(|k| k.starts_with(prefix))
                    {
                        candidates.insert(key.clone());
                    }
                }
            }
        }
        if self.overlay_live {
            if let Some(entries) = self.own_overlay.get(&tid) {
                for (key, (_, idx)) in entries {
                    if idx.is_some() {
                        candidates.insert(key.clone());
                    }
                }
            }
        } else {
            for fop in &self.ops {
                let op = &fop.op;
                if op.table_id == tid && op.kind == crate::codec::frame::OpKind::Put {
                    candidates.insert(op.key.clone());
                }
            }
        }
        let mut hits: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
        for primary in candidates {
            if let Some(bytes) = self.visible(tid, &primary)? {
                for ikey in extract(&bytes) {
                    if ikey.starts_with(prefix) {
                        hits.push((ikey, primary.clone(), bytes.clone()));
                    }
                }
            }
        }
        hits.sort();
        Ok(hits.into_iter().map(|(_, k, v)| (k, v)).collect())
    }
}
