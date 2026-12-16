//! Frame-group materialization for `materialize_refs_batch`:
//! one read and CRC verification per distinct frame per batch.

use std::collections::HashSet;
use std::fs::File;
use std::hash::BuildHasherDefault;

use super::super::FastHasher;

use super::super::SegReader;
use super::super::read::verify_frame_bytes;
use super::{CachePuts, DbShared, FrameKey, pread_file};
use crate::cache::MAX_CACHED_VALUE_BYTES;
use crate::error::Error;
use crate::state::{State, ValueRef};

/// Frames at or below this size are read whole (once per batch)
/// even when already CRC-verified: one sequential read plus
/// in-memory copies beats one syscall per value. Larger verified
/// frames take per-value reads, so a scan never re-reads tens of
/// megabytes to extract a few hundred bytes per row.
const FRAME_PREAD_MAX: u64 = 1024 * 1024;

/// Queue a materialized file value for the value cache when it
/// is above the inline threshold (the cache contract of
/// `materialize_ref`).
fn cache_put_for(
    puts: &mut CachePuts,
    inline_max: usize,
    segment: usize,
    offset: u64,
    len: u64,
    value: &[u8],
) {
    if (len as usize) > inline_max && (len as usize) <= MAX_CACHED_VALUE_BYTES {
        puts.push(((segment, offset, len), value.to_vec()));
    }
}

/// Per-batch state shared by the frame-group helpers.
pub(super) struct BatchGroup<'a> {
    pub(super) shared: &'a DbShared,
    pub(super) verified: &'a mut HashSet<FrameKey, BuildHasherDefault<FastHasher>>,
    pub(super) newly_verified: &'a mut Vec<FrameKey>,
    pub(super) cache_puts: &'a mut CachePuts,
}

/// `(offset, len)` of a file ref (inline refs never reach groups).
fn file_loc(value_ref: &ValueRef) -> (u64, u64) {
    match value_ref {
        ValueRef::File { offset, len, .. } => (*offset, *len),
        ValueRef::Inline { .. } => (0, 0),
    }
}

impl BatchGroup<'_> {
    /// Materialize every ref of one frame group; on error the
    /// returned index is the group's earliest failing ref.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn materialize(
        &mut self,
        state: &State,
        readers: &mut Vec<Option<(String, SegReader)>>,
        key: FrameKey,
        idxs: &[usize],
        refs: &[&ValueRef],
        out: &mut [Option<Vec<u8>>],
    ) -> std::result::Result<(), (usize, Error)> {
        let Some(&first) = idxs.first() else {
            return Ok(());
        };
        let (segment, frame_offset, frame_len) = key;
        let Some(meta) = state.segments.get(segment) else {
            return Err((
                first,
                Error::Corruption {
                    segment: format!("<segment {segment}>"),
                    offset: file_loc(refs[first]).0,
                },
            ));
        };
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
        if needs_open && let Some(opened) = self.shared.open_seg_reader(state, segment, meta) {
            readers[segment] = Some(opened);
        }
        let corrupt = |offset: u64| Error::Corruption {
            segment: meta.name.clone(),
            offset,
        };
        match &readers[segment] {
            Some((name, SegReader::Mapped { map, .. })) if name == &meta.name => {
                if frame_len > 0 && !self.verified.contains(&key) {
                    let fstart = usize::try_from(frame_offset)
                        .map_err(|_| (first, corrupt(frame_offset)))?;
                    let flen =
                        usize::try_from(frame_len).map_err(|_| (first, corrupt(frame_offset)))?;
                    let fend = fstart
                        .checked_add(flen)
                        .ok_or((first, corrupt(frame_offset)))?;
                    let frame = map
                        .get(fstart..fend)
                        .ok_or((first, corrupt(frame_offset)))?;
                    verify_frame_bytes(frame, &meta.name, frame_offset, frame_len)
                        .map_err(|e| (first, e))?;
                    self.verified.insert(key);
                    self.newly_verified.push(key);
                }
                for &idx in idxs {
                    let (offset, len) = file_loc(refs[idx]);
                    let start = usize::try_from(offset).map_err(|_| (idx, corrupt(offset)))?;
                    let len_usize = usize::try_from(len).map_err(|_| (idx, corrupt(offset)))?;
                    let end = start.checked_add(len_usize).ok_or((idx, corrupt(offset)))?;
                    let value = map.get(start..end).ok_or((idx, corrupt(offset)))?.to_vec();
                    cache_put_for(
                        self.cache_puts,
                        self.shared.options.inline_max,
                        segment,
                        offset,
                        len,
                        &value,
                    );
                    out[idx] = Some(value);
                }
                Ok(())
            }
            Some((name, SegReader::File(file))) if name == &meta.name => {
                self.serve_file(file, &meta.name, key, idxs, refs, out)
            }
            _ => {
                // Slot could not be opened above (transient race):
                // open a throwaway handle, same CRC contract.
                let file = File::open(self.shared.dir.join(&meta.name))
                    .map_err(|e| (first, Error::from(e)))?;
                self.serve_file(&file, &meta.name, key, idxs, refs, out)
            }
        }
    }

    /// Serve one frame group from an open segment file: whole-frame
    /// read + copy-out, or per-value reads for verified large
    /// frames and frameless refs.
    #[allow(clippy::too_many_arguments)]
    fn serve_file(
        &mut self,
        file: &File,
        meta_name: &str,
        key: FrameKey,
        idxs: &[usize],
        refs: &[&ValueRef],
        out: &mut [Option<Vec<u8>>],
    ) -> std::result::Result<(), (usize, Error)> {
        let (segment, frame_offset, frame_len) = key;
        let first = idxs.first().copied().unwrap_or(0);
        let corrupt = |offset: u64| Error::Corruption {
            segment: meta_name.to_string(),
            offset,
        };
        let value_only =
            frame_len == 0 || (self.verified.contains(&key) && frame_len > FRAME_PREAD_MAX);
        if value_only {
            for &idx in idxs {
                let (offset, len) = file_loc(refs[idx]);
                let mut buf = vec![0u8; usize::try_from(len).map_err(|_| (idx, corrupt(offset)))?];
                pread_file(file, offset, &mut buf).map_err(|e| (idx, e))?;
                cache_put_for(
                    self.cache_puts,
                    self.shared.options.inline_max,
                    segment,
                    offset,
                    len,
                    &buf,
                );
                out[idx] = Some(buf);
            }
            return Ok(());
        }
        let frame_len_usize =
            usize::try_from(frame_len).map_err(|_| (first, corrupt(frame_offset)))?;
        let mut frame = vec![0u8; frame_len_usize];
        pread_file(file, frame_offset, &mut frame).map_err(|e| (first, e))?;
        if !self.verified.contains(&key) {
            verify_frame_bytes(&frame, meta_name, frame_offset, frame_len)
                .map_err(|e| (first, e))?;
            self.verified.insert(key);
            self.newly_verified.push(key);
        }
        for &idx in idxs {
            let (offset, len) = file_loc(refs[idx]);
            let rel = offset
                .checked_sub(frame_offset)
                .ok_or((idx, corrupt(offset)))?;
            let start = usize::try_from(rel).map_err(|_| (idx, corrupt(offset)))?;
            let len_usize = usize::try_from(len).map_err(|_| (idx, corrupt(offset)))?;
            let end = start.checked_add(len_usize).ok_or((idx, corrupt(offset)))?;
            let value = frame
                .get(start..end)
                .ok_or((idx, corrupt(offset)))?
                .to_vec();
            cache_put_for(
                self.cache_puts,
                self.shared.options.inline_max,
                segment,
                offset,
                len,
                &value,
            );
            out[idx] = Some(value);
        }
        Ok(())
    }
}
