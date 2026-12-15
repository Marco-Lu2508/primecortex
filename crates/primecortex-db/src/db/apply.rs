//! Applying prepared ops to state: cache invalidation, index/state
//! update, and maintainer notification. Shared by the commit leader
//! (`commit`) and peer-frame catch-up (`catch_up`).

use super::{DbShared, FrameOp};
use crate::codec::frame::OpKind;
use crate::maintainer::Maintainer;
use crate::state::{SYSTEM_TABLE_ID, State, ValueRef};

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
                    inner
                        .fts_maintainer
                        .on_put(table, key, fop.old.as_deref(), new);
                    inner
                        .vector_maintainer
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
                    inner.fts_maintainer.on_delete(table, key, old);
                    inner.vector_maintainer.on_delete(table, key, old);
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
                inner
                    .fts_maintainer
                    .on_delete_prefix(table, key, &fop.removed);
                inner
                    .vector_maintainer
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
            if let Some(value_ref) = state.get_ref(fop.op.table_id, &fop.op.key)
                && let Some(k) = key_of(value_ref)
            {
                keys.push(k);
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
    frame_len: u64,
) {
    for key in stale_cache_keys(&inner.state, fop) {
        shared.cache.invalidate(&key);
    }
    // Notification is skipped entirely for tables with no
    // maintainer (the plain-KV fast path): no name resolution, no
    // maintainer lock/hash churn per op. A name registered
    // before its table existed is promoted to its id on sight.
    let table_id = fop.op.table_id;
    let mut observed = table_id != SYSTEM_TABLE_ID && inner.observed_tables.contains(&table_id);
    if !observed
        && table_id != SYSTEM_TABLE_ID
        && !inner.observed_names.is_empty()
        && let Some(name) = inner.state.table_name(table_id)
        && inner.observed_names.contains(name)
    {
        inner.observed_tables.insert(table_id);
        observed = true;
    }
    inner.state.apply_op(
        &fop.op,
        loc,
        seg_idx,
        frame_offset,
        frame_len,
        shared.options.inline_max,
    );
    if observed && let Some(name) = inner.state.table_name(table_id).map(str::to_string) {
        shared.notify(inner, &name, fop);
    }
}
