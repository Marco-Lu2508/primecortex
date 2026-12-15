//! Group-commit leader: physical write, durability sync, rollback on
//! failure, and in-memory apply with maintainer notification.
//!
//! The generator thread (see `write`) holds the writer gate and the
//! exclusive file lock for a whole generation. Followers encode frames
//! contiguously while the leader writes; all frames of a generation
//! share one `sync_data()` (Full) or one write pass (Normal). Txids are
//! assigned here, at write time, under the file lock after catch-up —
//! encode-time allocation could collide across processes. If a
//! generation's write or sync fails, every frame is uncommitted:
//! truncate back to the group start, apply none, error to every waiter.
//! A frame never straddles segment rotation (rotate before writing;
//! oversized frames get their own segment).

use std::fs::{File, OpenOptions};
use std::io::Write;

use super::apply::apply_one;
use super::rotate::{rollback, rotate};
use super::{Db, DbShared, GroupInner, PreparedFrame};
use crate::codec::frame::encode_frame_into;
use crate::error::{Error, Result};
use crate::options::Durability;

/// Maximum estimated encoded bytes per commit generation.
pub(crate) const GROUP_MAX_BYTES: usize = 1024 * 1024;

/// A taken generation: prepared frames in commit order.
pub(crate) struct Taken {
    /// Prepared frames (txids/locations filled at write time).
    pub frames: Vec<PreparedFrame>,
}

/// End the current file-lock generation: clear flags, unlock `LOCK`,
/// wake followers. Caller holds the group lock.
pub(crate) fn end_generation(shared: &DbShared, group: &mut GroupInner) {
    group.leader_active = false;
    group.generation_open = false;
    group.file_held = false;
    group.caught_up_in_flock = false;
    group.catch_up_deferred = false;
    let _ = shared.lock_file.unlock();
    shared.gen_cond.notify_all();
}

/// Take up to `GROUP_MAX_BYTES` of queued frames (at least one) as the
/// next generation. Caller holds the group lock.
pub(crate) fn take_current(group: &mut GroupInner) -> Taken {
    let mut count = 0usize;
    let mut est = 0usize;
    for frame in &group.frames {
        if count > 0 && est + frame.est > GROUP_MAX_BYTES {
            break;
        }
        est += frame.est;
        count += 1;
    }
    let remaining = group.frames.split_off(count);
    let frames = std::mem::replace(&mut group.frames, remaining);
    group.est_bytes = group.est_bytes.saturating_sub(est);
    group.generation += 1;
    Taken { frames }
}

/// If `group` has queued frames and no leader, elect the caller and take
/// a generation; otherwise end the generation when the caller owns it.
pub(crate) fn abort_if_generator(
    shared: &DbShared,
    group: &mut GroupInner,
    is_generator: bool,
) -> Option<Taken> {
    if !is_generator {
        return None;
    }
    if !group.leader_active && !group.frames.is_empty() {
        group.leader_active = true;
        Some(take_current(group))
    } else {
        end_generation(shared, group);
        None
    }
}

fn open_append(shared: &DbShared, segment_name: &str) -> Result<File> {
    Ok(OpenOptions::new()
        .append(true)
        .open(shared.dir.join(segment_name))?)
}

fn fail_frames(frames: &mut [PreparedFrame], message: &str) {
    for frame in frames.iter_mut() {
        if let Some(sender) = frame.completed.take() {
            let _ = sender.send(Err(message.to_string()));
        }
    }
}

/// Run commit generations until the group queue drains. Called by the
/// generator thread with the writer gate and file lock already held;
/// releases the file lock (via [`end_generation`]) when the queue
/// empties. Results go to every member through its completion channel.
pub(crate) fn run_leader(db: &Db, first: Taken) {
    let shared = &db.shared;
    let _serial = shared.lock_serial();
    let mut write_buf = std::mem::take(&mut shared.lock_group().buf);
    let mut scratch = std::mem::take(&mut shared.lock_group().scratch);
    let mut taken = first;
    loop {
        let result = write_and_apply(shared, &mut write_buf, &mut scratch, &mut taken.frames);
        match &result {
            Ok(()) => {
                for frame in taken.frames.iter_mut() {
                    if let Some(sender) = frame.completed.take() {
                        let _ = sender.send(Ok(()));
                    }
                }
            }
            Err(e) => fail_frames(&mut taken.frames, &e.to_string()),
        }
        let mut group = shared.lock_group();
        if group.frames.is_empty() {
            // Recycle buffers, then end the generation (unlock + wake).
            write_buf.clear();
            group.buf = write_buf;
            group.scratch = scratch;
            end_generation(shared, &mut group);
            break;
        }
        taken = take_current(&mut group);
    }
}

/// Catch up, assign txids, and encode one generation into `write_buf`.
/// Runs under the file lock with group→state locks held briefly.
fn encode_generation(
    shared: &DbShared,
    write_buf: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    frames: &mut [PreparedFrame],
) -> Result<()> {
    let mut group = shared.lock_group();
    let base_txid = if group.caught_up_in_flock {
        // Synced during this file-lock tenure (every queued
        // writer's Phase B caught up before queueing, and no peer
        // can commit while the lock is held): only the table-id
        // allocator needs re-syncing here.
        let inner = shared.lock_state_write();
        if group.next_table_id < inner.state.next_table_id {
            group.next_table_id = inner.state.next_table_id;
        }
        inner.state.last_txid + 1
    } else {
        let mut inner = shared.lock_state_write();
        super::catch_up::catch_up_inner(shared, &mut inner, &mut group)?;
        if group.next_table_id < inner.state.next_table_id {
            group.next_table_id = inner.state.next_table_id;
        }
        inner.state.last_txid + 1
    };
    write_buf.clear();
    for (idx, frame) in frames.iter_mut().enumerate() {
        let txid = base_txid + idx as u64;
        let ops_only: Vec<crate::codec::frame::Op> =
            frame.ops.iter().map(|f| f.op.clone()).collect();
        frame.start = write_buf.len();
        frame.locs = encode_frame_into(write_buf, scratch, txid, &ops_only)?;
        frame.len = write_buf.len() - frame.start;
        frame.txid = txid;
    }
    Ok(())
}

/// Physically write one generation (rotating before any frame that would
/// straddle), sync per durability mode, then apply it to memory. On any
/// write/sync failure the generation is rolled back wholesale.
fn write_and_apply(
    shared: &DbShared,
    write_buf: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    frames: &mut [PreparedFrame],
) -> Result<()> {
    encode_generation(shared, write_buf, scratch, frames)?;
    let (pre_manifest, pre_seg_count, start_seg, start_len) = {
        let group = shared.lock_group();
        let inner = shared.lock_state_read();
        let last = inner
            .state
            .segments
            .last()
            .ok_or_else(|| Error::Codec("database has no segments".into()))?;
        let _ = &group;
        (
            inner.manifest.clone(),
            inner.state.segments.len(),
            last.name.clone(),
            last.len,
        )
    };
    let generation = frames.first().map(|f| f.generation).unwrap_or_default();
    let mut created: Vec<String> = Vec::new();
    let outcome: Result<()> = (|| {
        let mut cur_seg = start_seg.clone();
        let mut cur_len = start_len;
        let mut cur_file = open_append(shared, &cur_seg)?;
        for frame in frames.iter_mut() {
            let bytes = &write_buf[frame.start..frame.start + frame.len];
            if cur_len > 0 && cur_len + bytes.len() as u64 > shared.options.segment_bytes {
                if let Some(hook) = shared.hook() {
                    hook.on_sync(&shared.dir.join(&cur_seg))?;
                }
                cur_file.sync_all()?;
                cur_file = rotate(shared, &mut created, &cur_seg)?;
                cur_seg = created
                    .last()
                    .cloned()
                    .ok_or_else(|| Error::Codec("rotation produced no segment".into()))?;
                cur_len = 0;
            }
            frame.seg_name = cur_seg.clone();
            frame.frame_offset = cur_len;
            if let Some(hook) = shared.hook()
                && let Some(result) = hook.on_write(&shared.dir.join(&cur_seg), cur_len, bytes)
            {
                result?;
            }
            cur_file.write_all(bytes)?;
            cur_len += bytes.len() as u64;
        }
        if shared.options.durability == Durability::Full {
            if let Some(hook) = shared.hook() {
                hook.on_sync(&shared.dir.join(&cur_seg))?;
            }
            cur_file.sync_data()?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            apply_frames(shared, frames);
            Ok(())
        }
        Err(e) => {
            rollback(
                shared,
                &pre_manifest,
                pre_seg_count,
                &start_seg,
                start_len,
                &created,
            );
            let mut group = shared.lock_group();
            group
                .overlay
                .retain(|_, (old_gen, _)| *old_gen != generation);
            group
                .new_tables
                .retain(|(_, _, old_gen)| *old_gen != generation);
            Err(e)
        }
    }
}

/// Apply a written generation to in-memory state and clear its overlay
/// contributions. Caller holds the file lock + commit serial.
fn apply_frames(shared: &DbShared, frames: &[PreparedFrame]) {
    let generation = frames.first().map(|f| f.generation);
    let mut group = shared.lock_group();
    let mut inner = shared.lock_state_write();
    for frame in frames {
        let Some(&seg_idx) = inner.state.seg_index.get(&frame.seg_name) else {
            continue;
        };
        for (fop, loc) in frame.ops.iter().zip(frame.locs.iter()) {
            apply_one(
                shared,
                &mut inner,
                fop,
                loc,
                seg_idx,
                frame.frame_offset,
                frame.len as u64,
            );
        }
        inner.state.last_txid = frame.txid;
        inner.appended_since_snapshot += frame.len as u64;
        inner.state.applied_segment = seg_idx;
        inner.state.applied_offset = frame.frame_offset + frame.len as u64;
        let applied = inner.state.applied_offset;
        if let Some(meta) = inner.state.segments.get_mut(seg_idx) {
            meta.len = applied;
        }
    }
    if let Some(gen_id) = generation {
        group.overlay.retain(|_, (old, _)| *old != gen_id);
        group.new_tables.retain(|(_, _, old)| *old != gen_id);
    }
    // Publish before the generation's writers are released (the
    // leader signals completions after this, still under the file
    // lock): any peer reader that observes the new sequence and
    // catches up will find these frames complete on disk.
    shared.note_commit_seq(inner.state.last_txid);
}
