//! Batch value materialization for scans (see `read`): one
//! segment-readers lock and one pread per distinct frame for a
//! whole scan, instead of per-row locks and frame reads.

use std::fs::File;

use super::DbShared;
use super::SegReader;
use super::read::verify_frame_bytes;
use crate::error::{Error, Result};
use crate::state::{State, ValueRef};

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
    /// Batch materialization for scans: same values (and lazy-CRC
    /// corruption behavior) as calling [`Self::materialize_ref`] per
    /// ref, but the segment-readers lock is taken once for the
    /// whole batch, closed segments are served from their mappings,
    /// and file-backed frames are `pread` once per distinct frame
    /// (their bytes are reused for every value in the frame).
    /// Inline refs and cache hits resolve lock-free first; the
    /// verified-frame set is consulted and updated once per batch.
    /// Per-row key/value allocation remains — the returned pairs
    /// own their bytes, so the residual scan cost is allocation
    /// plus copying, bounded below by the count-only iteration.
    pub(crate) fn materialize_refs_batch(
        &self,
        state: &State,
        refs: &[&ValueRef],
    ) -> Result<Vec<Vec<u8>>> {
        use std::collections::{HashMap, HashSet};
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
            // materialize_ref), so skip the cache probe for them.
            if (*len as usize) > self.options.inline_max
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
        // Verified-frame membership for the pending frames, one lock.
        let needed: HashSet<(usize, u64, u64)> = pending
            .iter()
            .filter_map(|&idx| match refs[idx] {
                ValueRef::File {
                    segment,
                    frame_offset,
                    frame_len,
                    ..
                } if *frame_len > 0 => Some((*segment, *frame_offset, *frame_len)),
                _ => None,
            })
            .collect();
        let mut verified: HashSet<(usize, u64, u64)> = {
            let set = self
                .verified_frames
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            needed.intersection(&set).copied().collect()
        };
        let mut newly_verified: Vec<(usize, u64, u64)> = Vec::new();
        let mut cache_puts: Vec<((usize, u64, u64), Vec<u8>)> = Vec::new();
        let mut frame_cache: HashMap<(usize, u64, u64), Vec<u8>> = HashMap::new();
        let mut frame_cache_bytes: u64 = 0;
        {
            let mut readers = self.seg_readers.lock().unwrap_or_else(|e| e.into_inner());
            if readers.len() < state.segments.len() {
                readers.resize_with(state.segments.len(), || None);
            }
            for &idx in &pending {
                let ValueRef::File {
                    segment,
                    offset,
                    len,
                    frame_offset,
                    frame_len,
                    ..
                } = refs[idx]
                else {
                    continue;
                };
                let segment = *segment;
                let meta = state
                    .segments
                    .get(segment)
                    .ok_or_else(|| Error::Corruption {
                        segment: format!("<segment {segment}>"),
                        offset: *offset,
                    })?;
                // Ensure this segment's slot under the one lock.
                if readers.len() <= segment {
                    readers.resize_with(segment + 1, || None);
                }
                let closed = segment + 1 < state.segments.len();
                let needs_open = match &readers[segment] {
                    None => true,
                    Some((name, reader)) => {
                        name != &meta.name || (closed && matches!(reader, SegReader::File(_)))
                    }
                };
                if needs_open && let Some(opened) = self.open_seg_reader(state, segment, meta) {
                    readers[segment] = Some(opened);
                }
                let corrupt = || Error::Corruption {
                    segment: meta.name.clone(),
                    offset: *frame_offset,
                };
                let frame_key = (segment, *frame_offset, *frame_len);
                let value = match &readers[segment] {
                    Some((name, SegReader::Mapped { map, .. })) if name == &meta.name => {
                        let start = usize::try_from(*offset).map_err(|_| corrupt())?;
                        let end = start.checked_add(*len as usize).ok_or_else(corrupt)?;
                        if *frame_len > 0 && !verified.contains(&frame_key) {
                            let fstart = usize::try_from(*frame_offset).map_err(|_| corrupt())?;
                            let fend = fstart
                                .checked_add(*frame_len as usize)
                                .ok_or_else(corrupt)?;
                            let frame = map.get(fstart..fend).ok_or_else(corrupt)?;
                            verify_frame_bytes(frame, &meta.name, *frame_offset, *frame_len)?;
                            verified.insert(frame_key);
                            newly_verified.push(frame_key);
                        }
                        map.get(start..end)
                            .ok_or_else(|| Error::Corruption {
                                segment: meta.name.clone(),
                                offset: *offset,
                            })?
                            .to_vec()
                    }
                    Some((name, SegReader::File(file))) if name == &meta.name => {
                        if *frame_len > 0 {
                            let copy_from = |frame: &[u8]| -> Result<Vec<u8>> {
                                let rel =
                                    offset.checked_sub(*frame_offset).ok_or_else(corrupt)? as usize;
                                let end = rel.checked_add(*len as usize).ok_or_else(corrupt)?;
                                Ok(frame.get(rel..end).ok_or_else(corrupt)?.to_vec())
                            };
                            if let Some(cached) = frame_cache.get(&frame_key) {
                                copy_from(cached)?
                            } else {
                                let mut buf = vec![0u8; *frame_len as usize];
                                pread_file(file, *frame_offset, &mut buf)?;
                                if !verified.contains(&frame_key) {
                                    verify_frame_bytes(
                                        &buf,
                                        &meta.name,
                                        *frame_offset,
                                        *frame_len,
                                    )?;
                                    verified.insert(frame_key);
                                    newly_verified.push(frame_key);
                                }
                                if frame_cache_bytes + *frame_len <= 32 * 1024 * 1024 {
                                    frame_cache_bytes += *frame_len;
                                    frame_cache.insert(frame_key, buf);
                                    let cached = frame_cache.get(&frame_key).ok_or_else(corrupt)?;
                                    copy_from(cached)?
                                } else {
                                    // Oversized for the batch cache: copy
                                    // out of this one-off buffer.
                                    copy_from(&buf)?
                                }
                            }
                        } else {
                            let mut buf = vec![0u8; *len as usize];
                            pread_file(file, *offset, &mut buf)?;
                            buf
                        }
                    }
                    _ => {
                        // Slot could not be opened above (transient
                        // race): open a throwaway handle and keep
                        // the CRC contract of materialize_ref.
                        let file = File::open(self.dir.join(&meta.name))?;
                        if *frame_len > 0 {
                            let mut frame = vec![0u8; *frame_len as usize];
                            pread_file(&file, *frame_offset, &mut frame)?;
                            if !verified.contains(&frame_key) {
                                verify_frame_bytes(&frame, &meta.name, *frame_offset, *frame_len)?;
                                verified.insert(frame_key);
                                newly_verified.push(frame_key);
                            }
                            let rel =
                                offset.checked_sub(*frame_offset).ok_or_else(corrupt)? as usize;
                            let end = rel.checked_add(*len as usize).ok_or_else(corrupt)?;
                            frame.get(rel..end).ok_or_else(corrupt)?.to_vec()
                        } else {
                            let mut buf = vec![0u8; *len as usize];
                            pread_file(&file, *offset, &mut buf)?;
                            buf
                        }
                    }
                };
                if (*len as usize) > self.options.inline_max {
                    cache_puts.push(((segment, *offset, *len), value.clone()));
                }
                out[idx] = Some(value);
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
        Ok(out.into_iter().map(|v| v.unwrap_or_default()).collect())
    }
}
