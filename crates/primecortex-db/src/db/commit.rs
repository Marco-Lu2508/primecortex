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

use super::apply::apply_one_owned_deferred;
use super::rotate::{ensure_zero_ahead, rollback, rotate, write_at};
use super::{Db, DbShared, FrameOp, GroupInner, OverlayMap, PreparedFrame};
use crate::codec::frame::{OpLoc, OpRef, encode_frame_into_iter};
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

/// Drop one generation's overlay contributions (applied or rolled
/// back), pruning per-table maps that become empty.
fn retain_overlay_generation(overlay: &mut OverlayMap, generation: u64) {
    overlay.retain(|_, entries| {
        entries.retain(|_, (g, _)| *g != generation);
        !entries.is_empty()
    });
}

fn fail_frames(frames: &mut [PreparedFrame], message: &str) {
    for frame in frames.iter_mut() {
        if let Some(sender) = frame.completed.take() {
            let _ = sender.send(Err(message.to_string()));
        }
    }
}

/// DB-8: fail every frame still queued behind a failed generation
/// and drop its overlay/new-table contributions. Such a frame's
/// closure may have run against the failed generation's overlay
/// (materialized writes, tables it created); committing it on top
/// of rolled-back state would persist phantom-based updates and
/// puts to a table id whose registration was rolled back. Frames
/// that queue after this drain run their closures on clean state
/// under the next tenure instead. Caller holds the group lock.
fn fail_queued_frames(group: &mut GroupInner, message: &str) {
    if group.frames.is_empty() {
        return;
    }
    let queued = std::mem::take(&mut group.frames);
    let mut generations: Vec<u64> = Vec::new();
    for mut frame in queued {
        group.est_bytes = group.est_bytes.saturating_sub(frame.est);
        if !frame.overlay_done {
            group.unmaterialized_frames = group.unmaterialized_frames.saturating_sub(1);
        }
        if !generations.contains(&frame.generation) {
            generations.push(frame.generation);
        }
        if let Some(sender) = frame.completed.take() {
            let _ = sender.send(Err(message.to_string()));
        }
    }
    for generation in generations {
        retain_overlay_generation(&mut group.overlay, generation);
        group
            .new_tables
            .retain(|(_, _, old_gen)| *old_gen != generation);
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
        // DB-1: a panic anywhere in the physical write/apply (an
        // IoHook callback, rotation, encode) must not unwind past
        // the leader leaving generation_open/file_held set and the
        // flock held for the process lifetime. Convert it to a
        // generation failure: waiters get an error, queued frames
        // are drained and failed (DB-8), and the loop bottom ends
        // the tenure like any other failure.
        let result: std::result::Result<(), String> =
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                write_and_apply(shared, &mut write_buf, &mut scratch, &mut taken.frames)
            })) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e.to_string()),
                Err(_) => Err("commit generation panicked".into()),
            };
        match &result {
            Ok(()) => {
                for frame in taken.frames.iter_mut() {
                    if let Some(sender) = frame.completed.take() {
                        let _ = sender.send(Ok(()));
                    }
                }
            }
            Err(message) => {
                fail_frames(&mut taken.frames, message);
                // Rolled-back unmaterialized frames will never be
                // applied; release their follower wait now. Frames
                // still queued behind the failed generation are
                // failed and dropped too (DB-8): their closures may
                // have observed its overlay or its new tables.
                let mut group = shared.lock_group();
                let dropped = taken.frames.iter().filter(|f| !f.overlay_done).count();
                group.unmaterialized_frames = group.unmaterialized_frames.saturating_sub(dropped);
                fail_queued_frames(&mut group, message);
                if group.unmaterialized_frames == 0 {
                    shared.gen_cond.notify_all();
                }
            }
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
    // Size the leader buffer once from the queued estimates
    // instead of doubling through a fresh bulk frame.
    let est_total: usize = frames.iter().map(|f| f.est).sum();
    write_buf.reserve(est_total);
    for (idx, frame) in frames.iter_mut().enumerate() {
        let txid = base_txid + idx as u64;
        frame.start = write_buf.len();
        frame.locs = encode_frame_into_iter(
            write_buf,
            scratch,
            txid,
            frame.ops.len(),
            frame.ops.iter().map(|f| OpRef {
                kind: f.op.kind,
                table_id: f.op.table_id,
                key: &f.op.key,
                value: f.op.value.as_deref(),
            }),
        )?;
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
        let (mut cur_file, allocated_seed) = shared.take_append_handle(&cur_seg)?;
        // Zero-written allocation high-water mark for the active
        // segment (see `rotate::ensure_zero_ahead`). A fresh
        // handle seeds it from the logical length (bytes already
        // on disk are allocated by definition) plus one window
        // claimed optimistically: segment creation zero-writes
        // and syncs that window, and treating a legacy sparse
        // tail as written only forfeits the optimisation until
        // the logical end crosses the window (the region reads
        // as zeroes either way, and `fdatasync` still syncs any
        // allocation a frame write itself causes).
        let mut allocated = allocated_seed.unwrap_or_else(|| {
            cur_len.max(crate::segment::prealloc_window(
                shared.options.segment_bytes,
            ))
        });
        let hook = shared.hook();
        // Contiguous run of frame bytes in `write_buf` not yet
        // written (no-hook path batches one write per segment;
        // with a hook, frames are written one by one exactly as
        // before so fault injection sees the same calls).
        let mut run_lo: Option<usize> = None;
        let mut run_off: u64 = 0;
        let mut run_hi = 0usize;
        for frame in frames.iter_mut() {
            let bytes_len = frame.len as u64;
            if shared.options.segment_bytes > 0
                && cur_len > 0
                && cur_len + bytes_len > shared.options.segment_bytes
            {
                if let Some(lo) = run_lo.take() {
                    ensure_zero_ahead(
                        shared,
                        &mut cur_file,
                        &mut allocated,
                        run_off + (run_hi - lo) as u64,
                    )?;
                    write_at(&mut cur_file, run_off, &write_buf[lo..run_hi])?;
                }
                if let Some(hook) = hook {
                    hook.on_sync(&shared.dir.join(&cur_seg))?;
                }
                // Preallocated segments keep a constant size after
                // creation (synced there), so sync_data suffices
                // before the manifest may reference the closed
                // segment; oversized segments grew past the
                // preallocation and keep sync_all, as do
                // append-grown (segment_bytes == 0) databases.
                if shared.options.segment_bytes > 0 && cur_len <= shared.options.segment_bytes {
                    cur_file.sync_data()?;
                } else {
                    cur_file.sync_all()?;
                }
                cur_file = rotate(shared, &mut created, &cur_seg)?;
                cur_seg = created
                    .last()
                    .cloned()
                    .ok_or_else(|| Error::Codec("rotation produced no segment".into()))?;
                cur_len = 0;
                // Creation zero-wrote and synced the new
                // segment's first window (see `create_segment_file`).
                allocated = crate::segment::prealloc_window(shared.options.segment_bytes);
            }
            frame.seg_name = cur_seg.clone();
            frame.frame_offset = cur_len;
            ensure_zero_ahead(shared, &mut cur_file, &mut allocated, cur_len + bytes_len)?;
            if let Some(hook) = hook {
                if let Some(lo) = run_lo.take() {
                    write_at(&mut cur_file, run_off, &write_buf[lo..run_hi])?;
                }
                let bytes = &write_buf[frame.start..frame.start + frame.len];
                if let Some(result) = hook.on_write(&shared.dir.join(&cur_seg), cur_len, bytes) {
                    result?;
                }
                write_at(&mut cur_file, cur_len, bytes)?;
            } else {
                if run_lo.is_none() {
                    run_lo = Some(frame.start);
                    run_off = cur_len;
                }
                run_hi = frame.start + frame.len;
            }
            cur_len += bytes_len;
        }
        if let Some(lo) = run_lo.take() {
            ensure_zero_ahead(
                shared,
                &mut cur_file,
                &mut allocated,
                run_off + (run_hi - lo) as u64,
            )?;
            write_at(&mut cur_file, run_off, &write_buf[lo..run_hi])?;
        }
        if shared.options.durability == Durability::Full {
            if let Some(hook) = hook {
                hook.on_sync(&shared.dir.join(&cur_seg))?;
            }
            cur_file.sync_data()?;
        }
        // Cache the handle for the next generation (the leader is
        // the only writer thread; writes are positioned at the
        // logical offsets chosen above).
        shared.store_append_handle(cur_seg, cur_file, allocated);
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
            retain_overlay_generation(&mut group.overlay, generation);
            group
                .new_tables
                .retain(|(_, _, old_gen)| *old_gen != generation);
            Err(e)
        }
    }
}

/// Apply a written generation to in-memory state and clear its overlay
/// contributions. Caller holds the file lock + commit serial.
fn apply_frames(shared: &DbShared, frames: &mut [PreparedFrame]) {
    let generation = frames.first().map(|f| f.generation);
    let mut group = shared.lock_group();
    let mut inner = shared.lock_state_write();
    for frame in frames.iter_mut() {
        let Some(&seg_idx) = inner.state.seg_index.get(&frame.seg_name) else {
            continue;
        };
        // Drain ops: apply moves keys/values into the index
        // instead of cloning them a second time. Two-phase point
        // index maintenance (T1I): collect the index plan first
        // (key clones batched), apply ops to the ordered maps,
        // then replay the plan — interleaving index allocations
        // with tree allocations scattered the tree heap layout
        // and slowed scans. Trailing ascending put runs to a
        // fresh unobserved table take the collect bulk-build
        // instead of per-op inserts.
        let mut ops = std::mem::take(&mut frame.ops);
        // Leading system-table ops (new-table registrations) come
        // first in every frame this writer encodes. Judge the
        // trailing run's bulk shape BEFORE building any index
        // plan: the observed gate reads the new table's name from
        // its registration op in the lead (a fresh table id cannot
        // be in `observed_tables` yet — ids are never reused — and
        // an unknown name falls back to per-op apply). Non-bulk
        // frames then follow the plain two-phase order (full
        // plan, all ops, plan replay); bulk frames never build a
        // plan for their trailing ops at all. Collect bulk-build
        // only for very large frames: below 250k ops per-op apply
        // measured equal end-to-end (the bulk row is 1M puts).
        let lead = ops
            .iter()
            .position(|fop| fop.op.table_id != crate::state::SYSTEM_TABLE_ID)
            .unwrap_or(ops.len());
        let bulk_tid: Option<u64> = if ops.len() - lead >= 250_000 {
            let tid = ops[lead].op.table_id;
            let registered_name = ops[..lead].iter().find_map(|fop| {
                if fop.op.table_id == crate::state::SYSTEM_TABLE_ID
                    && fop.op.value.as_deref() == Some(tid.to_le_bytes().as_slice())
                {
                    std::str::from_utf8(&fop.op.key).ok()
                } else {
                    None
                }
            });
            let unobserved = !inner.observed_tables.contains(&tid)
                && match inner.state.table_name(tid).or(registered_name) {
                    Some(name) => !inner.observed_names.contains(name),
                    None => false,
                };
            let shape_ok = unobserved
                && inner.state.data.get(&tid).is_none_or(|map| map.is_empty())
                && ops[lead..].iter().all(|fop| {
                    fop.op.kind == crate::codec::frame::OpKind::Put
                        && fop.op.table_id == tid
                        && fop.op.value.is_some()
                })
                && ops[lead..]
                    .windows(2)
                    .all(|pair| pair[0].op.key < pair[1].op.key);
            shape_ok.then_some(tid)
        } else {
            None
        };
        if let Some(tid) = bulk_tid {
            let lead_plan = crate::state::State::build_index_plan(
                ops[..lead].iter().map(|fop| &fop.op),
                &frame.locs[..lead],
                seg_idx,
                frame.frame_offset,
                frame.len as u64,
                shared.options.inline_max,
            );
            let lead_ops: Vec<FrameOp> = ops.drain(..lead).collect();
            for (fop, loc) in lead_ops.into_iter().zip(frame.locs[..lead].iter().copied()) {
                apply_one_owned_deferred(
                    shared,
                    &mut inner,
                    fop,
                    loc,
                    seg_idx,
                    frame.frame_offset,
                    frame.len as u64,
                );
            }
            inner.state.apply_index_plan(lead_plan);
            // Move ops out of their FrameOp wrappers (pre-images
            // are None for unobserved puts; see the gate above).
            let plain: Vec<(crate::codec::frame::Op, OpLoc)> = std::mem::take(&mut ops)
                .into_iter()
                .zip(frame.locs[lead..].iter().copied())
                .map(|(fop, loc)| (fop.op, loc))
                .collect();
            // Pre-checks above mirror the State validation, so this
            // succeeds; the Err arm reconstructs plain FrameOps
            // rather than dropping the run.
            match inner.state.try_apply_bulk_puts(
                plain,
                seg_idx,
                frame.frame_offset,
                frame.len as u64,
                shared.options.inline_max,
            ) {
                Ok(()) => {
                    inner.state.index_from_map(tid);
                }
                Err(plain_ops) => {
                    for (op, loc) in plain_ops {
                        apply_one_owned_deferred(
                            shared,
                            &mut inner,
                            super::FrameOp {
                                op,
                                old: None,
                                removed: Vec::new(),
                            },
                            loc,
                            seg_idx,
                            frame.frame_offset,
                            frame.len as u64,
                        );
                    }
                }
            }
        } else {
            let plan = crate::state::State::build_index_plan(
                ops.iter().map(|fop| &fop.op),
                &frame.locs,
                seg_idx,
                frame.frame_offset,
                frame.len as u64,
                shared.options.inline_max,
            );
            for (fop, loc) in ops.into_iter().zip(frame.locs.iter().copied()) {
                apply_one_owned_deferred(
                    shared,
                    &mut inner,
                    fop,
                    loc,
                    seg_idx,
                    frame.frame_offset,
                    frame.len as u64,
                );
            }
            inner.state.apply_index_plan(plan);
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
        retain_overlay_generation(&mut group.overlay, gen_id);
        group.new_tables.retain(|(_, _, old)| *old != gen_id);
    }
    // Release followers waiting on unmaterialized frames this
    // generation skipped materializing (see `write`).
    let applied_unmaterialized = frames.iter().filter(|f| !f.overlay_done).count();
    if applied_unmaterialized > 0 {
        group.unmaterialized_frames = group
            .unmaterialized_frames
            .saturating_sub(applied_unmaterialized);
        if group.unmaterialized_frames == 0 {
            shared.gen_cond.notify_all();
        }
    }
    // Publish before the generation's writers are released (the
    // leader signals completions after this, still under the file
    // lock): any peer reader that observes the new sequence and
    // catches up will find these frames complete on disk.
    shared.note_commit_seq(&inner.state);
}
