//! Read path: value materialization, the consistent read view, and
//! `Db::read` convenience methods.

use std::fs::File;

use super::view::ReadView;
use super::{Db, DbShared, Stats};
use crate::error::{Error, Result};
use crate::state::{State, ValueRef};

impl DbShared {
    /// Read raw value bytes from a segment at absolute `offset`.
    /// The cached reader slot is name-checked: a segment layout
    /// change that reused this index reopens instead of reading
    /// the wrong file.
    pub(crate) fn read_segment_value(
        &self,
        segment_idx: usize,
        segment_name: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>> {
        let len = usize::try_from(len).map_err(|_| Error::Codec("value length overflow".into()))?;
        let mut buf = vec![0u8; len];
        let mut readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
        if readers.len() <= segment_idx {
            readers.resize_with(segment_idx + 1, || None);
        }
        let slot = &mut readers[segment_idx];
        if slot.as_ref().is_none_or(|(name, _)| name != segment_name) {
            let file = File::open(self.dir.join(segment_name))?;
            *slot = Some((segment_name.to_string(), file));
        }
        let Some((_, file)) = slot.as_ref() else {
            return Err(Error::Codec("segment reader missing".into()));
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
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
            let mut file_ref = file;
            file_ref.seek(SeekFrom::Start(offset))?;
            file_ref.read_exact(&mut buf)?;
        }
        Ok(buf)
    }

    /// Materialize one value reference (inline clone or cached file read).
    /// Only values above `inline_max` enter the cache.
    pub(crate) fn materialize_ref(&self, state: &State, value_ref: &ValueRef) -> Result<Vec<u8>> {
        if let Some(bytes) = value_ref.inline_bytes() {
            return Ok(bytes.to_vec());
        }
        let ValueRef::File {
            segment,
            offset,
            len,
            frame_offset,
            frame_len,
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
        // Lazy value CRC: on first read of a frame, re-read it and
        // verify its header-inclusive CRC before returning any of
        // its bytes (mismatch is corruption, never silently
        // returned data). Later values in the same frame skip
        // straight to their bytes via the verified-frame set.
        let frame_key = (*segment, *frame_offset, *frame_len);
        let bytes = if *frame_len > 0 && self.frame_verified(&frame_key) {
            self.read_segment_value(*segment, &meta.name, *offset, *len)?
        } else if *frame_len > 0 {
            let frame = self.read_segment_value(*segment, &meta.name, *frame_offset, *frame_len)?;
            let corrupt = || Error::Corruption {
                segment: meta.name.clone(),
                offset: *frame_offset,
            };
            if frame.len() < 12 || frame[..4] != crate::codec::frame::MAGIC {
                return Err(corrupt());
            }
            let payload_len = u32::from_le_bytes(frame[4..8].try_into().unwrap_or_default()) as u64;
            if payload_len + 12 != *frame_len {
                return Err(corrupt());
            }
            let stored = u32::from_le_bytes(frame[8..12].try_into().unwrap_or_default());
            let mut hasher = crate::codec::crc::Crc32c::new();
            hasher.update(&frame[4..8]);
            hasher.update(&frame[12..]);
            if hasher.finish() != stored {
                return Err(corrupt());
            }
            self.mark_frame_verified(frame_key);
            let rel = offset.checked_sub(*frame_offset).ok_or_else(corrupt)? as usize;
            let end = rel.checked_add(*len as usize).ok_or_else(corrupt)?;
            frame.get(rel..end).ok_or_else(corrupt)?.to_vec()
        } else {
            self.read_segment_value(*segment, &meta.name, *offset, *len)?
        };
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
        self.shared.ensure_segment_readers(&inner.state);
        f(&ReadView::new(&self.shared, &inner))
    }

    /// Read with one stale-generation retry: if materialization hits
    /// a segment a peer compaction just unlinked (or a frame from
    /// the old generation), catch up to the newest generation —
    /// regardless of `read_catch_up` — and run the read once more.
    /// Used by the convenience readers; `Db::read` itself takes an
    /// `FnOnce` closure and cannot be re-run, but its proactively
    /// opened segment handles cover the same race on Unix.
    fn read_with_retry<T, F>(&self, f: F) -> Result<T>
    where
        F: Fn(&ReadView<'_>) -> Result<T>,
    {
        match self.read(|r| f(r)) {
            Err(e) if crate::db::catch_up::is_stale_generation_error(&e) => {
                self.shared.force_catch_up()?;
                self.read(|r| f(r))
            }
            other => other,
        }
    }

    /// Fetch one raw value (catch-up per options).
    pub fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.read_with_retry(|r| r.get(table, key))
    }

    /// Prefix scan (catch-up per options).
    pub fn scan_prefix(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.read_with_retry(|r| r.scan_prefix(table, prefix))
    }

    /// Range scan `[start, end)`; empty `end` is unbounded.
    pub fn scan_range(
        &self,
        table: &str,
        start: &[u8],
        end: &[u8],
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.read_with_retry(|r| r.scan_range(table, start, end))
    }

    /// Reverse prefix scan.
    pub fn scan_rev(&self, table: &str, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        self.read_with_retry(|r| r.scan_rev(table, prefix))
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
        self.read_with_retry(|r| r.index_scan(table, index, prefix))
    }

    /// Full-text BM25 search (see [`ReadView::search_text`]).
    pub fn search_text(
        &self,
        table: &str,
        query: &str,
        mode: crate::fts::FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Result<Vec<(Vec<u8>, f64)>> {
        self.read_with_retry(|r| r.search_text(table, query, mode, prefix, k))
    }

    /// Full-text BM25 search with last-term prefix expansion (see
    /// [`ReadView::search_text_term_prefix`]).
    pub fn search_text_term_prefix(
        &self,
        table: &str,
        query: &str,
        mode: crate::fts::FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
        max_expanded_terms: usize,
    ) -> Result<Vec<(Vec<u8>, f64)>> {
        self.read_with_retry(|r| {
            r.search_text_term_prefix(table, query, mode, prefix, k, max_expanded_terms)
        })
    }

    /// Brute-force cosine vector search (see
    /// [`ReadView::search_vector`]).
    pub fn search_vector(
        &self,
        table: &str,
        query: &[f32],
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Result<Vec<(Vec<u8>, f32)>> {
        self.read_with_retry(|r| r.search_vector(table, query, prefix, k))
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
            active_segment_bytes: state.segments.last().map(|m| m.len).unwrap_or_default(),
            cache_entries: self.shared.cache.len(),
            cache_bytes: self.shared.cache.bytes(),
            repaired_bytes: self.shared.repaired_bytes,
            fts_bytes: inner.fts_maintainer.memory_bytes(),
            vector_bytes: inner.vector_maintainer.memory_bytes(),
            vector_wrong_dims: inner.vector_maintainer.wrong_dims(),
            vector_zero_vectors: inner.vector_maintainer.zero_vectors(),
            snapshot_ignored: inner.snapshot_ignored,
            trash_files: inner.manifest.trash.len(),
            throttled_commits: self
                .shared
                .throttled_commits
                .load(std::sync::atomic::Ordering::Relaxed),
            compactions: self
                .shared
                .compactions
                .load(std::sync::atomic::Ordering::Relaxed),
            snapshots_taken: self
                .shared
                .snapshots_taken
                .load(std::sync::atomic::Ordering::Relaxed),
            last_snapshot_bytes: inner.last_snapshot_size,
            bytes_since_snapshot: inner.appended_since_snapshot,
        })
    }
}
