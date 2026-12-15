//! Transaction closure handle: reads see own writes, queued
//! generations, then applied state.

use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::Arc;

use super::{DbShared, FrameOp, OverlayMap, validate_table_name};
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
    pub(crate) own_overlay: OverlayMap,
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
                let id = *self.next_table_id;
                *self.next_table_id += 1;
                self.new_tables.push((id, table.to_string()));
                id
            }
        };
        self.table_cache = Some((table.to_string(), id));
        Ok(id)
    }

    fn visible(&self, table_id: u64, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some((_, value)) = self
            .own_overlay
            .get(&table_id)
            .and_then(|entries| entries.get(key))
        {
            return Ok(value.clone());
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
        if let Some((_, value)) = self
            .own_overlay
            .get(&table_id)
            .and_then(|entries| entries.get(key))
        {
            return Ok(value.clone());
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

    fn own_put(&mut self, table_id: u64, key: &[u8], value: Option<Vec<u8>>) {
        self.own_overlay
            .entry(table_id)
            .or_default()
            .insert(key.to_vec(), (self.generation, value));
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
        let tid = self.ensure_table(table)?;
        // The pre-image is consumed only by maintainer
        // notification, which apply gates on the observed sets
        // (see the Tx field doc): for plain KV tables skip the
        // overlay/state probes and record no pre-image.
        let watched = self.observed_tables.contains(&tid) || self.observed_names.contains(table);
        let old = if watched {
            self.put_old(tid, key)?
        } else {
            None
        };
        self.own_put(tid, key, Some(value.to_vec()));
        self.ops.push(FrameOp {
            op: Op::put(tid, key.to_vec(), value.to_vec()),
            old,
            removed: Vec::new(),
        });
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
        let Some(tid) = self.resolve(table) else {
            return Ok(false);
        };
        let old = self.visible(tid, key)?;
        let existed = old.is_some();
        self.own_put(tid, key, None);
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
        if let Some(entries) = self.own_overlay.get(&tid) {
            for (key, (_, value)) in entries {
                if value.is_some() && key.starts_with(prefix) {
                    candidates.insert(key.clone());
                }
            }
        }
        let mut removed: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for key in &candidates {
            if let Some(value) = self.visible(tid, key)? {
                removed.push((key.clone(), value));
            }
        }
        for (key, _) in &removed {
            self.own_put(tid, key, None);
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
        if let Some(entries) = self.own_overlay.get(&tid) {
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
        if let Some(entries) = self.own_overlay.get(&tid) {
            for (key, (_, value)) in entries {
                if value.is_some() {
                    candidates.insert(key.clone());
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
