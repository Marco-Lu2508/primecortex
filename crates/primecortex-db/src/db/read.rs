//! Read path: value materialization, the consistent read view, and
//! `Db::read` convenience methods.

use std::fs::File;

use serde::de::DeserializeOwned;

use super::{Db, DbShared, Stats};
use crate::error::{Error, Result};
use crate::state::{State, ValueRef};

impl DbShared {
    /// Read raw value bytes from a segment at absolute `offset`.
    pub(crate) fn read_segment_value(
        &self,
        segment_name: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>> {
        let len = usize::try_from(len)
            .map_err(|_| Error::Codec("value length overflow".into()))?;
        let mut buf = vec![0u8; len];
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let mut readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
            if !readers.contains_key(segment_name) {
                let file = File::open(self.dir.join(segment_name))?;
                readers.insert(segment_name.to_string(), file);
            }
            let Some(file) = readers.get(segment_name) else {
                return Err(Error::Codec("segment reader missing".into()));
            };
            let mut done = 0usize;
            while done < len {
                let n = file.read_at(&mut buf[done..], offset + done as u64)?;
                if n == 0 {
                    return Err(Error::Codec("short read in segment".into()));
                }
                done += n;
            }
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = File::open(self.dir.join(segment_name))?;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buf)?;
        }
        Ok(buf)
    }

    /// Materialize one value reference (inline clone or cached file read).
    /// Only values above `inline_max` enter the cache.
    pub(crate) fn materialize_ref(
        &self,
        state: &State,
        value_ref: &ValueRef,
    ) -> Result<Vec<u8>> {
        if let Some(bytes) = value_ref.inline_bytes() {
            return Ok(bytes.to_vec());
        }
        let ValueRef::File {
            segment,
            offset,
            len,
            ..
        } = value_ref
        else {
            return Ok(Vec::new());
        };
        let cache_key = (*segment, *offset, *len);
        if let Some(cached) = self.cache.get(&cache_key) {
            return Ok(cached);
        }
        let Some(meta) = state.segments.get(*segment) else {
            return Err(Error::Corruption {
                segment: format!("<segment {segment}>"),
                offset: *offset,
            });
        };
        let bytes = self.read_segment_value(&meta.name, *offset, *len)?;
        if (*len as usize) > self.options.inline_max {
            self.cache.put(cache_key, bytes.clone());
        }
        Ok(bytes)
    }

    /// Materialize the current value for `(table_id, key)`, if present.
    pub(crate) fn materialize(
        &self,
        state: &State,
        table_id: u64,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        match state.get_ref(table_id, key) {
            Some(value_ref) => Ok(Some(self.materialize_ref(state, value_ref)?)),
            None => Ok(None),
        }
    }

    /// Materialize every `(key, value)` pair of a table, in key order.
    pub(crate) fn table_entries(
        &self,
        state: &State,
        table_id: u64,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        if let Some(map) = state.data.get(&table_id) {
            for (key, value_ref) in map {
                let value = self.materialize_ref(state, value_ref)?;
                out.push((key.clone(), value));
            }
        }
        Ok(out)
    }

}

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
        let mut out = Vec::new();
        if let Some(map) = self.inner.state.data.get(&tid) {
            let range: Box<dyn Iterator<Item = (&Vec<u8>, &ValueRef)>> =
                if end.is_empty() {
                    Box::new(map.range(start.to_vec()..))
                } else {
                    Box::new(map.range(start.to_vec()..end.to_vec()))
                };
            for (key, value_ref) in range {
                out.push((key.clone(), self.shared.materialize_ref(&self.inner.state, value_ref)?));
            }
        }
        Ok(out)
    }

    /// Number of keys with `prefix` (values are not read).
    #[must_use]
    pub fn count_prefix(&self, table: &str, prefix: &[u8]) -> usize {
        let Some(tid) = self.table_id(table) else {
            return 0;
        };
        match self.inner.state.data.get(&tid) {
            Some(map) => map
                .range(prefix.to_vec()..)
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

    fn scan_keys(
        &self,
        tid: u64,
        prefix: &[u8],
        reverse: bool,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        if let Some(map) = self.inner.state.data.get(&tid) {
            if reverse {
                for (key, value_ref) in map.range(prefix.to_vec()..).rev() {
                    if !key.starts_with(prefix) {
                        break;
                    }
                    out.push((key.clone(), self.shared.materialize_ref(&self.inner.state, value_ref)?));
                }
            } else {
                for (key, value_ref) in map.range(prefix.to_vec()..) {
                    if !key.starts_with(prefix) {
                        break;
                    }
                    out.push((key.clone(), self.shared.materialize_ref(&self.inner.state, value_ref)?));
                }
            }
        }
        Ok(out)
    }
}

impl Db {
    /// Run `f` against a consistent read view. With `read_catch_up`
    /// enabled (default) frames appended by other processes are applied
    /// first; no file lock is taken (frames are append-only and
    /// CRC-checked, a partially appended frame is simply not applied).
    pub fn read<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&ReadView<'_>) -> Result<T>,
    {
        self.shared.catch_up()?;
        let inner = self.shared.lock_state_read();
        f(&ReadView::new(&self.shared, &inner))
    }

    /// Fetch one raw value (catch-up per options).
    pub fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.read(|r| r.get(table, key))
    }

    /// Prefix scan (catch-up per options).
    pub fn scan_prefix(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.read(|r| r.scan_prefix(table, prefix))
    }

    /// Range scan `[start, end)`; empty `end` is unbounded.
    pub fn scan_range(
        &self,
        table: &str,
        start: &[u8],
        end: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.read(|r| r.scan_range(table, start, end))
    }

    /// Reverse prefix scan.
    pub fn scan_rev(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.read(|r| r.scan_rev(table, prefix))
    }

    /// Number of keys with `prefix`.
    pub fn count_prefix(&self, table: &str, prefix: &[u8]) -> Result<usize> {
        self.read(|r| Ok(r.count_prefix(table, prefix)))
    }

    /// Secondary-index lookup (see [`ReadView::index_scan`]).
    pub fn index_scan(
        &self,
        table: &str,
        index: &str,
        prefix: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.read(|r| r.index_scan(table, index, prefix))
    }

    /// Point-in-time counters (catches up first, per options).
    pub fn stats(&self) -> Result<Stats> {
        self.shared.catch_up()?;
        let inner = self.shared.lock_state_read();
        let state = &inner.state;
        let total_bytes: u64 = state.segments.iter().map(|m| m.len).sum();
        let live_bytes: u64 = state.segments.iter().map(|m| m.live_bytes).sum();
        Ok(Stats {
            generation: inner.manifest.generation,
            segments: state.segments.len(),
            total_bytes,
            live_bytes,
            dead_bytes: total_bytes.saturating_sub(live_bytes),
            keys: state.key_count(),
            tables: state.tables_by_name.len(),
            last_txid: state.last_txid,
            active_segment_bytes: state
                .segments
                .last()
                .map(|m| m.len)
                .unwrap_or_default(),
            cache_entries: self.shared.cache.len(),
            cache_bytes: self.shared.cache.bytes(),
            repaired_bytes: self.shared.repaired_bytes,
        })
    }
}
