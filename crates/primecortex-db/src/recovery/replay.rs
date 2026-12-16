//! Segment replay helpers for recovery (see the parent module).

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::Path;

use crate::error::{Error, Result};
use crate::hint::remove_hint;
use crate::manifest::Manifest;
use crate::options::Options;
use crate::segment::ScanEnd;
use crate::state::State;

pub(super) fn truncate_segment(dir: &Path, name: &str, at: u64) -> Result<()> {
    let file = OpenOptions::new().write(true).open(dir.join(name))?;
    file.set_len(at)?;
    file.sync_all()?;
    // A hint built for the pre-truncation length must not resurrect
    // the dropped frames on a later open.
    remove_hint(dir, name);
    Ok(())
}

/// Delete files belonging to no listed segment (crashed compaction
/// leftovers, stale hints/snapshots, atomic-write temp files).
/// Best effort per file. Caller holds the exclusive lock.
pub(super) fn cleanup_orphan_files(dir: &Path, manifest: &Manifest) {
    let listed: HashSet<&str> = manifest.segments.iter().map(String::as_str).collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if name.contains(".tmp-") {
            let _ = std::fs::remove_file(&path);
        } else if crate::segment::parse_segment_name(&name).is_some()
            && !listed.contains(name.as_str())
        {
            let _ = std::fs::remove_file(&path);
            remove_hint(dir, &name);
        } else if let Some(stem) = name.strip_suffix(".hint") {
            if !listed.contains(format!("{stem}.log").as_str()) {
                let _ = std::fs::remove_file(&path);
            }
        } else if name.starts_with("snap-")
            && name.ends_with(".idx")
            && manifest.snapshot.as_deref() != Some(name.as_str())
        {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// Scan-apply one segment from `from`. Returns `Some(drop_from)` when
/// repair truncated the log at this segment. `upto` bounds the scan
/// at a published logical end (see `load_bounded`). `read_only`
/// (catch-up reloads, DB-6) never truncates or drops segments:
/// damage in a closed segment is corruption for the caller's
/// stale-generation retry, and a torn tail of the last segment
/// simply stops the scan at the torn offset.
#[allow(clippy::too_many_arguments)]
pub(super) fn replay_scanned(
    state: &mut State,
    repaired: &mut u64,
    dir: &Path,
    name: &str,
    idx: usize,
    is_last: bool,
    from: u64,
    upto: Option<u64>,
    options: &Options,
    read_only: bool,
    tail: Option<&mut Vec<crate::state::AppliedOp>>,
) -> Result<Option<usize>> {
    let outcome = match upto {
        Some(upto) => crate::segment::scan_frames_upto(&dir.join(name), from, upto)?,
        // Fast zero-tail check: strict scans stay with verify and
        // repair-mode validation (see `scan_frames_fast`).
        None => crate::segment::scan_frames_fast(&dir.join(name), from)?,
    };
    let mut drop_from: Option<usize> = None;
    let bad_at = match outcome.end {
        ScanEnd::Eof => None,
        ScanEnd::TornTail { at } => {
            if read_only {
                if is_last {
                    state.segments[idx].len = at;
                    Some(at)
                } else {
                    return Err(Error::Corruption {
                        segment: name.into(),
                        offset: at,
                    });
                }
            } else if is_last {
                *repaired += outcome.file_len.saturating_sub(at);
                truncate_segment(dir, name, at)?;
                state.segments[idx].len = at;
                Some(at)
            } else if options.repair {
                *repaired += outcome.file_len.saturating_sub(at);
                truncate_segment(dir, name, at)?;
                state.segments[idx].len = at;
                drop_from = Some(idx + 1);
                Some(at)
            } else {
                return Err(Error::Corruption {
                    segment: name.into(),
                    offset: at,
                });
            }
        }
        ScanEnd::Corrupt { at } => {
            if read_only {
                return Err(Error::Corruption {
                    segment: name.into(),
                    offset: at,
                });
            }
            if options.repair {
                *repaired += outcome.file_len.saturating_sub(at);
                truncate_segment(dir, name, at)?;
                state.segments[idx].len = at;
                drop_from = Some(idx + 1);
                Some(at)
            } else {
                return Err(Error::Corruption {
                    segment: name.into(),
                    offset: at,
                });
            }
        }
    };
    // txid order is required only WITHIN one segment scan (DB-2):
    // selective compaction rewrites a block at the first selected
    // position with fresh txids, ahead of unselected segments whose
    // frames carry older txids. Position is identity, so a decrease
    // across a segment boundary is legitimate layout, not damage.
    // `last_txid` tracks the maximum seen so later commits never
    // reuse a txid the rewritten block already carries.
    let mut prev_txid = 0u64;
    let mut apply_count = outcome.frames.len();
    let mut violation_at: Option<u64> = None;
    for (fi, frame) in outcome.frames.iter().enumerate() {
        if frame.txid <= prev_txid {
            violation_at = Some(frame.offset);
            apply_count = fi;
            break;
        }
        prev_txid = frame.txid;
    }
    if let Some(at) = violation_at {
        if bad_at.is_some() {
            apply_count = outcome.frames.len();
        } else if read_only {
            return Err(Error::Corruption {
                segment: name.into(),
                offset: at,
            });
        } else if options.repair {
            *repaired += outcome.file_len.saturating_sub(at);
            truncate_segment(dir, name, at)?;
            state.segments[idx].len = at;
            drop_from = Some(idx + 1);
        } else {
            return Err(Error::Corruption {
                segment: name.into(),
                offset: at,
            });
        }
    }
    let valid_len = bad_at.or(violation_at).unwrap_or(outcome.valid_len);
    let mut tail = tail;
    // Consume the scanned ops: apply moves keys/values into the
    // index instead of cloning them out of the frame buffers.
    for frame in outcome.frames.into_iter().take(apply_count) {
        let crate::segment::ScannedFrame {
            offset: frame_offset,
            frame_len,
            txid,
            ops,
            locs,
        } = frame;
        let plan = crate::state::State::build_index_plan(
            ops.iter(),
            &locs,
            idx,
            frame_offset,
            frame_len,
            options.inline_max,
        );
        for (op, loc) in ops.into_iter().zip(locs) {
            if let Some(tail) = tail.as_deref_mut() {
                let new_value = op.value.clone();
                tail.push(state.capture_op(dir, op.table_id, op.kind, &op.key, new_value)?);
            }
            state.apply_op_owned_deferred(
                op,
                &loc,
                idx,
                frame_offset,
                frame_len,
                options.inline_max,
            );
        }
        state.apply_index_plan(plan);
        state.last_txid = state.last_txid.max(txid);
    }
    if bad_at.is_none() && violation_at.is_none() {
        state.segments[idx].len = valid_len;
    }
    Ok(drop_from)
}
