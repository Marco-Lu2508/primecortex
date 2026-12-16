//! Zero-ahead allocation windows for preallocated segments
//! (T1I): segment creation zero-writes the first window and
//! the commit writer extends it ahead of the logical end, so
//! frame writes land in already-allocated blocks (see the
//! `segment` module doc for the measured `fdatasync` cost).

use std::fs::File;
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};

use crate::db::DbShared;
use crate::error::Result;

/// Maximum zero-written allocation window at the head of a newly
/// created segment (and per ahead-step the writer maintains). The
/// window caps the zero-write + sync cost paid at segment creation
/// (open/rotation/compaction) regardless of `segment_bytes`; the
/// writer extends it in steps as the logical end approaches.
pub(crate) const PREALLOC_WINDOW_BYTES: u64 = 8 * 1024 * 1024;

/// Zero-written allocation window for a segment of
/// `segment_bytes` preallocated length (0 = append-grown, no
/// window). See the module doc for why the blocks must be
/// *written* (not just reserved via `set_len`/`fallocate`):
/// unwritten extents convert at frame-write time and charge the
/// same allocation metadata to that commit's `fdatasync`.
#[must_use]
pub(crate) fn prealloc_window(segment_bytes: u64) -> u64 {
    if segment_bytes == 0 {
        0
    } else {
        segment_bytes.min(PREALLOC_WINDOW_BYTES)
    }
}

/// Positioned write at logical `offset` (preallocated segments
/// must never be written through `O_APPEND` positioning). On Unix
/// this is one `pwrite64` per call instead of seek+write.
pub(crate) fn write_at(file: &mut File, offset: u64, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let mut done = 0usize;
        while done < bytes.len() {
            let n = file.write_at(&bytes[done..], offset + done as u64)?;
            if n == 0 {
                return Err(crate::error::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "short positioned write in segment commit",
                )));
            }
            done += n;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(bytes)?;
        Ok(())
    }
}

/// Zero-write `len` zero bytes at `offset` in 1 MiB chunks
/// (positioned; never moves the logical end).
pub(crate) fn zero_write(file: &mut File, offset: u64, len: u64) -> Result<()> {
    let zeros = vec![0u8; 1024 * 1024];
    let mut at = offset;
    let end = offset + len;
    while at < end {
        let take = ((end - at) as usize).min(zeros.len());
        write_at(file, at, &zeros[..take])?;
        at += take as u64;
    }
    Ok(())
}

/// Reconcile a handle's zero-written high-water mark with the
/// logical end after catching up peer appends (T1I review):
/// peer leaders zero windows ahead as they cross them, but
/// this handle's in-memory mark does not move, so without
/// alignment the next local commit re-zeroes a peer-zeroed
/// window (up to 8 MiB of writes under the file lock). Raise
/// the mark to the window boundary at or past `logical_end`;
/// zero-writing behind the logical end is never needed for
/// correctness (the bytes read as zeroes either way), so a
/// peer that did not zero (older binary) only forfeits the
/// optimisation. No-op for append-grown segments.
#[must_use]
pub(crate) fn align_allocated(allocated: u64, logical_end: u64, segment_bytes: u64) -> u64 {
    let window = prealloc_window(segment_bytes);
    if window == 0 || logical_end <= allocated {
        return allocated;
    }
    logical_end.div_ceil(window) * window
}

/// Zero-write segment blocks ahead of the logical end so frame
/// writes land in already-allocated blocks (see the `segment`
/// module doc for the measured `fdatasync` cost this avoids).
/// `*allocated` is the in-memory high-water mark of the
/// zero-written prefix of this segment. When `need_end` passes
/// it, one full window past the previous mark is zero-written
/// (capped at the preallocated segment size, or at `need_end`
/// for a segment that already grew past it), so the allocation
/// is paid by the crossing commit and subsequent frames inside
/// the window write into already-allocated blocks. Pure
/// allocation state: the bytes written are zeroes beyond the
/// logical end, indistinguishable from the sparse preallocated
/// tail at recovery, so a failure part-way (leaving
/// `*allocated` unchanged; the caller rolls the whole generation
/// back) or a crash discarding the allocation changes no
/// logical content. No-op for append-grown segments
/// (`segment_bytes == 0`) and under an `IoHook` (fault injection
/// must observe exactly the frame writes the pre-T1I writer made;
/// zero-ahead carries no logical content to inject faults into).
pub(crate) fn ensure_zero_ahead(
    shared: &DbShared,
    file: &mut File,
    allocated: &mut u64,
    need_end: u64,
) -> Result<()> {
    if shared.options.segment_bytes == 0 || shared.hook().is_some() {
        return Ok(());
    }
    let window = prealloc_window(shared.options.segment_bytes);
    if window == 0 || need_end <= *allocated {
        return Ok(());
    }
    let cap = shared.options.segment_bytes.max(need_end);
    let target = allocated.saturating_add(window).min(cap);
    if target <= *allocated {
        return Ok(());
    }
    let zeros = vec![0u8; 1024 * 1024];
    let mut at = *allocated;
    while at < target {
        let take = ((target - at) as usize).min(zeros.len());
        write_at(file, at, &zeros[..take])?;
        at += take as u64;
    }
    *allocated = target;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::align_allocated;

    #[test]
    fn align_raises_mark_past_peer_appended_logical_end() {
        let mib = 1024 * 1024;
        // Peer appended into the second window: mark jumps to its end.
        assert_eq!(align_allocated(8 * mib, 9 * mib, 64 * mib), 16 * mib);
        // Exact boundary: mark stays (next crossing zeroes ahead).
        assert_eq!(align_allocated(8 * mib, 8 * mib, 64 * mib), 8 * mib);
        // Logical end behind the mark (own writes): unchanged.
        assert_eq!(align_allocated(8 * mib, 3 * mib, 64 * mib), 8 * mib);
        // Append-grown: no windows, unchanged.
        assert_eq!(align_allocated(5, 9, 0), 5);
        // Small segments: window = segment size.
        assert_eq!(align_allocated(0, 1500, 1024), 2048);
    }
}
