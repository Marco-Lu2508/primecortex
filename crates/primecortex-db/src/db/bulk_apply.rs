//! Per-frame apply for written generations (T1I): bulk-shape
//! judging and the collect bulk-build live here; `commit` keeps
//! generation taking, physical writes and rollback.

use std::collections::BTreeMap;

use super::apply::apply_one_owned_deferred;
use super::{DbInner, DbShared, FrameOp, PreparedFrame};
use crate::codec::frame::{Op, OpKind, OpLoc};
use crate::state::{SYSTEM_TABLE_ID, ValueRef};

impl crate::state::State {
    /// Bulk-apply a frame's trailing puts by collecting them into
    /// a fresh ordered map (T1I). Valid only when every op is a
    /// put to the same non-system table, keys strictly ascend,
    /// values are present, and the table map is absent/empty —
    /// the shape of bulk loads and seed writes. `collect` bulk-
    /// builds the tree (measured ~100 ns/op vs ~240 ns for
    /// sequential inserts on the bench host). Returns the ops
    /// back untouched on any mismatch (validation completes
    /// before any mutation). The caller owns the observed-table
    /// gate (maintainer notification needs per-op apply) and
    /// installs the point index afterwards via
    /// [`Self::index_from_map`].
    pub(crate) fn try_apply_bulk_puts(
        &mut self,
        ops: Vec<(Op, OpLoc)>,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> Result<(), Vec<(Op, OpLoc)>> {
        let Some((first, _)) = ops.first() else {
            return Ok(());
        };
        let tid = first.table_id;
        if tid == SYSTEM_TABLE_ID {
            return Err(ops);
        }
        let mut prev: Option<&[u8]> = None;
        for (op, _) in &ops {
            if op.kind != OpKind::Put || op.table_id != tid || op.value.is_none() {
                return Err(ops);
            }
            if let Some(p) = prev
                && !(p < op.key.as_slice())
            {
                return Err(ops);
            }
            prev = Some(&op.key);
        }
        if self.data.get(&tid).is_some_and(|map| !map.is_empty()) {
            return Err(ops);
        }
        let mut live = 0u64;
        let map: BTreeMap<Vec<u8>, ValueRef> = ops
            .into_iter()
            .map(|(op, loc)| {
                live += loc.record_len;
                let value = op.value.unwrap_or_default();
                let value_ref =
                    Self::make_ref_owned(value, &loc, seg_idx, frame_offset, frame_len, inline_max);
                (op.key, value_ref)
            })
            .collect();
        self.data.insert(tid, map);
        self.adjust_live(seg_idx, live as i64);
        Ok(())
    }
}

/// Apply one prepared frame to in-memory state (bulk collect
/// fast path or plain two-phase deferred apply). Caller holds
/// the state write lock.
pub(crate) fn apply_one_frame(
    shared: &DbShared,
    inner: &mut DbInner,
    frame: &mut PreparedFrame,
    seg_idx: usize,
) {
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
                inner,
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
                        inner,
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
                inner,
                fop,
                loc,
                seg_idx,
                frame.frame_offset,
                frame.len as u64,
            );
        }
        inner.state.apply_index_plan(plan);
    }
}
