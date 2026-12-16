//! Two-phase point-index maintenance for frame-granular apply
//! (T1I): phase 0 collects an [`IndexPlan`] (allocations batched
//! before ordered-map inserts), phase 1 applies ops with index
//! maintenance deferred, phase 2 replays the plan onto the index.

use crate::codec::frame::{HEADER_LEN, Op, OpKind, OpLoc};
use crate::point_index::{IndexPlan, POINT_INLINE_MAX_BYTES, PointEntry, PointLoc};
use crate::state::State;

impl State {
    /// Collect the point-index updates for one frame's ops, in
    /// op order (phase 0 of the two-phase frame apply; see
    /// [`Self::apply_index_plan`]). Allocations made here (key
    /// clones, and inline-entry byte clones while under the cap)
    /// are batched before the frame's ordered-map inserts so
    /// tree allocations stay contiguous. Frames whose inline
    /// put bytes exceed the cap fall back to key-only steps
    /// (entries derived at replay): cloning a whole huge frame's
    /// values into the plan would double its transient memory
    /// for no correctness gain.
    pub(crate) fn build_index_plan<'a>(
        &self,
        ops: impl Iterator<Item = &'a Op>,
        locs: &[OpLoc],
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> Vec<IndexPlan> {
        if self.point_index_pending {
            return Vec::new();
        }
        const PLAN_INLINE_CAP_BYTES: usize = 128 * 1024 * 1024;
        let mut plan = Vec::new();
        let mut inline_bytes = 0usize;
        let mut capped = false;
        for (op, loc) in ops.zip(locs.iter()) {
            match op.kind {
                OpKind::Put => {
                    let entry = if capped {
                        None
                    } else if let Some(value) = &op.value {
                        if value.len() <= inline_max.min(POINT_INLINE_MAX_BYTES) {
                            inline_bytes = inline_bytes.saturating_add(value.len());
                            if inline_bytes > PLAN_INLINE_CAP_BYTES {
                                capped = true;
                                None
                            } else {
                                Some(PointEntry::Inline(value.clone()))
                            }
                        } else {
                            Some(PointEntry::Loc(PointLoc {
                                segment: seg_idx,
                                offset: frame_offset
                                    + HEADER_LEN
                                    + loc.value_offset.unwrap_or_default(),
                                len: value.len() as u64,
                                frame_offset,
                                frame_len,
                            }))
                        }
                    } else {
                        None
                    };
                    plan.push(IndexPlan::Insert(op.table_id, op.key.clone(), entry));
                }
                OpKind::Delete => plan.push(IndexPlan::Remove(op.table_id, op.key.clone())),
                OpKind::DeletePrefix => {
                    plan.push(IndexPlan::Prefix(op.table_id, op.key.clone()));
                }
            }
        }
        if capped {
            for step in &mut plan {
                if let IndexPlan::Insert(_, _, entry) = step {
                    *entry = None;
                }
            }
        }
        plan
    }

    /// Replay a frame's [`Self::build_index_plan`] onto the point
    /// index (phase 2), after the ops were applied to `data` with
    /// [`Self::apply_op_owned_deferred`] (phase 1). Insert steps
    /// without a pre-cloned entry derive it from the post-frame
    /// `data` ref: if a later op in the same frame overwrote or
    /// deleted the key, derivation yields the final value (or
    /// nothing), and the later Remove/Prefix steps in plan order
    /// clear any intermediate entry — replaying the plan in op
    /// order converges to the post-frame index exactly.
    pub(crate) fn apply_index_plan(&mut self, plan: Vec<IndexPlan>) {
        if self.point_index_pending {
            return;
        }
        for step in plan {
            match step {
                IndexPlan::Insert(tid, key, entry) => {
                    let entry = entry.or_else(|| {
                        self.data
                            .get(&tid)
                            .and_then(|map| map.get(&key))
                            .map(PointEntry::from_ref)
                    });
                    if let Some(entry) = entry {
                        self.point_index.entry(tid).or_default().insert(key, entry);
                    }
                }
                IndexPlan::Remove(tid, key) => self.index_remove(tid, &key),
                IndexPlan::Prefix(tid, prefix) => {
                    if let Some(inner) = self.point_index.get_mut(&tid) {
                        let keys: Vec<Vec<u8>> = inner
                            .keys()
                            .filter(|k| k.starts_with(&prefix))
                            .cloned()
                            .collect();
                        for key in keys {
                            inner.remove(&key);
                        }
                    }
                }
            }
        }
    }
}
