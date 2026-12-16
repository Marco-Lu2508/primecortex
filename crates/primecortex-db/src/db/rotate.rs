//! Segment rotation and failed-generation rollback.

use std::fs::{File, OpenOptions};

use super::DbShared;
use crate::error::{Error, Result};
use crate::manifest::Manifest;
use crate::segment::{create_segment_file, parse_segment_name, segment_name};

/// Create the next segment after `current`, register it in state and
/// manifest (atomic store + directory fsync), and return its write
/// handle (positioned writes; see `segment::create_segment_file`).
/// On failure the created file is removed best-effort.
pub(crate) fn rotate(shared: &DbShared, created: &mut Vec<String>, current: &str) -> Result<File> {
    let (generation, seq) = parse_segment_name(current)
        .ok_or_else(|| Error::Codec(format!("bad segment name {current}")))?;
    let _group = shared.lock_group();
    let mut inner = shared.lock_state_write();
    let mut seq = seq + 1;
    loop {
        let name = segment_name(generation, seq);
        let path = shared.dir.join(&name);
        match create_segment_file(
            &shared.dir,
            &name,
            shared.options.segment_bytes,
            shared.options.prealloc_initial_bytes,
            shared.options.prealloc_max_bytes,
        ) {
            Ok(file) => {
                let mut new_manifest = inner.manifest.clone();
                new_manifest.segments.push(name.clone());
                if let Err(e) = new_manifest.store(&shared.dir, shared.hook()) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                inner.state.register_segment(name.clone());
                inner.manifest = new_manifest;
                shared.refresh_stamp(&mut inner);
                // The manifest grew a segment without a commit
                // advancing the sequence: bump the layout epoch so
                // peer readers re-check instead of trusting their
                // mirrored segment list.
                shared.note_epoch_bump(&inner.state);
                // The previous segment is now closed: write its hint
                // (best effort — a failed hint just means scan-on-open).
                let _ = crate::hint::write_hint(&shared.dir, current);
                created.push(name.clone());
                return Ok(file);
            }
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                seq += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Undo a failed generation: truncate the start segment back to the
/// group start, restore the pre-group MANIFEST on disk, and only
/// then delete the segments the generation created (DB-5). At every
/// instant the on-disk MANIFEST therefore lists only files that
/// exist: a crash before the manifest store leaves the created
/// segments listed and present (replay truncates a torn tail as the
/// last segment), and a crash after it leaves them as orphans the
/// opener cleans up. If the manifest store itself fails, the
/// created files are left in place for the same reason; the
/// in-memory state is restored to the pre-group shape regardless,
/// and the next manifest store by this handle orphans them for
/// cleanup at open instead of leaving a dangling entry.
pub(crate) fn rollback(
    shared: &DbShared,
    pre_manifest: &Manifest,
    pre_seg_count: usize,
    start_seg: &str,
    start_len: u64,
    created: &[String],
) {
    if let Ok(file) = OpenOptions::new()
        .write(true)
        .open(shared.dir.join(start_seg))
    {
        let _ = file.set_len(start_len);
        // Restore preallocation (never below the logical start
        // length: an oversized start segment may exceed it).
        let target = shared.options.segment_bytes.max(start_len);
        if target > start_len {
            let _ = file.set_len(target);
        }
        let _ = file.sync_all();
    }
    // Best effort: if the failure was a failed rename, the on-disk
    // manifest is already the pre-group one and this store is a
    // harmless rewrite of the same contents.
    let stored = pre_manifest.store(&shared.dir, shared.hook()).is_ok();
    if stored {
        for name in created {
            let _ = std::fs::remove_file(shared.dir.join(name));
            crate::hint::remove_hint(&shared.dir, name);
        }
    }
    {
        let _group = shared.lock_group();
        let mut inner = shared.lock_state_write();
        inner.state.segments.truncate(pre_seg_count);
        if pre_seg_count > 0
            && let Some(meta) = inner.state.segments.get_mut(pre_seg_count - 1)
        {
            meta.len = start_len;
        }
        inner.state.rebuild_seg_index();
        inner.manifest = pre_manifest.clone();
        shared.refresh_stamp(&mut inner);
    }
    let _group = shared.lock_group();
    let mut inner = shared.lock_state_write();
    shared.refresh_stamp(&mut inner);
    // The manifest was rewritten back; peers must re-check layout.
    shared.note_epoch_bump(&inner.state);
}
