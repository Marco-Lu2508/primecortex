//! Owned-op application to `State` with optional deferred
//! point-index maintenance (T1I two-phase frame apply, phase 1).

use std::ops::Bound;

use crate::codec::frame::{Op, OpKind, OpLoc};
use crate::state::{ApplyOutcome, SYSTEM_TABLE_ID, State, ValueRef};

impl State {
    pub(crate) fn remove_key_inner(
        &mut self,
        table_id: u64,
        key: &[u8],
        maintain_index: bool,
    ) -> Option<ValueRef> {
        let old = self.data.get_mut(&table_id)?.remove(key)?;
        if maintain_index {
            self.index_remove(table_id, key);
        }
        let (seg, len) = (old.segment(), old.record_len());
        self.adjust_live(seg, -(len as i64));
        Some(old)
    }

    /// Like [`Self::apply_op_owned`] but without point-index
    /// maintenance (the caller replays a
    /// [`Self::build_index_plan`] afterwards).
    pub(crate) fn apply_op_owned_deferred(
        &mut self,
        op: Op,
        loc: &OpLoc,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
    ) -> ApplyOutcome {
        self.apply_op_owned_inner(op, loc, seg_idx, frame_offset, frame_len, inline_max, false)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_op_owned_inner(
        &mut self,
        op: Op,
        loc: &OpLoc,
        seg_idx: usize,
        frame_offset: u64,
        frame_len: u64,
        inline_max: usize,
        maintain_index: bool,
    ) -> ApplyOutcome {
        match op.kind {
            OpKind::Put => {
                let Some(value) = op.value else {
                    return ApplyOutcome {
                        replaced: None,
                        replaced_prefix: Vec::new(),
                    };
                };
                if op.table_id == SYSTEM_TABLE_ID {
                    self.register_system_entry(&op.key, &value);
                }
                let new_ref =
                    Self::make_ref_owned(value, loc, seg_idx, frame_offset, frame_len, inline_max);
                if maintain_index {
                    self.index_insert(op.table_id, &op.key, &new_ref);
                }
                let map = self.data.entry(op.table_id).or_default();
                let replaced = map.insert(op.key, new_ref);
                if let Some(old) = &replaced {
                    let (seg, len) = (old.segment(), old.record_len());
                    self.adjust_live(seg, -(len as i64));
                }
                self.adjust_live(seg_idx, loc.record_len as i64);
                ApplyOutcome {
                    replaced,
                    replaced_prefix: Vec::new(),
                }
            }
            OpKind::Delete => {
                let replaced = self.remove_key_inner(op.table_id, &op.key, maintain_index);
                ApplyOutcome {
                    replaced,
                    replaced_prefix: Vec::new(),
                }
            }
            OpKind::DeletePrefix => {
                let keys: Vec<Vec<u8>> = match self.data.get(&op.table_id) {
                    Some(map) => map
                        .range::<[u8], _>((Bound::Included(op.key.as_slice()), Bound::Unbounded))
                        .take_while(|(k, _)| k.starts_with(&op.key))
                        .map(|(k, _)| k.clone())
                        .collect(),
                    None => Vec::new(),
                };
                let mut replaced_prefix = Vec::with_capacity(keys.len());
                for key in &keys {
                    if let Some(old) = self.remove_key_inner(op.table_id, key, maintain_index) {
                        replaced_prefix.push(old);
                    }
                }
                ApplyOutcome {
                    replaced: None,
                    replaced_prefix,
                }
            }
        }
    }
}
