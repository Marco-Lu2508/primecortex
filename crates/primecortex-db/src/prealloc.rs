//! Adaptive zero-ahead allocation windows for preallocated
//! segments (T1I mechanism, T1J sizing): segment creation
//! zero-writes a small first window and the commit writer
//! extends it ahead of the logical end by geometric steps —
//! doubling the step each time until it reaches the cap — so
//! frame writes land in already-allocated blocks (see the
//! `segment` module doc for the measured `fdatasync` cost)
//! without every fresh store paying for a full-size window.
//! Marks from creation: `initial, 2*initial, 4*initial, ...`
//! while the step is below the cap, then cap-sized steps. The
//! 256 KiB default initial window covers a small store
//! (config/session-scale rows) in one window — a fresh store
//! then costs ~256 KiB of real disk instead of ~8 MiB — while
//! staying 64 filesystem blocks, large enough that the first
//! extension steps are already amortised. Extension cost is
//! bounded: one step per crossing check, at most `cap` bytes
//! per step, and total zero-write over a segment is at most
//! the final mark (< logical bytes + cap), i.e. at most one
//! extra byte per log byte amortised plus one cap overshoot.

use std::fs::File;
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};

use crate::db::DbShared;
use crate::error::Result;

/// Default initial zero-written window at segment creation:
/// 256 KiB (see the module doc for the rationale).
pub(crate) const PREALLOC_INITIAL_WINDOW_BYTES: u64 = 256 * 1024;

/// Maximum zero-ahead window step (the T1I window, now a cap
/// on the geometric steps rather than the creation size).
pub(crate) const PREALLOC_WINDOW_BYTES: u64 = 8 * 1024 * 1024;

/// Normalise `(initial, maximum)` against `segment_bytes`
/// (`0` = append-grown): `0` selects the defaults above.
fn window_params(segment_bytes: u64, initial: u64, maximum: u64) -> (u64, u64) {
    if segment_bytes == 0 {
        return (0, 0);
    }
    let cap = if maximum == 0 {
        PREALLOC_WINDOW_BYTES
    } else {
        maximum
    };
    let init = if initial == 0 {
        PREALLOC_INITIAL_WINDOW_BYTES
    } else {
        initial
    };
    (init.min(cap).min(segment_bytes), cap)
}

/// Initial zero-written window for a segment of
/// `segment_bytes` (`0` = append-grown, no window). Blocks must
/// be *written*, not just reserved via `set_len`: unwritten
/// extents convert at frame-write time and charge allocation
/// metadata to that commit's `fdatasync`.
#[must_use]
pub(crate) fn initial_window(segment_bytes: u64, initial: u64, maximum: u64) -> u64 {
    window_params(segment_bytes, initial, maximum).0
}

/// One geometric step from `allocated`: the mark clamped to
/// `[initial, cap]` (steps double from initial to the cap).
fn window_step(allocated: u64, initial: u64, cap: u64) -> u64 {
    if allocated < initial {
        initial
    } else {
        allocated.min(cap)
    }
}

/// The mark after one extension step from `allocated`
/// (uncapped; callers cap at the segment size / need end).
#[must_use]
pub(crate) fn next_allocated(
    allocated: u64,
    segment_bytes: u64,
    initial: u64,
    maximum: u64,
) -> u64 {
    let (init, cap) = window_params(segment_bytes, initial, maximum);
    if init == 0 {
        return allocated;
    }
    allocated.saturating_add(window_step(allocated, init, cap))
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

/// Reconcile a handle's zero-written mark with the logical
/// end after catching up peer appends (T1I review): peer
/// leaders zero steps ahead as they cross them, but this
/// handle's mark does not move, so without alignment the next
/// local commit re-zeroes a peer-zeroed step. Raise the mark
/// by geometric steps to the first mark at/past `logical_end`;
/// behind the logical end zeroes read either way, so a peer
/// that did not zero (older binary) only forfeits the
/// optimisation. No-op for append-grown segments.
#[must_use]
pub(crate) fn align_allocated(
    allocated: u64,
    logical_end: u64,
    segment_bytes: u64,
    initial: u64,
    maximum: u64,
) -> u64 {
    let (init, _) = window_params(segment_bytes, initial, maximum);
    if init == 0 || logical_end <= allocated {
        return allocated;
    }
    let mut mark = allocated;
    while mark < logical_end {
        let next = next_allocated(mark, segment_bytes, initial, maximum);
        if next <= mark {
            break;
        }
        mark = next;
    }
    mark
}

/// Seed mark for a fresh append handle: the initial window
/// raised by geometric steps to at/past `logical_end` (bytes
/// on disk are allocated by definition; creation/peer writers
/// zeroed along the same sequence, so a legacy sparse tail
/// only forfeits the optimisation).
#[must_use]
pub(crate) fn seed_allocated(
    logical_end: u64,
    segment_bytes: u64,
    initial: u64,
    maximum: u64,
) -> u64 {
    align_allocated(
        initial_window(segment_bytes, initial, maximum),
        logical_end,
        segment_bytes,
        initial,
        maximum,
    )
}

/// Zero-write segment blocks ahead of the logical end so frame
/// writes land in already-allocated blocks (see the `segment`
/// module doc). `*allocated` is the zero-written high-water
/// mark; when `need_end` passes it, one geometric step past
/// the mark is zero-written (capped at the segment size, or at
/// `need_end` past it), paid by the crossing commit. Ordering
/// is unchanged from T1I: the zero-write precedes the frame
/// writes it covers, under the same lock and generation sync —
/// a crash before that sync loses the unacknowledged frame and
/// possibly the allocation, harmless since both read as
/// zeroes. Pure allocation state: bytes past the logical end
/// are indistinguishable from the sparse tail at recovery, and
/// a part-way failure leaves `*allocated` unchanged (the caller
/// rolls the generation back). No-op for append-grown segments
/// and under an `IoHook` (fault injection must observe exactly
/// the pre-T1I frame writes; zero-ahead has no logical content).
pub(crate) fn ensure_zero_ahead(
    shared: &DbShared,
    file: &mut File,
    allocated: &mut u64,
    need_end: u64,
) -> Result<()> {
    if shared.options.segment_bytes == 0 || shared.hook().is_some() {
        return Ok(());
    }
    let init = initial_window(
        shared.options.segment_bytes,
        shared.options.prealloc_initial_bytes,
        shared.options.prealloc_max_bytes,
    );
    if init == 0 || need_end <= *allocated {
        return Ok(());
    }
    let cap_end = shared.options.segment_bytes.max(need_end);
    let target = next_allocated(
        *allocated,
        shared.options.segment_bytes,
        shared.options.prealloc_initial_bytes,
        shared.options.prealloc_max_bytes,
    )
    .min(cap_end);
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
    use super::{align_allocated, initial_window, next_allocated};

    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;

    #[test]
    fn align_raises_mark_past_peer_appended_logical_end() {
        assert_eq!(align_allocated(8 * MIB, 9 * MIB, 64 * MIB, 0, 0), 16 * MIB);
        assert_eq!(align_allocated(8 * MIB, 8 * MIB, 64 * MIB, 0, 0), 8 * MIB);
        assert_eq!(align_allocated(8 * MIB, 3 * MIB, 64 * MIB, 0, 0), 8 * MIB);
        assert_eq!(align_allocated(5, 9, 0, 0, 0), 5);
        assert_eq!(align_allocated(0, 1500, 1024, 0, 0), 2048);
    }

    #[test]
    fn mark_sequence_doubles_from_initial_to_the_cap() {
        let seg = 64 * MIB;
        let mut mark = initial_window(seg, 0, 0);
        assert_eq!(mark, 256 * KIB);
        for expect in [
            512 * KIB,
            MIB,
            2 * MIB,
            4 * MIB,
            8 * MIB,
            16 * MIB,
            24 * MIB,
            32 * MIB,
        ] {
            mark = next_allocated(mark, seg, 0, 0);
            assert_eq!(mark, expect);
        }
        assert_eq!(align_allocated(256 * KIB, 600 * KIB, seg, 0, 0), MIB);
        assert_eq!(align_allocated(0, 300 * KIB, seg, 0, 0), 512 * KIB);
    }

    #[test]
    fn step_never_exceeds_cap_and_marks_increase() {
        let seg = 64 * MIB;
        let cap = 8 * MIB;
        let mut mark = initial_window(seg, 0, 0);
        let mut prev_step = 0u64;
        for _ in 0..24 {
            let next = next_allocated(mark, seg, 0, 0);
            let step = next - mark;
            assert!(step > 0 && step <= cap, "step {step} past cap {cap}");
            assert!(step >= prev_step, "steps shrink: {prev_step} -> {step}");
            prev_step = step;
            mark = next;
        }
        assert_eq!(prev_step, cap);
        assert_eq!(initial_window(seg, 64 * KIB, 512 * KIB), 64 * KIB);
        assert_eq!(initial_window(1024, 0, 0), 1024);
        assert_eq!(initial_window(seg, 16 * MIB, 4 * MIB), 4 * MIB);
        assert_eq!(next_allocated(4 * MIB, seg, 0, 4 * MIB), 8 * MIB);
        assert_eq!(next_allocated(8 * MIB, seg, 0, 4 * MIB), 12 * MIB);
    }
}
