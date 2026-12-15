//! Consistent read view handed to `Db::read` closures.

use std::ops::Bound;

use serde::de::DeserializeOwned;

use super::DbShared;
use crate::error::{Error, Result};
use crate::state::ValueRef;

/// Consistent read view handed to `Db::read` closures. All methods read
/// the state as of the closure start (after catch-up, when enabled).
pub struct ReadView<'a> {
    shared: &'a DbShared,
    inner: &'a super::DbInner,
}

impl<'a> ReadView<'a> {
    pub(crate) fn new(shared: &'a DbShared, inner: &'a super::DbInner) -> Self {
        Self { shared, inner }
    }

    fn table_id(&self, table: &str) -> Option<u64> {
        self.inner.state.table_id(table)
    }

    /// Fetch one raw value.
    pub fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(tid) = self.table_id(table) else {
            return Ok(None);
        };
        self.shared.materialize(&self.inner.state, tid, key)
    }

    /// Fetch and JSON-decode one value.
    pub fn get_json<V: DeserializeOwned>(&self, table: &str, key: &[u8]) -> Result<Option<V>> {
        match self.get(table, key)? {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    /// All `(key, value)` pairs whose key starts with `prefix`, in order.
    pub fn scan_prefix(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(tid) = self.table_id(table) else {
            return Ok(Vec::new());
        };
        self.scan_keys(tid, prefix, false)
    }

    /// Prefix scan in reverse key order.
    pub fn scan_rev(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(tid) = self.table_id(table) else {
            return Ok(Vec::new());
        };
        self.scan_keys(tid, prefix, true)
    }

    /// Pairs with `start <= key < end`, in order. An empty `end` means
    /// unbounded above.
    pub fn scan_range(
        &self,
        table: &str,
        start: &[u8],
        end: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(tid) = self.table_id(table) else {
            return Ok(Vec::new());
        };
        let mut rows: Vec<(&Vec<u8>, &ValueRef)> = Vec::new();
        if let Some(map) = self.inner.state.data.get(&tid) {
            let range: Box<dyn Iterator<Item = (&Vec<u8>, &ValueRef)>> = if end.is_empty() {
                Box::new(map.range::<[u8], _>((Bound::Included(start), Bound::Unbounded)))
            } else {
                Box::new(map.range::<[u8], _>((Bound::Included(start), Bound::Excluded(end))))
            };
            rows.extend(range);
        }
        let refs: Vec<&ValueRef> = rows.iter().map(|&(_, v)| v).collect();
        let values = self
            .shared
            .materialize_refs_batch(&self.inner.state, &refs)?;
        Ok(rows
            .into_iter()
            .map(|(k, _)| k.clone())
            .zip(values)
            .collect())
    }

    /// Number of keys with `prefix` (values are not read).
    #[must_use]
    pub fn count_prefix(&self, table: &str, prefix: &[u8]) -> usize {
        let Some(tid) = self.table_id(table) else {
            return 0;
        };
        match self.inner.state.data.get(&tid) {
            Some(map) => map
                .range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
                .take_while(|(key, _)| key.starts_with(prefix))
                .count(),
            None => 0,
        }
    }

    /// Secondary-index lookup: `(primary_key, value)` pairs whose index
    /// key starts with `prefix`, ordered by `(index_key, primary_key)`.
    pub fn index_scan(
        &self,
        table: &str,
        index: &str,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let Some(tid) = self.table_id(table) else {
            return Err(Error::TableNotFound(table.to_string()));
        };
        let Some(pairs) = self.inner.index_maintainer.scan(table, index, prefix) else {
            return Err(Error::IndexNotFound(format!("{table}/{index}")));
        };
        let mut out = Vec::with_capacity(pairs.len());
        for (_, primary) in pairs {
            if let Some(value) = self.shared.materialize(&self.inner.state, tid, &primary)? {
                out.push((primary, value));
            }
        }
        Ok(out)
    }

    /// Full-text BM25 search: `(primary_key, score)` by score
    /// descending, then key. `prefix` optionally restricts results to
    /// primary keys starting with it. An empty query matches nothing.
    pub fn search_text(
        &self,
        table: &str,
        query: &str,
        mode: crate::fts::FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Result<Vec<(Vec<u8>, f64)>> {
        if self.table_id(table).is_none() {
            return Err(Error::TableNotFound(table.to_string()));
        }
        self.inner
            .fts_maintainer
            .search(table, query, mode, prefix, k)
            .ok_or_else(|| Error::IndexNotFound(format!("{table}/fts")))
    }

    /// Full-text BM25 search with last-term prefix expansion (see
    /// [`crate::FtsMaintainer::search_term_prefix`]).
    pub fn search_text_term_prefix(
        &self,
        table: &str,
        query: &str,
        mode: crate::fts::FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
        max_expanded_terms: usize,
    ) -> Result<Vec<(Vec<u8>, f64)>> {
        if self.table_id(table).is_none() {
            return Err(Error::TableNotFound(table.to_string()));
        }
        self.inner
            .fts_maintainer
            .search_term_prefix(table, query, mode, prefix, k, max_expanded_terms)
            .ok_or_else(|| Error::IndexNotFound(format!("{table}/fts")))
    }

    /// Brute-force cosine vector search: `(primary_key, score)` by
    /// score descending, then key. `prefix` optionally restricts
    /// results to primary keys starting with it. A wrong-dimension or
    /// zero query vector matches nothing.
    pub fn search_vector(
        &self,
        table: &str,
        query: &[f32],
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Result<Vec<(Vec<u8>, f32)>> {
        if self.table_id(table).is_none() {
            return Err(Error::TableNotFound(table.to_string()));
        }
        self.inner
            .vector_maintainer
            .search(table, query, prefix, k)
            .ok_or_else(|| Error::IndexNotFound(format!("{table}/vector")))
    }

    fn scan_keys(&self, tid: u64, prefix: &[u8], reverse: bool) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut rows: Vec<(&Vec<u8>, &ValueRef)> = Vec::new();
        if let Some(map) = self.inner.state.data.get(&tid) {
            for (key, value_ref) in
                map.range::<[u8], _>((Bound::Included(prefix), Bound::Unbounded))
            {
                if !key.starts_with(prefix) {
                    break;
                }
                rows.push((key, value_ref));
            }
        }
        let refs: Vec<&ValueRef> = rows.iter().map(|&(_, v)| v).collect();
        let values = self
            .shared
            .materialize_refs_batch(&self.inner.state, &refs)?;
        let mut out: Vec<(Vec<u8>, Vec<u8>)> = rows
            .into_iter()
            .map(|(k, _)| k.clone())
            .zip(values)
            .collect();
        if reverse {
            out.reverse();
        }
        Ok(out)
    }
}
