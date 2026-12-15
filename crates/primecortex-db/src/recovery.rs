//! Open-time recovery: read the manifest, replay segment frames in order.
//!
//! A torn tail (bad/incomplete final frame of the last segment, nothing
//! valid after it) is truncated and opening continues — that is a crashed
//! append. Damage anywhere else is [`Error::Corruption`]; with
//! `Options::repair` the log is instead truncated at the first bad frame
//! (later segments dropped) and the dropped byte count is reported.
//!
//! `cleanup_orphans` is true only for the initial `Db::open`, which holds
//! the exclusive file lock while loading; catch-up reloads pass false so a
//! peer mid-rotation is never disturbed.

use std::fs::OpenOptions;
use std::path::Path;

use crate::error::{Error, Result};
use crate::manifest::{Manifest, sync_dir};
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
    if keep == 0 {
        // Every listed segment is missing and repair was requested:
        // start over with a fresh segment in the same generation.
        manifest = fresh_manifest(dir, manifest.generation.max(1), hook)?;
    } else if keep < manifest.segments.len() {
        manifest.segments.truncate(keep);
        manifest.store(dir, hook)?;
    }

    if cleanup_orphans {
        let listed: std::collections::HashSet<&str> =
            manifest.segments.iter().map(String::as_str).collect();
        for name in list_segment_files(dir)? {
            if !listed.contains(name.as_str()) {
                let _ = std::fs::remove_file(dir.join(&name));
            }
        }
    }

    let mut state = State::new(&manifest.segments);
    let total = manifest.segments.len();
    let mut drop_from: Option<usize> = None;

    for idx in 0..total {
        let name = manifest.segments[idx].clone();
        let outcome = scan_frames(&dir.join(&name), 0)?;
        let is_last = idx + 1 == total;
        let bad_at = match outcome.end {
            ScanEnd::Eof => None,
            ScanEnd::TornTail { at } => {
                if is_last {
                    repaired_bytes += outcome.file_len.saturating_sub(at);
                    truncate_segment(dir, &name, at)?;
                    state.segments[idx].len = at;
                    Some(at)
                } else if options.repair {
                    repaired_bytes += outcome.file_len.saturating_sub(at);
                    truncate_segment(dir, &name, at)?;
                    state.segments[idx].len = at;
                    drop_from = Some(idx + 1);
                    Some(at)
                } else {
                    return Err(Error::Corruption {
                        segment: name,
                        offset: at,
                    });
                }
            }
            ScanEnd::Corrupt { at } => {
                if options.repair {
                    repaired_bytes += outcome.file_len.saturating_sub(at);
                    truncate_segment(dir, &name, at)?;
                    state.segments[idx].len = at;
                    drop_from = Some(idx + 1);
                    Some(at)
                } else {
                    return Err(Error::Corruption {
                        segment: name,
                        offset: at,
                    });
                }
            }
        };
        // txid is an order check only (identity is segment position):
        // applied txids must strictly increase along the log.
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
                // Scan already flagged this segment; the earlier bad
                // offset wins and frames before it carry valid txids.
                apply_count = outcome.frames.len();
            } else if options.repair {
                repaired_bytes += outcome.file_len.saturating_sub(at);
                truncate_segment(dir, &name, at)?;
                state.segments[idx].len = at;
                drop_from = Some(idx + 1);
            } else {
                return Err(Error::Corruption {
                    segment: name,
                    offset: at,
                });
            }
        }
        let valid_len = bad_at.or(violation_at).unwrap_or(outcome.file_len);
        for frame in &outcome.frames[..apply_count] {
            for (op, loc) in frame.ops.iter().zip(frame.locs.iter()) {
                state.apply_op(op, loc, idx, frame.offset, options.inline_max);
            }
            state.last_txid = frame.txid;
        }
        if bad_at.is_none() && violation_at.is_none() {
            state.segments[idx].len = valid_len;
        }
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
        }
        manifest.segments.truncate(from);
        state.segments.truncate(from);
        state.seg_index.clear();
        for (idx, meta) in state.segments.iter().enumerate() {
            state.seg_index.insert(meta.name.clone(), idx);
        }
        manifest.store(dir, hook)?;
    }

    let last = state.segments.len() - 1;
    state.applied_segment = last;
    state.applied_offset = state.segments[last].len;

    Ok(LoadOutcome {
        state,
        manifest,
        repaired_bytes,
    })
}
