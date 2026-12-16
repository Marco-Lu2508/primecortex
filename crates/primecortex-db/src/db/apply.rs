//! Applying prepared ops to state: cache invalidation, index/state
//! update, and maintainer notification. Shared by the commit leader
//! (`commit`) and peer-frame catch-up (`catch_up`).

use super::{DbShared, FrameOp};
use crate::codec::frame::OpKind;
use crate::maintainer::Maintainer;
use crate::state::{SYSTEM_TABLE_ID, ValueRef};

impl DbShared {
    /// Notify the index maintainer and any custom maintainers for
    /// `table` about one applied op (pre-image captured in `fop`).
    /// Maintainers must not call back into the database synchronously.
    /// Every callback is panic-isolated (DB-1): a panicking
    /// maintainer/extractor is skipped for this op and apply
    /// continues, so a callback panic can never unwind past the
    /// commit leader leaving the tenure and flock wedged. The
    /// skipped maintainer resyncs at its next rebuild.
    pub(crate) fn notify(&self, inner: &super::DbInner, table: &str, fop: &FrameOp) {
        let key = fop.op.key.as_slice();
        match fop.op.kind {
            OpKind::Put => {
                if let Some(new) = &fop.op.value {
                    Self::call_guarded(|| {
                        inner
                            .index_maintainer
                            .on_put(table, key, fop.old.as_deref(), new);
                    });
                    Self::call_guarded(|| {
                        inner
                            .fts_maintainer
                            .on_put(table, key, fop.old.as_deref(), new);
                    });
                    Self::call_guarded(|| {
                        inner
                            .vector_maintainer
                            .on_put(table, key, fop.old.as_deref(), new);
                    });
                    for (name, maintainer) in &inner.maintainers {
                        if name == table {
                            Self::call_guarded(|| {
                                maintainer.on_put(table, key, fop.old.as_deref(), new);
                            });
                        }
                    }
                }
            }
            OpKind::Delete => {
                if let Some(old) = &fop.old {
                    Self::call_guarded(|| {
                        inner.index_maintainer.on_delete(table, key, old);
                    });
                    Self::call_guarded(|| {
                        inner.fts_maintainer.on_delete(table, key, old);
                    });
                    Self::call_guarded(|| {
                        inner.vector_maintainer.on_delete(table, key, old);
                    });
                    for (name, maintainer) in &inner.maintainers {
                        if name == table {
                            Self::call_guarded(|| {
                                maintainer.on_delete(table, key, old);
                            });
                        }
                    }
                }
            }
            OpKind::DeletePrefix => {
                Self::call_guarded(|| {
                    inner
                        .index_maintainer
                        .on_delete_prefix(table, key, &fop.removed);
                });
                Self::call_guarded(|| {
                    inner
                        .fts_maintainer
                        .on_delete_prefix(table, key, &fop.removed);
                });
                Self::call_guarded(|| {
                    inner
                        .vector_maintainer
                        .on_delete_prefix(table, key, &fop.removed);
                });
                for (name, maintainer) in &inner.maintainers {
                    if name == table {
                        Self::call_guarded(|| {
                            maintainer.on_delete_prefix(table, key, &fop.removed);
                        });
                    }
                }
            }
        }
    }
}

/// Invalidate the value cache for one replaced ref. Both ref
/// kinds are invalidated (T1I): inline-origin values can be
/// cache-admitted through point-index locator reads even though
/// their ordered-map refs are inline.
fn invalidate_ref(shared: &DbShared, value_ref: &ValueRef) {
    let key = match value_ref {
        ValueRef::File {
            segment,
            offset,
            len,
            ..
        } => (*segment, *offset, *len),
        ValueRef::Inline {
            bytes,
            segment,
            offset,
            ..
        } => (*segment, *offset, bytes.len() as u64),
    };
    shared.cache.invalidate(&key);
}

/// Apply one owned op to state (maintainer notification, index
/// update, cache invalidation from the replaced refs). Caller
/// holds the state write lock. Notification runs before the op
/// is consumed (maintainers observe the same values as before);
/// the observed-table gate still skips name resolution entirely
/// for plain KV tables. The point index is maintained inline;
/// frame-granular callers use [`apply_one_owned_deferred`].
pub(crate) fn apply_one_owned(
    shared: &DbShared,
    inner: &mut super::DbInner,
    fop: FrameOp,
    loc: crate::codec::frame::OpLoc,
    seg_idx: usize,
    frame_offset: u64,
    frame_len: u64,
) {
    apply_one_owned_inner(shared, inner, fop, loc, seg_idx, frame_offset, frame_len, true);
}

/// Like [`apply_one_owned`] but defers point-index maintenance
/// to a [`crate::state::State::apply_index_plan`] replay after
/// the frame (two-phase frame apply; see the `point_index`
/// field doc in `state`).
pub(crate) fn apply_one_owned_deferred(
    shared: &DbShared,
    inner: &mut super::DbInner,
    fop: FrameOp,
    loc: crate::codec::frame::OpLoc,
    seg_idx: usize,
    frame_offset: u64,
    frame_len: u64,
) {
    apply_one_owned_inner(shared, inner, fop, loc, seg_idx, frame_offset, frame_len, false);
}

fn apply_one_owned_inner(
    shared: &DbShared,
    inner: &mut super::DbInner,
    fop: FrameOp,
    loc: crate::codec::frame::OpLoc,
    seg_idx: usize,
    frame_offset: u64,
    frame_len: u64,
    maintain_index: bool,
) {
    let table_id = fop.op.table_id;
    // Fast path: with no maintainers registered anywhere, skip both
    // set probes per op (bulk apply is per-op sensitive).
    let any_observed = !inner.observed_tables.is_empty() || !inner.observed_names.is_empty();
    let mut observed =
        any_observed && table_id != SYSTEM_TABLE_ID && inner.observed_tables.contains(&table_id);
    if !observed
        && table_id != SYSTEM_TABLE_ID
        && !inner.observed_names.is_empty()
        && let Some(name) = inner.state.table_name(table_id)
        && inner.observed_names.contains(name)
    {
        inner.observed_tables.insert(table_id);
        observed = true;
    }
    if observed && let Some(name) = inner.state.table_name(table_id).map(str::to_string) {
        shared.notify(inner, &name, &fop);
    }
    let outcome = if maintain_index {
        inner.state.apply_op_owned(
            fop.op,
            &loc,
            seg_idx,
            frame_offset,
            frame_len,
            shared.options.inline_max,
        )
    } else {
        inner.state.apply_op_owned_deferred(
            fop.op,
            &loc,
            seg_idx,
            frame_offset,
            frame_len,
            shared.options.inline_max,
        )
    };
    if let Some(old) = &outcome.replaced {
        invalidate_ref(shared, old);
    }
    for old in &outcome.replaced_prefix {
        invalidate_ref(shared, old);
    }
}
