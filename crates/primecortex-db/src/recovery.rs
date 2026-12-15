//! Open-time recovery: read the manifest, load the snapshot when it
//! is usable, then replay only frames after its `applied_upto`
//! (closed segments in the replay range may come from hint files).
//! Without a usable snapshot the full log replays, using hints for
//! closed segments and frame scans otherwise.
//!
//! A torn tail (bad/incomplete final frame of the last segment,
//! nothing valid after it) is truncated and opening continues — that
//! is a crashed append. Damage anywhere else is
//! [`Error::Corruption`]; with `Options::repair` the log is instead
//! truncated at the first bad frame (later segments dropped) and the
//! dropped byte count is reported. A corrupt or unknown-version
//! snapshot is ignored (flagged in the outcome) and never fails the
//! open: the full log replays instead.
//!
//! `cleanup_orphans` is true only for the initial `Db::open`, which
//! holds the exclusive file lock while loading; catch-up reloads
//! pass false so a peer mid-rotation is never disturbed.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::path::Path;

use crate::error::{Error, Result};
use crate::hint::{apply_hint, load_hint, remove_hint};
use crate::manifest::{Manifest, retry_trash, sync_dir};
use crate::options::Options;
use crate::segment::{ScanEnd, list_segment_files, scan_frames, segment_name};
use crate::state::State;

/// Outcome of [`load`].
pub struct LoadOutcome {
    /// Replayed in-memory state.
    pub state: State,
    /// Manifest as loaded (possibly rewritten after repair).
    pub manifest: Manifest,
    /// Bytes dropped by torn-tail truncation or repair during this load.
    pub repaired_bytes: u64,
    /// True when a snapshot was recorded but ignored (corrupt,
    /// unknown version, missing, or generation/segment mismatch).
    pub snapshot_ignored: bool,
    /// Size in bytes of the snapshot that was loaded, 0 when none.
    pub snapshot_size: u64,
    /// Log bytes appended after the loaded snapshot (all valid log
    /// bytes when no snapshot was used).
    pub bytes_since_snapshot: u64,
    /// `(table, ordinal, blob)` maintainer snapshots from the loaded
    /// snapshot, pending delivery to maintainers at registration.
    pub maintainer_snapshots: Vec<(String, u64, Vec<u8>)>,
    /// Ops replayed after the loaded snapshot, in order, for
    /// delivery to maintainers that restore from a blob (empty when
    /// no snapshot was loaded).
    pub tail_ops: Vec<crate::state::AppliedOp>,
}

fn create_segment_file(dir: &Path, name: &str) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))?;
    // Directory fsync so the new directory entry itself survives a crash.
    sync_dir(dir)
}

fn fresh_manifest(
    dir: &Path,
    generation: u64,
    hook: Option<&dyn crate::options::IoHook>,
) -> Result<Manifest> {
    let name = segment_name(generation, 1);
    create_segment_file(dir, &name)?;
    let manifest = Manifest::fresh(name);
    manifest.store(dir, hook)?;
    Ok(manifest)
}

fn rebuild_manifest_from_disk(
    dir: &Path,
    hook: Option<&dyn crate::options::IoHook>,
) -> Result<Manifest> {
    let names = list_segment_files(dir)?;
    if names.is_empty() {
        return fresh_manifest(dir, 1, hook);
    }
    let generation = crate::segment::parse_segment_name(&names[0])
        .map(|(generation, _)| generation)
        .unwrap_or(1);
    let manifest = Manifest {
        format_version: crate::options::FORMAT_VERSION,
        generation,
        segments: names,
        snapshot: None,
        trash: Vec::new(),
    };
    manifest.store(dir, hook)?;
    Ok(manifest)
}

fn truncate_segment(dir: &Path, name: &str, at: u64) -> Result<()> {
    let file = OpenOptions::new().write(true).open(dir.join(name))?;
    file.set_len(at)?;
    file.sync_all()?;
    Ok(())
}

/// Delete files belonging to no listed segment (crashed compaction
/// leftovers, stale hints/snapshots, atomic-write temp files).
/// Best effort per file. Caller holds the exclusive lock.
fn cleanup_orphan_files(dir: &Path, manifest: &Manifest) {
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
/// repair truncated the log at this segment.
#[allow(clippy::too_many_arguments)]
fn replay_scanned(
    state: &mut State,
    repaired: &mut u64,
    dir: &Path,
    name: &str,
    idx: usize,
    is_last: bool,
    from: u64,
    options: &Options,
    tail: Option<&mut Vec<crate::state::AppliedOp>>,
) -> Result<Option<usize>> {
    let outcome = scan_frames(&dir.join(name), from)?;
    let mut drop_from: Option<usize> = None;
    let bad_at = match outcome.end {
        ScanEnd::Eof => None,
        ScanEnd::TornTail { at } => {
            if is_last {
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
    // txid is an order check only (identity is segment position).
    let mut prev_txid = state.last_txid;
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
    let valid_len = bad_at.or(violation_at).unwrap_or(outcome.file_len);
    let mut tail = tail;
    for frame in &outcome.frames[..apply_count] {
        for (op, loc) in frame.ops.iter().zip(frame.locs.iter()) {
            if let Some(tail) = tail.as_deref_mut() {
                tail.push(state.capture_op(
                    dir,
                    op.table_id,
                    op.kind,
                    &op.key,
                    op.value.clone(),
                )?);
            }
            state.apply_op(
                op,
                loc,
                idx,
                frame.offset,
                frame.frame_len,
                options.inline_max,
            );
        }
        state.last_txid = frame.txid;
    }
    if bad_at.is_none() && violation_at.is_none() {
        state.segments[idx].len = valid_len;
    }
    Ok(drop_from)
}

/// Load and replay the database in `dir`, creating it when absent.
pub fn load(dir: &Path, options: &Options, cleanup_orphans: bool) -> Result<LoadOutcome> {
    std::fs::create_dir_all(dir)?;
    let mut repaired_bytes: u64 = 0;
    let hook = options.io_hook.as_deref();

    let mut manifest = match Manifest::load(dir) {
        Ok(Some(manifest)) => manifest,
        Ok(None) => rebuild_manifest_from_disk(dir, hook)?,
        Err(Error::Corruption { .. }) if options.repair => rebuild_manifest_from_disk(dir, hook)?,
        Err(other) => return Err(other),
    };

    if manifest.segments.is_empty() {
        manifest = fresh_manifest(dir, manifest.generation.max(1), hook)?;
    }

    // Drop segment names whose files are missing (repair) or fail.
    let mut keep = manifest.segments.len();
    for (idx, name) in manifest.segments.iter().enumerate() {
        if !dir.join(name).exists() {
            if options.repair {
                keep = idx;
                break;
            }
            return Err(Error::Corruption {
                segment: name.clone(),
                offset: 0,
            });
        }
    }
    let mut manifest_dirty = false;
    if keep == 0 {
        manifest = fresh_manifest(dir, manifest.generation.max(1), hook)?;
    } else if keep < manifest.segments.len() {
        manifest.segments.truncate(keep);
        manifest.store(dir, hook)?;
    }

    if cleanup_orphans {
        // Trash from an earlier compaction is retried under the
        // exclusive open lock; successes leave the list.
        if retry_trash(dir, &mut manifest.trash, hook) {
            manifest_dirty = true;
        }
        cleanup_orphan_files(dir, &manifest);
    }

    // Snapshot attempt: any failure means full replay, never an error.
    let mut snapshot_ignored = false;
    let mut snapshot_size: u64 = 0;
    let mut maintainer_snapshots: Vec<(String, u64, Vec<u8>)> = Vec::new();
    let mut covered_bytes: u64 = 0;
    let mut loaded: Option<(State, usize, u64)> = None;
    if let Some(snap_name) = manifest.snapshot.clone() {
        let parsed = std::fs::read(dir.join(&snap_name))
            .ok()
            .and_then(|bytes| {
                let size = bytes.len() as u64;
                crate::snapshot::parse_snapshot(&bytes)
                    .ok()
                    .map(|d| (d, size))
            })
            .filter(|(data, _)| data.generation == manifest.generation);
        match parsed {
            Some((data, size)) => {
                let covered: u64 = data
                    .segments
                    .iter()
                    .enumerate()
                    .map(|(i, seg)| {
                        if i < data.applied_segment {
                            seg.len
                        } else if i == data.applied_segment {
                            data.applied_offset
                        } else {
                            0
                        }
                    })
                    .sum();
                match crate::snapshot::state_from_snapshot(&data, &manifest.segments) {
                    Some((state, applied)) => {
                        covered_bytes = covered;
                        snapshot_size = size;
                        maintainer_snapshots = data.maintainer_blobs;
                        loaded = Some((state, applied, data.applied_offset));
                    }
                    None => snapshot_ignored = true,
                }
            }
            None => snapshot_ignored = true,
        }
    }
    let snapshot_loaded = loaded.is_some();
    let (mut state, start_idx, start_offset) = match loaded {
        Some((state, applied, offset)) => (state, applied, offset),
        None => (State::new(&manifest.segments), 0, 0),
    };
    let mut tail_ops: Vec<crate::state::AppliedOp> = Vec::new();

    let total = manifest.segments.len();
    let mut drop_from: Option<usize> = None;
    for idx in start_idx..total {
        let name = manifest.segments[idx].clone();
        let is_last = idx + 1 == total;
        let from = if idx == start_idx { start_offset } else { 0 };
        // Closed segments wholly inside the replay range may replay
        // from their hint file; any hint problem falls back to a scan.
        let mut hint_applied = false;
        let mut seg_tail: Vec<crate::state::AppliedOp> = Vec::new();
        if from == 0 && !is_last {
            let file_len = std::fs::metadata(dir.join(&name))?.len();
            if let Some(hint) = load_hint(dir, &name, file_len) {
                let tail_arg = if snapshot_loaded {
                    Some(&mut seg_tail)
                } else {
                    None
                };
                if apply_hint(&mut state, dir, &name, idx, &hint, tail_arg).is_ok() {
                    state.segments[idx].len = file_len;
                    hint_applied = true;
                } else {
                    seg_tail.clear();
                }
            }
        }
        if hint_applied {
            tail_ops.append(&mut seg_tail);
            continue;
        }
        let tail_arg = if snapshot_loaded {
            Some(&mut seg_tail)
        } else {
            None
        };
        drop_from = replay_scanned(
            &mut state,
            &mut repaired_bytes,
            dir,
            &name,
            idx,
            is_last,
            from,
            options,
            tail_arg,
        )?;
        tail_ops.append(&mut seg_tail);
        if drop_from.is_some() {
            break;
        }
    }

    if let Some(from) = drop_from {
        for name in &manifest.segments[from..] {
            repaired_bytes += std::fs::metadata(dir.join(name))
                .map(|m| m.len())
                .unwrap_or(0);
            let _ = std::fs::remove_file(dir.join(name));
            remove_hint(dir, name);
        }
        manifest.segments.truncate(from);
        state.segments.truncate(from);
        state.seg_index.clear();
        for (idx, meta) in state.segments.iter().enumerate() {
            state.seg_index.insert(meta.name.clone(), idx);
        }
        manifest.store(dir, hook)?;
        manifest_dirty = false;
    }

    let last = state.segments.len() - 1;
    state.applied_segment = last;
    state.applied_offset = state.segments[last].len;
    let total_valid: u64 = state.segments.iter().map(|m| m.len).sum();
    let bytes_since_snapshot = total_valid.saturating_sub(covered_bytes);
    if manifest_dirty {
        manifest.store(dir, hook)?;
    }

    Ok(LoadOutcome {
        state,
        manifest,
        repaired_bytes,
        snapshot_ignored,
        snapshot_size,
        bytes_since_snapshot,
        maintainer_snapshots,
        tail_ops,
    })
}
