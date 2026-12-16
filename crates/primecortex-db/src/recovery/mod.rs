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
//! dropped byte count is reported. Normal (non-repair) open is
//! deliberately lazy: hint-covered closed segments are trusted
//! without scanning frames, so middle damage there surfaces as
//! [`Error::Corruption`] at read time (never as wrong bytes) —
//! `Db::verify` reports it without opening, and a repair open
//! scans every segment (hints and snapshot coverage included),
//! truncates at the damage and counts the dropped bytes. A corrupt
//! or unknown-version snapshot is ignored (flagged in the outcome)
//! and never fails the open: the full log replays instead.
//!
//! `cleanup_orphans` is true only for the initial `Db::open`, which
//! holds the exclusive file lock while loading; catch-up reloads
//! pass false so a peer mid-rotation is never disturbed.
//!
//! Catch-up reloads also run READ-ONLY (DB-6/DB-7): they hold no file
//! lock, so they never create, truncate, delete or store anything —
//! repair branches are disabled even on repair-opened handles, a torn
//! tail in a closed segment is corruption for the caller's retry, and
//! the active (last) segment is scanned only up to a published
//! committed head (or not at all past the replay start when no head
//! is available), so a peer's written-but-not-yet-synced frame is
//! never applied. Truncation stays reserved for `Db::open` under the
//! exclusive lock.

pub mod replay;

use std::path::Path;

use crate::error::{Error, Result};
use crate::hint::{apply_hint, load_hint, remove_hint};
use crate::manifest::{Manifest, retry_trash};
use crate::options::Options;
use crate::segment::{list_segment_files, segment_name};
use crate::state::State;

use replay::{cleanup_orphan_files, replay_scanned};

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

fn fresh_manifest(
    dir: &Path,
    generation: u64,
    hook: Option<&dyn crate::options::IoHook>,
    options: &crate::options::Options,
) -> Result<Manifest> {
    let name = segment_name(generation, 1);
    // Preallocated at full length (creation syncs size + dir entry).
    drop(crate::segment::create_segment_file(
        dir,
        &name,
        options.segment_bytes,
        options.prealloc_initial_bytes,
        options.prealloc_max_bytes,
    )?);
    let manifest = Manifest::fresh(name);
    manifest.store(dir, hook)?;
    Ok(manifest)
}

fn rebuild_manifest_from_disk(
    dir: &Path,
    hook: Option<&dyn crate::options::IoHook>,
    options: &crate::options::Options,
) -> Result<Manifest> {
    let names = list_segment_files(dir)?;
    if names.is_empty() {
        return fresh_manifest(dir, 1, hook, options);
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

/// True when the segment at `name` parses as a clean frame chain
/// ending exactly at EOF (used by repair-mode snapshot validation;
/// ignores hint files entirely).
fn segment_chain_clean(dir: &Path, name: &str) -> bool {
    match crate::segment::scan_frames(&dir.join(name), 0) {
        Ok(outcome) => outcome.end == crate::segment::ScanEnd::Eof,
        Err(_) => false,
    }
}

/// True when the segment's frame chain breaks strictly before
/// `upto` (a snapshot covers frames before that offset; damage at
/// or after it belongs to the replay range and is handled there).
fn segment_bad_before(dir: &Path, name: &str, upto: u64) -> bool {
    match crate::segment::scan_frames(&dir.join(name), 0) {
        Ok(outcome) => match outcome.end {
            crate::segment::ScanEnd::Eof => false,
            crate::segment::ScanEnd::TornTail { at } | crate::segment::ScanEnd::Corrupt { at } => {
                at < upto
            }
        },
        Err(_) => true,
    }
}

/// Load and replay the database in `dir`, creating it when absent.
pub fn load(dir: &Path, options: &Options, cleanup_orphans: bool) -> Result<LoadOutcome> {
    load_inner(dir, options, cleanup_orphans, None, false, false)
}

/// Read-only initial open (E20): like a lock-free reload
/// (read-only load mode, no cleanup, repair disabled) but the
/// last segment scans to its logical end. Safe because the caller
/// holds the shared `LOCK` for the whole load: no writer generation
/// is in flight (a writer needs the exclusive lock), so a torn
/// tail is a crashed writer's leftover — replay stops there
/// without truncating, and every committed frame is included.
pub(crate) fn load_readonly_open(dir: &Path, options: &Options) -> Result<LoadOutcome> {
    load_inner(dir, options, false, None, true, true)
}

/// Like [`load`], but when the manifest's last segment is the
/// `head` segment (index, logical length — the COMMITSEQ-published
/// applied head), its replay scan stops at that length. Catch-up
/// reloads pass the verified published head so a reload racing
/// peer compactions does not zero-scan a preallocated tail (63 MiB
/// of zeroes at the default segment size) on every attempt;
/// `Db::open` passes no bound and scans to the classified logical
/// end. Only the last segment is bounded (see `load_inner`).
/// `read_only` is the catch-up reload mode (DB-6): no file is
/// created, truncated, deleted or stored, repair branches are
/// disabled, and an unbound last segment contributes no frames past
/// the replay start (DB-7).
pub(crate) fn load_bounded(
    dir: &Path,
    options: &Options,
    cleanup_orphans: bool,
    head: Option<(usize, u64)>,
    read_only: bool,
) -> Result<LoadOutcome> {
    load_inner(dir, options, cleanup_orphans, head, read_only, false)
}

fn load_inner(
    dir: &Path,
    options: &Options,
    cleanup_orphans: bool,
    head: Option<(usize, u64)>,
    read_only: bool,
    scan_last_to_end: bool,
) -> Result<LoadOutcome> {
    if !read_only {
        std::fs::create_dir_all(dir)?;
    }
    let mut repaired_bytes: u64 = 0;
    let hook = options.io_hook.as_deref();

    let corrupt_manifest = || Error::Corruption {
        segment: "MANIFEST".into(),
        offset: 0,
    };
    let mut manifest = match Manifest::load(dir) {
        Ok(Some(manifest)) => manifest,
        Ok(None) => {
            if read_only {
                return Err(corrupt_manifest());
            }
            rebuild_manifest_from_disk(dir, hook, options)?
        }
        Err(Error::Corruption { .. }) if options.repair && !read_only => {
            rebuild_manifest_from_disk(dir, hook, options)?
        }
        Err(other) => return Err(other),
    };

    if manifest.segments.is_empty() {
        if read_only {
            return Err(corrupt_manifest());
        }
        manifest = fresh_manifest(dir, manifest.generation.max(1), hook, options)?;
    }

    // Drop segment names whose files are missing (repair) or fail.
    // Read-only loads never drop: a missing file is corruption the
    // caller's stale-generation retry resolves (DB-6).
    let mut keep = manifest.segments.len();
    for (idx, name) in manifest.segments.iter().enumerate() {
        if !dir.join(name).exists() {
            if options.repair && !read_only {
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
        if read_only {
            return Err(corrupt_manifest());
        }
        manifest = fresh_manifest(dir, manifest.generation.max(1), hook, options)?;
    } else if keep < manifest.segments.len() {
        manifest.segments.truncate(keep);
        manifest.store(dir, hook)?;
    }

    if cleanup_orphans && !read_only {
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
        let built = std::fs::read(dir.join(&snap_name)).ok().and_then(|bytes| {
            let size = bytes.len() as u64;
            crate::snapshot::parse::parse_and_build(&bytes, &manifest.segments).map(
                |(state, applied, generation, blobs, covered)| {
                    (state, applied, generation, blobs, covered, size)
                },
            )
        });
        match built {
            Some((state, applied, generation, blobs, covered, size))
                if generation == manifest.generation =>
            {
                covered_bytes = covered;
                snapshot_size = size;
                maintainer_snapshots = blobs;
                let offset = state.applied_offset;
                loaded = Some((state, applied, offset));
            }
            _ => snapshot_ignored = true,
        }
    }
    let mut snapshot_loaded = loaded.is_some();
    let (mut state, mut start_idx, mut start_offset) = match loaded {
        Some((state, applied, offset)) => (state, applied, offset),
        None => (State::new(&manifest.segments), 0, 0),
    };
    if !snapshot_loaded {
        // Full replay defers the point-index build to the first
        // read (T1I review): maintenance paths skip while pending
        // and replay pays decode + ordered inserts only, instead
        // of per-frame plan clones + hash inserts (+47% replay
        // open measured). Snapshot-loaded states are already
        // pending from `parse_snapshot`.
        state.point_index_pending = true;
    }
    if options.repair && snapshot_loaded && !read_only {
        // Repair verifies every segment, including the ones a
        // snapshot covers: fast open is lazy (hint-covered damage
        // surfaces at read time, never as wrong bytes), but a
        // repair open must find and truncate it. If any covered
        // frame chain is broken, drop the snapshot and replay the
        // whole log under repair rules instead.
        let covered_bad = (0..start_idx).any(|i| !segment_chain_clean(dir, &manifest.segments[i]))
            || (start_idx < manifest.segments.len()
                && segment_bad_before(dir, &manifest.segments[start_idx], start_offset));
        if covered_bad {
            state = State::new(&manifest.segments);
            start_idx = 0;
            start_offset = 0;
            covered_bytes = 0;
            snapshot_size = 0;
            maintainer_snapshots.clear();
            snapshot_ignored = true;
            snapshot_loaded = false;
        }
    }
    let mut tail_ops: Vec<crate::state::AppliedOp> = Vec::new();

    let total = manifest.segments.len();
    let mut drop_from: Option<usize> = None;
    for idx in start_idx..total {
        let name = manifest.segments[idx].clone();
        let is_last = idx + 1 == total;
        let from = if idx == start_idx { start_offset } else { 0 };
        // Closed segments wholly inside the replay range may replay
        // from their hint file; any hint problem falls back to a scan.
        // Repair opens skip hints entirely: every segment is
        // frame-scanned so middle damage truncates (and is counted
        // in repaired_bytes) instead of surfacing lazily at read.
        // Read-only reloads may use hints even on repair-opened
        // handles: hint application mutates memory only and now
        // rolls back cleanly on any error (DB-11).
        let mut hint_applied = false;
        let mut seg_tail: Vec<crate::state::AppliedOp> = Vec::new();
        if from == 0 && !is_last && (!options.repair || read_only) {
            let file_len = std::fs::metadata(dir.join(&name))?.len();
            if let Some(hint) = load_hint(dir, &name, file_len) {
                let tail_arg = if snapshot_loaded {
                    Some(&mut seg_tail)
                } else {
                    None
                };
                if apply_hint(&mut state, dir, &name, idx, &hint, tail_arg).is_ok() {
                    state.segments[idx].len = hint.segment_len;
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
        // Bound the published-head segment's scan (see load_bounded);
        // ignore a bound that ends before the replay start (stale
        // publish vs a newer snapshot) and scan unbounded instead.
        // Only the last segment is ever bounded: a stale bound from
        // a previous generation can only shorten this replay to the
        // bound, and the next catch-up rescans the remainder of the
        // last segment — bounding a middle segment could skip
        // frames permanently.
        // DB-7: a read-only reload with no published head for the
        // last segment scans nothing past the replay start there —
        // frames beyond it may be written but not yet synced, and
        // applying them could resurrect a rolled-back phantom. The
        // next bounded catch-up (or rotation closing the segment)
        // picks them up once a head is published.
        let upto = head
            .and_then(|(seg, len)| (seg == idx && is_last && len >= from).then_some(len))
            .or_else(|| (read_only && is_last && !scan_last_to_end).then_some(from));
        drop_from = replay_scanned(
            &mut state,
            &mut repaired_bytes,
            dir,
            &name,
            idx,
            is_last,
            from,
            upto,
            options,
            read_only,
            tail_arg,
        )?;
        tail_ops.append(&mut seg_tail);
        if drop_from.is_some() {
            break;
        }
    }

    if let Some(from) = drop_from {
        if read_only {
            // Unreachable by construction (read-only replay never
            // sets drop_from); refuse to mutate if that changes.
            return Err(Error::Corruption {
                segment: "MANIFEST".into(),
                offset: 0,
            });
        }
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
    if manifest_dirty && !read_only {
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
