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

use super::{Db, DbShared, FrameOp, GroupInner, PreparedFrame};
use crate::codec::frame::{encode_frame_into, OpKind};
use crate::error::{Error, Result};
use crate::lock::ExclusiveLock;
use crate::maintainer::Maintainer;
use crate::manifest::{sync_dir, Manifest};
use crate::options::Durability;
use crate::segment::{parse_segment_name, segment_name};
use crate::state::{State, ValueRef, SYSTEM_TABLE_ID};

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

impl DbShared {
    /// Notify the index maintainer and any custom maintainers for
    /// `table` about one applied op (pre-image captured in `fop`).
    /// Maintainers must not call back into the database synchronously.
    pub(crate) fn notify(&self, inner: &super::DbInner, table: &str, fop: &FrameOp) {
        let key = fop.op.key.as_slice();
        match fop.op.kind {
            OpKind::Put => {
                if let Some(new) = &fop.op.value {
                    inner
                        .index_maintainer
                        .on_put(table, key, fop.old.as_deref(), new);
                    for (name, maintainer) in &inner.maintainers {
                        if name == table {
                            maintainer.on_put(table, key, fop.old.as_deref(), new);
                        }
                    }
                }
            }
            OpKind::Delete => {
                if let Some(old) = &fop.old {
                    inner.index_maintainer.on_delete(table, key, old);
                    for (name, maintainer) in &inner.maintainers {
                        if name == table {
                            maintainer.on_delete(table, key, old);
                        }
                    }
                }
            }
            OpKind::DeletePrefix => {
                inner
                    .index_maintainer
                    .on_delete_prefix(table, key, &fop.removed);
                for (name, maintainer) in &inner.maintainers {
                    if name == table {
                        maintainer.on_delete_prefix(table, key, &fop.removed);
                    }
                }
            }
        }
    }
}

/// Extract `(segment, offset, len)` cache keys from refs about to be
/// replaced/removed by `fop`, without cloning inline bytes.
fn stale_cache_keys(state: &State, fop: &FrameOp) -> Vec<(usize, u64, u64)> {
    fn key_of(value_ref: &ValueRef) -> Option<(usize, u64, u64)> {
        match value_ref {
            ValueRef::File {
                segment,
                offset,
                len,
                ..
            } => Some((*segment, *offset, *len)),
            ValueRef::Inline { .. } => None,
        }
    }
    let mut keys = Vec::new();
    match fop.op.kind {
        OpKind::DeletePrefix => {
            if let Some(map) = state.data.get(&fop.op.table_id) {
                for (key, value_ref) in map.range(fop.op.key.clone()..) {
                    if !key.starts_with(&fop.op.key) {
                        break;
                    }
                    if let Some(k) = key_of(value_ref) {
                        keys.push(k);
                    }
                }
            }
        }
        _ => {
            if let Some(value_ref) = state.get_ref(fop.op.table_id, &fop.op.key) {
                if let Some(k) = key_of(value_ref) {
                    keys.push(k);
                }
            }
        }
    }
    keys
}

/// Apply one op to state (cache invalidation, index update, maintainer
/// notification). Caller holds the state write lock.
pub(crate) fn apply_one(
    shared: &DbShared,
    inner: &mut super::DbInner,
    fop: &FrameOp,
    loc: &crate::codec::frame::OpLoc,
    seg_idx: usize,
    frame_offset: u64,
) {
    for key in stale_cache_keys(&inner.state, fop) {
        shared.cache.invalidate(&key);
    }
    let table_name = if fop.op.table_id == SYSTEM_TABLE_ID {
        None
    } else {
        inner.state.table_name(fop.op.table_id).map(str::to_string)
    };
    inner.state.apply_op(
        &fop.op,
        loc,
        seg_idx,
        frame_offset,
        shared.options.inline_max,
    );
    if let Some(name) = &table_name {
        shared.notify(inner, name, fop);
    }
}

fn open_append(shared: &DbShared, segment_name: &str) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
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

/// Create the next segment after `current`, register it in state and
/// manifest (atomic store + directory fsync), and return its append
/// handle. On failure the created file is removed best-effort.
fn rotate(shared: &DbShared, created: &mut Vec<String>, current: &str) -> Result<File> {
    let (generation, seq) = parse_segment_name(current)
        .ok_or_else(|| Error::Codec(format!("bad segment name {current}")))?;
    let mut group = shared.lock_group();
    let mut inner = shared.lock_state_write();
    let mut seq = seq + 1;
    loop {
        let name = segment_name(generation, seq);
        let path = shared.dir.join(&name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                drop(file);
                sync_dir(&shared.dir)?;
                let mut new_manifest = inner.manifest.clone();
                new_manifest.segments.push(name.clone());
                if let Err(e) = new_manifest.store(&shared.dir, shared.hook()) {
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                inner.state.register_segment(name.clone());
                inner.manifest = new_manifest;
                shared.refresh_stamp(&mut inner);
                created.push(name.clone());
                return open_append(shared, &name);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                seq += 1;
            }
            Err(e) => return Err(Error::Io(e)),
        }
    }
}

/// Undo a failed generation: delete segments it created, truncate the
/// start segment back to the group start, and restore state/manifest.
fn rollback(
    shared: &DbShared,
    pre_manifest: &Manifest,
    pre_seg_count: usize,
    start_seg: &str,
    start_len: u64,
    created: &[String],
) {
    for name in created {
        let _ = std::fs::remove_file(shared.dir.join(name));
    }
    if let Ok(file) = OpenOptions::new().write(true).open(shared.dir.join(start_seg)) {
        let _ = file.set_len(start_len);
        let _ = file.sync_all();
    }
    {
        let mut group = shared.lock_group();
        let mut inner = shared.lock_state_write();
        inner.state.segments.truncate(pre_seg_count);
        if pre_seg_count > 0 {
            if let Some(meta) = inner.state.segments.get_mut(pre_seg_count - 1) {
                meta.len = start_len;
            }
        }
        inner.state.rebuild_seg_index();
        inner.manifest = pre_manifest.clone();
        shared.refresh_stamp(&mut inner);
    }
    // Best effort: if the failure was a failed rename, the on-disk
    // manifest is already the pre-group one.
    let _ = pre_manifest.store(&shared.dir, shared.hook());
    let mut group = shared.lock_group();
    let mut inner = shared.lock_state_write();
    shared.refresh_stamp(&mut inner);
    let _ = (&group, &inner);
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
    let mut inner = shared.lock_state_write();
    super::catch_up::catch_up_inner(shared, &mut inner, &mut group)?;
    let mut txid = inner.state.last_txid + 1;
    write_buf.clear();
    for frame in frames.iter_mut() {
        let ops_only: Vec<crate::codec::frame::Op> =
            frame.ops.iter().map(|f| f.op.clone()).collect();
        frame.start = write_buf.len();
        frame.locs = encode_frame_into(write_buf, scratch, txid, &ops_only)?;
        frame.len = write_buf.len() - frame.start;
        frame.txid = txid;
        txid += 1;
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
            if let Some(hook) = shared.hook() {
                if let Some(result) = hook.on_write(&shared.dir.join(&cur_seg), cur_len, bytes) {
                    result?;
                }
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
            rollback(shared, &pre_manifest, pre_seg_count, &start_seg, start_len, &created);
            let mut group = shared.lock_group();
            group.overlay.retain(|_, (old_gen, _)| *old_gen != generation);
            group.new_tables.retain(|(_, _, old_gen)| *old_gen != generation);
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
            apply_one(shared, &mut inner, fop, loc, seg_idx, frame.frame_offset);
        }
        inner.state.last_txid = frame.txid;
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
}


