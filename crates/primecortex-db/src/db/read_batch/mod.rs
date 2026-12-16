//! Batch value materialization for scans (see `read`): file refs
//! are grouped by frame so each frame is read and CRC-verified
//! once per batch, instead of once per row. Inline refs never
//! reach this path from scans: `materialize_scan_rows` clones
//! them during the BTree iteration while their node is still
//! cache-hot (the T1F batch path re-touched every node three
//! times and measurably regressed inline scans).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::BuildHasherDefault;

mod group;
use group::BatchGroup;

use super::DbShared;
use super::FastHasher;
use crate::error::{Error, Result};
use crate::state::{State, ValueRef};

/// Identity of one frame in a segment: `(segment, frame_offset,
/// frame_len)` — the verified-frame set key shape.
type FrameKey = (usize, u64, u64);

/// Pending value-cache insertions collected during a batch
/// (applied once the segment-readers lock drops).
type CachePuts = Vec<(FrameKey, Vec<u8>)>;

/// Positioned read of `buf.len()` bytes at `offset` from an open
/// segment file (short read is an I/O error).
fn pread_file(file: &File, offset: u64, buf: &mut [u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let mut done = 0usize;
        while done < buf.len() {
            let n = file.read_at(&mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(Error::Codec("short read in segment".into()));
            }
            done += n;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = file;
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)?;
        Ok(())
    }
}

impl DbShared {
    /// Assemble scan rows in one BTree pass: inline values clone
    /// immediately (node still cache-hot); file refs defer to one
    /// [`Self::materialize_refs_batch`] call and fill their slots.
    /// Error semantics match per-row materialization: the first
    /// failing ref in iteration order is the returned error.
    pub(crate) fn materialize_scan_rows<'s>(
        &self,
        state: &'s State,
        rows: impl Iterator<Item = (&'s Vec<u8>, &'s ValueRef)>,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut pending: Vec<(usize, &ValueRef)> = Vec::new();
        for (key, value_ref) in rows {
            if let Some(bytes) = value_ref.inline_bytes() {
                out.push((key.clone(), bytes.to_vec()));
            } else {
                pending.push((out.len(), value_ref));
                out.push((key.clone(), Vec::new()));
            }
        }
        if !pending.is_empty() {
            let refs: Vec<&ValueRef> = pending.iter().map(|&(_, r)| r).collect();
            let values = self.materialize_refs_batch(state, &refs)?;
            for ((pos, _), value) in pending.into_iter().zip(values) {
                out[pos].1 = value;
            }
        }
        Ok(out)
    }

    /// Batch materialization for file refs: same values (and the
    /// same first-error-in-order behavior) as calling
    /// `materialize_ref` per ref, but pending refs are grouped by
    /// frame: each distinct frame is read and CRC-verified once,
    /// closed segments slice from their mappings, and verified
    /// large frames serve per-value reads (never a whole-frame
    /// re-read per row, and never a whole-frame re-read at all
    /// once verified when the frame is large).
    pub(crate) fn materialize_refs_batch(
        &self,
        state: &State,
        refs: &[&ValueRef],
    ) -> Result<Vec<Vec<u8>>> {
        let mut out: Vec<Option<Vec<u8>>> = vec![None; refs.len()];
        let mut pending: Vec<usize> = Vec::new();
        for (idx, value_ref) in refs.iter().enumerate() {
            if let Some(bytes) = value_ref.inline_bytes() {
                out[idx] = Some(bytes.to_vec());
                continue;
            }
            let ValueRef::File {
                segment,
                offset,
                len,
                ..
            } = value_ref
            else {
                out[idx] = Some(Vec::new());
                continue;
            };
            // Values at or below inline_max are never cached (see
            // materialize_ref), and values above the admission cap
            // are never admitted, so skip the cache probe for both.
            if (*len as usize) > self.options.inline_max
                && (*len as usize) <= crate::cache::MAX_CACHED_VALUE_BYTES
                && let Some(cached) = self.cache.get(&(*segment, *offset, *len))
            {
                out[idx] = Some(cached);
                continue;
            }
            pending.push(idx);
        }
        if pending.is_empty() {
            return Ok(out.into_iter().map(|v| v.unwrap_or_default()).collect());
        }
        // Group pending refs by frame: frame order is first
        // appearance, indices ascending inside each group.
        let mut groups: Vec<(FrameKey, Vec<usize>)> = Vec::new();
        let mut group_at: HashMap<FrameKey, usize> = HashMap::new();
        for &idx in &pending {
            let ValueRef::File {
                segment,
                frame_offset,
                frame_len,
                ..
            } = refs[idx]
            else {
                continue;
            };
            let key = (*segment, *frame_offset, *frame_len);
            match group_at.get(&key) {
                Some(&g) => groups[g].1.push(idx),
                None => {
                    group_at.insert(key, groups.len());
                    groups.push((key, vec![idx]));
                }
            }
        }
        // Verified-frame membership for the pending frames, one lock.
        let needed: HashSet<FrameKey, BuildHasherDefault<FastHasher>> =
            groups.iter().map(|(k, _)| *k).filter(|k| k.2 > 0).collect();
        let mut verified: HashSet<FrameKey, BuildHasherDefault<FastHasher>> = {
            let set = self
                .verified_frames
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            needed.intersection(&set).copied().collect()
        };
        let mut newly_verified: Vec<FrameKey> = Vec::new();
        let mut cache_puts: CachePuts = Vec::new();
        let mut first_error: Option<(usize, Error)> = None;
        {
            let mut readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
            if readers.len() < state.segments.len() {
                readers.resize_with(state.segments.len(), || None);
            }
            let mut ctx = BatchGroup {
                shared: self,
                verified: &mut verified,
                newly_verified: &mut newly_verified,
                cache_puts: &mut cache_puts,
            };
            for (key, idxs) in &groups {
                let result = ctx.materialize(state, &mut readers, *key, idxs, refs, &mut out);
                if let Err((idx, e)) = result
                    && first_error.as_ref().is_none_or(|(i, _)| idx < *i)
                {
                    first_error = Some((idx, e));
                }
            }
        }
        for (cache_key, value) in cache_puts {
            self.cache.put(cache_key, value);
        }
        if !newly_verified.is_empty() {
            let mut set = self
                .verified_frames
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if set.len() + newly_verified.len() >= 16_384 {
                set.clear();
            }
            set.extend(newly_verified);
        }
        if let Some((_, e)) = first_error {
            return Err(e);
        }
        Ok(out.into_iter().map(|v| v.unwrap_or_default()).collect())
    }
}
