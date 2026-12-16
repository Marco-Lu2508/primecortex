//! Read path: value materialization, the consistent read view, and
//! `Db::read` convenience methods.

use std::fs::File;

use super::SegReader;
use super::view::ReadView;
use super::{Db, DbShared, Stats};
use crate::error::{Error, Result};
use crate::state::{PointEntry, State, ValueRef};

/// Copy one value out of a closed-segment mapping (bounds are
/// corruption, never a panic or a short slice).
fn copy_mapped(map: &memmap2::Mmap, segment_name: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
    let start =
        usize::try_from(offset).map_err(|_| Error::Codec("value offset overflow".into()))?;
    let end = start
        .checked_add(
            usize::try_from(len).map_err(|_| Error::Codec("value length overflow".into()))?,
        )
        .ok_or_else(|| Error::Codec("value offset overflow".into()))?;
    map.get(start..end)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| Error::Corruption {
            segment: segment_name.to_string(),
            offset,
        })
}

/// Verify one frame's header-inclusive CRC32C over `frame`
/// (magic, length, CRC), mapping every mismatch to corruption at
/// `frame_offset`.
pub(crate) fn verify_frame_bytes(
    frame: &[u8],
    segment_name: &str,
    frame_offset: u64,
    frame_len: u64,
) -> Result<()> {
    let corrupt = || Error::Corruption {
        segment: segment_name.to_string(),
        offset: frame_offset,
    };
    if frame.len() < 12 || frame[..4] != crate::codec::frame::MAGIC {
        return Err(corrupt());
    }
    let payload_len = u32::from_le_bytes(frame[4..8].try_into().unwrap_or_default()) as u64;
    if payload_len + 12 != frame_len {
        return Err(corrupt());
    }
    let stored = u32::from_le_bytes(frame[8..12].try_into().unwrap_or_default());
    let mut hasher = crate::codec::crc::Crc32c::new();
    hasher.update(&frame[4..8]);
    hasher.update(&frame[12..]);
    if hasher.finish() != stored {
        return Err(corrupt());
    }
    Ok(())
}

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
            *slot = Some((segment_name.to_string(), SegReader::File(file)));
        }
        let Some((_, reader)) = slot.as_ref() else {
            return Err(Error::Codec("segment reader missing".into()));
        };
        match reader {
            SegReader::Mapped { map, .. } => {
                let start = usize::try_from(offset)
                    .map_err(|_| Error::Codec("value offset overflow".into()))?;
                let end = start
                    .checked_add(len)
                    .ok_or_else(|| Error::Codec("value offset overflow".into()))?;
                let slice = map.get(start..end).ok_or_else(|| Error::Corruption {
                    segment: segment_name.to_string(),
                    offset,
                })?;
                buf.copy_from_slice(slice);
                return Ok(buf);
            }
            SegReader::File(file) => {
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
            }
        }
        Ok(buf)
    }

    /// Mapping for a closed segment, cloning the `Arc` out of the
    /// readers lock (creating/upgrading the slot on demand).
    /// `None` for the active segment or when mapping is unavailable
    /// (callers fall back to `pread`).
    pub(crate) fn mapped_arc(
        &self,
        state: &State,
        segment: usize,
        segment_name: &str,
    ) -> Result<Option<std::sync::Arc<memmap2::Mmap>>> {
        let closed = segment + 1 < state.segments.len();
        if !closed {
            return Ok(None);
        }
        let mut readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
        if readers.len() <= segment {
            readers.resize_with(segment + 1, || None);
        }
        let needs = match &readers[segment] {
            None => true,
            Some((name, reader)) => name != segment_name || matches!(reader, SegReader::File(_)),
        };
        if needs
            && let Some(meta) = state.segments.get(segment)
            && let Some(opened) = self.open_seg_reader(state, segment, meta)
        {
            readers[segment] = Some(opened);
        }
        Ok(match &readers[segment] {
            Some((name, SegReader::Mapped { map, .. })) if name == segment_name => {
                Some(map.clone())
            }
            _ => None,
        })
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
        // Cache admission is by size alone (T1I): genuine file
        // refs always exceed `inline_max`, but point-index
        // locators for inline-origin values arrive here as file
        // refs too, and admitting them keeps hot recent keys off
        // a `pread` per get. Invalidation covers both ref kinds
        // (see `apply::invalidate_ref`).
        let cacheable = (*len as usize) <= crate::cache::MAX_CACHED_VALUE_BYTES;
        if cacheable && let Some(cached) = self.cache.get(&cache_key) {
            return Ok(cached);
        }
        let Some(meta) = state.segments.get(*segment) else {
            return Err(Error::Corruption {
                segment: format!("<segment {segment}>"),
                offset: *offset,
            });
        };
        // Lazy value CRC: on first read of a frame, verify its
        // header-inclusive CRC before returning any of its bytes
        // (mismatch is corruption, never silently returned data).
        // Later values in the same frame skip straight to their
        // bytes via the verified-frame set. Closed segments serve
        // both steps from their mapping (no syscall); the active
        // segment uses positioned reads.
        let frame_key = (*segment, *frame_offset, *frame_len);
        let mapped = self.mapped_arc(state, *segment, &meta.name)?;
        let corrupt = || Error::Corruption {
            segment: meta.name.clone(),
            offset: *frame_offset,
        };
        let bytes = if *frame_len > 0 && self.frame_verified(&frame_key) {
            match &mapped {
                Some(map) => copy_mapped(map, &meta.name, *offset, *len)?,
                None => self.read_segment_value(*segment, &meta.name, *offset, *len)?,
            }
        } else if *frame_len > 0 {
            let verified_value = |frame: &[u8]| -> Result<Vec<u8>> {
                verify_frame_bytes(frame, &meta.name, *frame_offset, *frame_len)?;
                let rel = offset.checked_sub(*frame_offset).ok_or_else(corrupt)? as usize;
                let end = rel.checked_add(*len as usize).ok_or_else(corrupt)?;
                Ok(frame.get(rel..end).ok_or_else(corrupt)?.to_vec())
            };
            let value = match &mapped {
                Some(map) => {
                    let start = usize::try_from(*frame_offset).map_err(|_| corrupt())?;
                    let end = start.checked_add(*frame_len as usize).ok_or_else(corrupt)?;
                    let frame = map.get(start..end).ok_or_else(corrupt)?;
                    verified_value(frame)?
                }
                None => {
                    let frame =
                        self.read_segment_value(*segment, &meta.name, *frame_offset, *frame_len)?;
                    verified_value(&frame)?
                }
            };
            self.mark_frame_verified(frame_key);
            value
        } else {
            self.read_segment_value(*segment, &meta.name, *offset, *len)?
        };
        if cacheable {
            self.cache.put(cache_key, bytes.clone());
        }
        Ok(bytes)
    }

    /// Materialize the current value for `(table_id, key)`, if present.
    /// The hash point index answers first (inline entries clone
    /// directly; locators read through the verified-frame path);
    /// the ordered map is the fallback for any key the index does
    /// not hold (T1I).
    pub(crate) fn materialize(
        &self,
        state: &State,
        table_id: u64,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        if let Some(entry) = state.point_entry(table_id, key) {
            return Ok(Some(match entry {
                PointEntry::Inline(bytes) => bytes.clone(),
                PointEntry::Loc(loc) => self.materialize_ref(state, &loc.to_file_ref())?,
            }));
        }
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
        let Some(map) = state.data.get(&table_id) else {
            return Ok(Vec::new());
        };
        self.materialize_scan_rows(state, map.iter())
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
        // Deferred snapshot-load point index (T1I): rebuild once
        // under the write lock on the first read after a snapshot
        // load, instead of charging it to `Db::open`. The atomic
        // check is the fast path for every later read.
        if self
            .shared
            .point_index_pending
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            let mut inner = self.shared.lock_state_write();
            if inner.state.point_index_pending {
                inner.state.rebuild_point_index();
            }
            self.shared
                .point_index_pending
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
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
        // A few stale-generation cycles: under a peer compacting in
        // a tight loop, one force-catch-up can itself land on a
        // just-swapped generation, so retry the pair a bounded
        // number of times before surfacing the error.
        let mut result = self.read(|r| f(r));
        for _ in 0..3 {
            match result {
                Err(e) if crate::db::catch_up::is_stale_generation_error(&e) => {
                    self.shared.force_catch_up()?;
                    result = self.read(|r| f(r));
                }
                other => return other,
            }
        }
        result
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
