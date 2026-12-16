//! Write path: transaction closures encode frames into the current
//! commit generation (see `commit` for group-commit leader duties).
//!
//! The first writer of a generation (the generator) takes the writer
//! gate and the exclusive `LOCK` file lock, then runs its closure
//! against the caught-up state. Followers wait until the generator
//! holds the file lock, then run their closures against the latest
//! state plus the visible overlay of queued frames — while the file
//! lock is held, no peer process can commit, so read-modify-write is
//! safe across processes. The generator leads the commit loop
//! (write + sync + apply) sharing one sync across the generation.

use std::collections::BTreeMap;
use std::sync::mpsc;

use super::commit::{abort_if_generator, run_leader, take_current};
use super::tx::Tx;
use super::{Db, DbShared, FrameOp, GroupInner, PreparedFrame, validate_table_name};
use crate::codec::frame::Op;
use crate::codec::varint::encoded_len;
use crate::error::{Error, Result};
use crate::maintainer::{Maintainer, TableDef};
use crate::state::SYSTEM_TABLE_ID;

fn frame_estimate(ops: &[FrameOp]) -> usize {
    let mut est = 12 + 8 + encoded_len(ops.len() as u64);
    for fop in ops {
        let op = &fop.op;
        est += 1 + encoded_len(op.table_id) + encoded_len(op.key.len() as u64) + op.key.len();
        if let Some(value) = &op.value {
            est += encoded_len(value.len() as u64) + value.len();
        }
    }
    est
}

/// Materialize one transaction's writes into the group overlay
/// (generation-stamped) so follower closures in the same generation
/// see them. With a live own index, values are cloned from
/// `pending_ops` by index; without one (put-only closure that
/// never materialized), the ops themselves are the source.
fn merge_own_overlay(
    overlay: &mut super::OverlayMap,
    generation: u64,
    own_overlay: &super::tx::OwnOverlayMap,
    overlay_live: bool,
    pending_ops: &[FrameOp],
) {
    use crate::codec::frame::OpKind;
    if overlay_live {
        for (tid, entries) in own_overlay {
            let group_entries = overlay.entry(*tid).or_default();
            for (key, (entry_gen, idx)) in entries {
                let value = idx.and_then(|i| pending_ops[i].op.value.clone());
                group_entries.insert(key.clone(), (*entry_gen, value));
            }
        }
        return;
    }
    for fop in pending_ops {
        let op = &fop.op;
        match op.kind {
            OpKind::Put => {
                overlay
                    .entry(op.table_id)
                    .or_default()
                    .insert(op.key.clone(), (generation, op.value.clone()));
            }
            OpKind::Delete => {
                overlay
                    .entry(op.table_id)
                    .or_default()
                    .insert(op.key.clone(), (generation, None));
            }
            OpKind::DeletePrefix => {
                let entries = overlay.entry(op.table_id).or_default();
                for (removed_key, _) in &fop.removed {
                    entries.insert(removed_key.clone(), (generation, None));
                }
            }
        }
    }
}

impl Db {
    /// Run a write transaction: `f` sees the latest state (after
    /// catch-up and queued generations) via [`Tx`]; on success its ops
    /// commit as one frame in a commit generation. The closure runs
    /// while this process holds the exclusive file lock (directly as
    /// generator, or under the in-process generator's lock as a queued
    /// follower), so read-modify-write is safe across processes. If `f`
    /// returns an error, nothing of this transaction is encoded. If the
    /// generation's write/sync fails, the error is returned here (and
    /// to every queued writer). Closures must not call back into the
    /// database.
    pub fn write<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Tx<'_>) -> Result<T>,
    {
        // E20: a read-only handle never enters a writer tenure
        // (registration paths special-case it in `define`); the
        // Tx-level guards are the second line for closures built
        // through other entry points.
        if self.shared.options.read_only {
            return Err(Error::Unsupported("read-only database handle".into()));
        }
        let shared = &self.shared;
        let (sender, receiver) = mpsc::channel::<std::result::Result<(), String>>();
        // Hard-watermark throttle: bounded sleep before encoding,
        // based on the currently applied state. Never fails a write.
        crate::compaction::throttle_if_needed(self);

        // Phase A: become the generator (writer gate + file lock) or
        // wait until the current generator holds the file lock.
        let mut gate_guard: Option<std::sync::MutexGuard<'_, ()>> = None;
        let mut group = shared.lock_group();
        // Phase A + follower wait as one restartable entry: the
        // tenure we entered under can end while we wait below
        // (the leader drains its queue and unlocks), and queueing
        // a frame outside any tenure would strand it — no future
        // leader is obliged to take it, and the next generator
        // would wait on it forever. So after the wait we recheck
        // that the tenure is still ours and restart Phase A if it
        // ended. The group lock is held continuously from the
        // recheck through queueing, so `end_generation` (which
        // needs the lock) cannot interleave.
        'phase_ab: loop {
            if group.generation_open {
                while !group.file_held {
                    group = shared
                        .gen_cond
                        .wait(group)
                        .unwrap_or_else(|e| e.into_inner());
                }
            } else {
                group.generation_open = true;
                drop(group);
                let guard = shared.lock_gate();
                if let Err(e) = shared.lock_file.lock() {
                    let mut g = shared.lock_group();
                    g.generation_open = false;
                    shared.gen_cond.notify_all();
                    drop(g);
                    drop(guard);
                    return Err(Error::Io(e));
                }
                let mut g = shared.lock_group();
                g.file_held = true;
                shared.gen_cond.notify_all();
                gate_guard = Some(guard);
                group = g;
            }

            // Follower wait for unmaterialized generations: when
            // the queued frames ahead of us skipped overlay
            // materialization (single-writer fast path), our
            // closure must not run until the leader has applied
            // them — otherwise we would read state missing their
            // writes. Waiting releases the group lock (condvar),
            // so the leader can apply.
            while group.unmaterialized_frames > 0 {
                group = shared
                    .gen_cond
                    .wait(group)
                    .unwrap_or_else(|e| e.into_inner());
                if !group.generation_open || !group.file_held {
                    break;
                }
            }
            if group.unmaterialized_frames == 0 && group.generation_open && group.file_held {
                break 'phase_ab;
            }
            if gate_guard.is_some() {
                // The generator's tenure ends only inside its own
                // leader loop (after Phase B), and queued frames
                // are drained before it ends, so neither wait above
                // can observe this state; break rather than
                // deadlock if a future change breaks that invariant.
                debug_assert!(false, "generator tenure ended during Phase B entry wait");
                break 'phase_ab;
            }
            // Tenure ended while waiting: restart Phase A under the
            // next generator (or become it), still holding `group`.
        }
        // Phase B: catch up + closure + queue, all under group→state
        // locks while the file lock is held for this process.
        let mut inner = shared.lock_state_write();
        macro_rules! abort {
            ($e:expr) => {{
                let taken = abort_if_generator(shared, &mut group, gate_guard.is_some());
                drop(inner);
                drop(group);
                if let Some(taken) = taken {
                    run_leader(self, taken);
                }
                drop(gate_guard);
                return Err($e);
            }};
        }
        if group.file_held && group.caught_up_in_flock {
            // Already synced with the on-disk log during this
            // file-lock tenure; no peer can have committed since.
        } else if group.file_held && shared.seq_matches_seen() {
            // The shared sequence still matches our applied state:
            // no peer commit or layout change landed since the
            // last sync, so the disk checks are a no-op.
            group.caught_up_in_flock = true;
        } else {
            // DB-1: a panic inside catch-up (e.g. a maintainer
            // rebuild callback during reload) becomes this write's
            // error through the abort path below, which ends the
            // tenure instead of unwinding past it wedged.
            let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                super::catch_up::catch_up_inner(shared, &mut inner, &mut group)
            }));
            match caught {
                Ok(Ok(())) => {}
                Ok(Err(e)) => abort!(e),
                Err(_) => abort!(Error::Codec("catch-up panicked during write".into())),
            }
        }
        if group.next_table_id < inner.state.next_table_id {
            group.next_table_id = inner.state.next_table_id;
        }
        let generation = group.generation;
        let (result, own_overlay, overlay_live, pending_ops, new_tables) = {
            let GroupInner {
                overlay,
                new_tables: group_new_tables,
                next_table_id,
                ..
            } = &mut *group;
            let mut tx = Tx {
                shared,
                state: &inner.state,
                observed_tables: &inner.observed_tables,
                observed_names: &inner.observed_names,
                group_overlay: overlay,
                group_new_tables,
                next_table_id,
                own_overlay: BTreeMap::new(),
                overlay_live: false,
                watched_cache: None,
                generation,
                table_cache: None,
                ops: Vec::new(),
                new_tables: Vec::new(),
                index_maintainer: inner.index_maintainer.clone(),
            };
            // DB-1: a panicking closure becomes this transaction's
            // error (nothing it staged is queued, including tables
            // it created) and flows through the abort path below,
            // which runs the leader for queued followers or ends
            // the tenure and releases the flock. Ids it allocated
            // before panicking simply become gaps.
            let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut tx)))
            {
                Ok(result) => result,
                Err(_) => Err(Error::Codec("write closure panicked".into())),
            };
            let Tx {
                own_overlay,
                overlay_live,
                ops,
                new_tables,
                ..
            } = tx;
            (result, own_overlay, overlay_live, ops, new_tables)
        };
        let value = match result {
            Ok(value) => value,
            Err(e) => abort!(e),
        };
        let (taken, encoded) = if pending_ops.is_empty() && new_tables.is_empty() {
            let taken = abort_if_generator(shared, &mut group, gate_guard.is_some());
            (taken, false)
        } else {
            let mut frame_ops: Vec<FrameOp> = new_tables
                .iter()
                .map(|(id, name)| FrameOp {
                    op: Op::put(
                        SYSTEM_TABLE_ID,
                        name.as_bytes().to_vec(),
                        id.to_le_bytes().to_vec(),
                    ),
                    old: None,
                    removed: Vec::new(),
                })
                .collect();
            // Overlay materialization decision (before pushing our
            // frame): with no other writer queued, no follower
            // closure can run before the leader applies this
            // generation (followers wait on `unmaterialized_frames`),
            // so cloning our writes into the group overlay would be
            // pure waste — the dominant cost in put-only bulk
            // transactions. With writers already queued ahead of
            // us, materialize so their closures (and ours, for
            // earlier frames) see the writes immediately.
            let overlay_done = if group.frames.is_empty() {
                group.unmaterialized_frames += 1;
                false
            } else {
                merge_own_overlay(
                    &mut group.overlay,
                    generation,
                    &own_overlay,
                    overlay_live,
                    &pending_ops,
                );
                true
            };
            frame_ops.extend(pending_ops);
            let est = frame_estimate(&frame_ops);
            group.frames.push(PreparedFrame {
                start: 0,
                len: 0,
                txid: 0,
                generation,
                est,
                ops: frame_ops,
                locs: Vec::new(),
                seg_name: String::new(),
                frame_offset: 0,
                completed: Some(sender),
                overlay_done,
            });
            group.est_bytes += est;
            for (id, name) in new_tables {
                group.new_tables.push((id, name, generation));
            }
            let taken = if gate_guard.is_some() && !group.leader_active {
                group.leader_active = true;
                Some(take_current(&mut group))
            } else {
                None
            };
            (taken, true)
        };
        drop(inner);
        drop(group);
        if let Some(taken) = taken {
            run_leader(self, taken);
        }
        drop(gate_guard);
        if !encoded {
            return Ok(value);
        }
        match receiver.recv() {
            Ok(Ok(())) => {
                // Commit-time maintenance (soft compaction / periodic
                // snapshot). The commit has landed, so a maintenance
                // failure never fails this write — including a panic
                // in a maintainer snapshot or IoHook callback (DB-1).
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = crate::compaction::maybe_maintain(self);
                }));
                Ok(value)
            }
            Ok(Err(message)) => Err(Error::Codec(format!("group commit failed: {message}"))),
            Err(_) => Err(Error::Codec("group commit leader disappeared".into())),
        }
    }

    /// Register a table definition: creates the table in `__tables` if
    /// new, installs its secondary indexes, and rebuilds them from the
    /// current values. Re-defining replaces the index set.
    pub fn define(&self, def: TableDef) -> Result<()> {
        validate_table_name(&def.name)?;
        let name = def.name.clone();
        if self.shared.options.read_only {
            // E20: registration on a read-only handle never
            // creates the table (and must not take the writer
            // tenure just to resolve an existing one).
            self.shared.catch_up()?;
            let exists = {
                let inner = self.shared.lock_state_read();
                inner.state.table_id(&name).is_some()
            };
            if !exists {
                return Err(Error::Unsupported(format!(
                    "read-only handle cannot create table {name}"
                )));
            }
        } else {
            self.write(|tx| tx.ensure_table(&name).map(|_| ()))?;
        }
        let shared = &self.shared;
        let mut group = shared.lock_group();
        let mut inner = shared.lock_state_write();
        super::catch_up::catch_up_inner(shared, &mut inner, &mut group)?;
        inner
            .index_maintainer
            .register_table(&def.name, &def.indexes);
        inner
            .fts_maintainer
            .register_table(&def.name, def.fts.as_ref());
        inner
            .vector_maintainer
            .register_table(&def.name, def.vector.as_ref());
        // Built-in maintainer snapshots: restore from the loaded
        // snapshot's blobs (exact only at the load-time head, with
        // post-snapshot tail ops delivered after); otherwise rebuild.
        let at_restore_head = inner.maintainer_restore_head == Some(inner.state.last_txid);
        let mut fts_restored = false;
        let mut vector_restored = false;
        if at_restore_head {
            if let Some(blob) =
                DbShared::take_pending(&mut inner, &def.name, crate::snapshot::FTS_BLOB_ORDINAL)
                && inner.fts_maintainer.restore(&def.name, &blob)
            {
                fts_restored = true;
            }
            if let Some(blob) =
                DbShared::take_pending(&mut inner, &def.name, crate::snapshot::VECTOR_BLOB_ORDINAL)
                && inner.vector_maintainer.restore(&def.name, &blob)
            {
                vector_restored = true;
            }
        } else {
            DbShared::discard_pending(&mut inner, &def.name, crate::snapshot::FTS_BLOB_ORDINAL);
            DbShared::discard_pending(&mut inner, &def.name, crate::snapshot::VECTOR_BLOB_ORDINAL);
        }
        if fts_restored {
            DbShared::deliver_tail_ops(
                &inner,
                &def.name,
                inner.fts_maintainer.as_ref() as &dyn Maintainer,
            );
        }
        if vector_restored {
            DbShared::deliver_tail_ops(
                &inner,
                &def.name,
                inner.vector_maintainer.as_ref() as &dyn Maintainer,
            );
        }
        // Entries are only materialized when something actually
        // rebuilds from them (secondary indexes always rebuild;
        // restored FTS/vector maintainers do not need the scan).
        let needs_entries = !def.indexes.is_empty() || !fts_restored || !vector_restored;
        if needs_entries && let Some(tid) = inner.state.table_id(&def.name) {
            let entries = shared.table_entries(&inner.state, tid)?;
            // DB-1: rebuilds run user extractors; isolate panics so
            // define cannot unwind with locks held mid-registration.
            if !def.indexes.is_empty() {
                let maintainer = inner.index_maintainer.clone();
                let name = def.name.clone();
                let iter = Box::new(entries.clone().into_iter());
                DbShared::call_guarded(move || maintainer.rebuild(&name, iter));
            }
            if !fts_restored {
                let maintainer = inner.fts_maintainer.clone();
                let name = def.name.clone();
                let iter = Box::new(entries.clone().into_iter());
                DbShared::call_guarded(move || maintainer.rebuild(&name, iter));
            }
            if !vector_restored {
                let maintainer = inner.vector_maintainer.clone();
                let name = def.name.clone();
                let iter = Box::new(entries.into_iter());
                DbShared::call_guarded(move || maintainer.rebuild(&name, iter));
            }
        }
        inner.table_defs.insert(name.clone(), def);
        DbShared::refresh_observed(&mut inner, &name);
        Ok(())
    }

    /// Register a custom maintainer for `table`; it is rebuilt from the
    /// table's current values immediately, then notified on every
    /// applied put/delete (own commits and caught-up frames).
    pub fn add_maintainer(
        &self,
        table: &str,
        maintainer: std::sync::Arc<dyn Maintainer>,
    ) -> Result<()> {
        validate_table_name(table)?;
        let shared = &self.shared;
        let mut group = shared.lock_group();
        let mut inner = shared.lock_state_write();
        super::catch_up::catch_up_inner(shared, &mut inner, &mut group)?;
        let ordinal = DbShared::maintainer_ordinal(&inner, table);
        // Snapshot hooks: a blob from the loaded snapshot restores
        // the maintainer (exact only while the state head is still
        // the load-time head, with post-snapshot tail ops delivered
        // after it); otherwise rebuild from current values.
        let at_restore_head = inner.maintainer_restore_head == Some(inner.state.last_txid);
        let restored = at_restore_head
            && DbShared::try_restore_maintainer(&mut inner, table, ordinal, maintainer.as_ref());
        if restored {
            DbShared::deliver_tail_ops(&inner, table, maintainer.as_ref());
        } else {
            if !at_restore_head {
                DbShared::discard_pending(&mut inner, table, ordinal);
            }
            let entries = match inner.state.table_id(table) {
                Some(tid) => shared.table_entries(&inner.state, tid)?,
                None => Vec::new(),
            };
            // DB-1: isolate rebuild callback panics (see define).
            let entries = Box::new(entries.into_iter());
            let rebuild_target = maintainer.clone();
            DbShared::call_guarded(move || rebuild_target.rebuild(table, entries));
        }
        inner.maintainers.push((table.to_string(), maintainer));
        DbShared::refresh_observed(&mut inner, table);
        Ok(())
    }

    /// Store one raw value (creating the table on first write).
    pub fn put(&self, table: &str, key: &[u8], value: &[u8]) -> Result<()> {
        self.write(|tx| tx.put(table, key, value))
    }

    /// Delete one key; returns whether it existed.
    pub fn delete(&self, table: &str, key: &[u8]) -> Result<bool> {
        self.write(|tx| tx.delete(table, key))
    }

    /// Delete every key with `prefix`; returns the count removed.
    pub fn delete_prefix(&self, table: &str, prefix: &[u8]) -> Result<u64> {
        self.write(|tx| tx.delete_prefix(table, prefix))
    }
}
