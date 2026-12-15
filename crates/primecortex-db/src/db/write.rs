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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;

use super::commit::{abort_if_generator, run_leader, take_current};
use super::{validate_table_name, Db, DbShared, FrameOp, GroupInner, PreparedFrame};
use crate::codec::frame::Op;
use crate::codec::varint::encoded_len;
use crate::error::{Error, Result};
use crate::maintainer::{Maintainer, TableDef};
use crate::state::{State, SYSTEM_TABLE_ID};

/// Transaction handle passed to `Db::write` closures. Reads see this
/// transaction's own writes, queued generations ahead of it, and the
/// latest applied state, in that order.
pub struct Tx<'a> {
    shared: &'a DbShared,
    state: &'a State,
    group_overlay: &'a BTreeMap<(u64, Vec<u8>), (u64, Option<Vec<u8>>)>,
    group_new_tables: &'a [(u64, String, u64)],
    next_table_id: &'a mut u64,
    own_overlay: BTreeMap<(u64, Vec<u8>), Option<Vec<u8>>>,
    ops: Vec<FrameOp>,
    new_tables: Vec<(u64, String)>,
}

impl<'a> Tx<'a> {
    fn resolve(&self, table: &str) -> Option<u64> {
        if let Some((id, _)) = self.new_tables.iter().find(|(_, n)| n == table) {
            return Some(*id);
        }
        if let Some((id, _, _)) = self.group_new_tables.iter().find(|(_, n, _)| n == table) {
            return Some(*id);
        }
        self.state.table_id(table)
    }

    /// Table id for `table`, if known or created by this transaction.
    #[must_use]
    pub fn table_id(&self, table: &str) -> Option<u64> {
        self.resolve(table)
    }

    /// Resolve or create `table`; a created table is registered in the
    /// same frame (`__tables` put) as its first write.
    pub fn ensure_table(&mut self, table: &str) -> Result<u64> {
        validate_table_name(table)?;
        if let Some(id) = self.resolve(table) {
            return Ok(id);
        }
        let id = *self.next_table_id;
        *self.next_table_id += 1;
        self.new_tables.push((id, table.to_string()));
        Ok(id)
    }

    fn visible(&self, table_id: u64, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(value) = self.own_overlay.get(&(table_id, key.to_vec())) {
            return Ok(value.clone());
        }
        if let Some((_, value)) = self.group_overlay.get(&(table_id, key.to_vec())) {
            return Ok(value.clone());
        }
        self.shared.materialize(self.state, table_id, key)
    }

    /// Fetch the visible value for `(table, key)`.
    pub fn get(&self, table: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(tid) = self.resolve(table) else {
            return Ok(None);
        };
        self.visible(tid, key)
    }

    /// Insert or replace a value (creating the table on first write).
    pub fn put(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<()> {
        let tid = self.ensure_table(table)?;
        let old = self.visible(tid, key)?;
        self.own_overlay
            .insert((tid, key.to_vec()), Some(value.to_vec()));
        self.ops.push(FrameOp {
            op: Op::put(tid, key.to_vec(), value.to_vec()),
            old,
            removed: Vec::new(),
        });
        Ok(())
    }

    /// JSON-encode and store a value (creating the table on first write).
    pub fn put_json<T: serde::Serialize>(
        &mut self,
        table: &str,
        key: &[u8],
        value: &T,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.put(table, key, &bytes)
    }

    /// Fetch and JSON-decode a value.
    pub fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        table: &str,
        key: &[u8],
    ) -> Result<Option<T>> {
        match self.get(table, key)? {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Delete one key; returns whether a visible value existed.
    pub fn delete(&mut self, table: &str, key: &[u8]) -> Result<bool> {
        let Some(tid) = self.resolve(table) else {
            return Ok(false);
        };
        let old = self.visible(tid, key)?;
        let existed = old.is_some();
        self.own_overlay.insert((tid, key.to_vec()), None);
        if existed {
            self.ops.push(FrameOp {
                op: Op::delete(tid, key.to_vec()),
                old,
                removed: Vec::new(),
            });
        }
        Ok(existed)
    }

    /// Delete every visible key with `prefix`; returns the count removed.
    pub fn delete_prefix(&mut self, table: &str, prefix: &[u8]) -> Result<u64> {
        let Some(tid) = self.resolve(table) else {
            return Ok(0);
        };
        let mut candidates: BTreeSet<Vec<u8>> = BTreeSet::new();
        if let Some(map) = self.state.data.get(&tid) {
            for (key, _) in map.range(prefix.to_vec()..).take_while(|(k, _)| k.starts_with(prefix)) {
                candidates.insert(key.clone());
            }
        }
        for ((owner, key), (_, value)) in self.group_overlay.iter() {
            if *owner == tid && value.is_some() && key.starts_with(prefix) {
                candidates.insert(key.clone());
            }
        }
        for ((owner, key), value) in self.own_overlay.iter() {
            if *owner == tid && value.is_some() && key.starts_with(prefix) {
                candidates.insert(key.clone());
            }
        }
        let mut removed: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for key in &candidates {
            if let Some(value) = self.visible(tid, key)? {
                removed.push((key.clone(), value));
            }
        }
        for (key, _) in &removed {
            self.own_overlay.insert((tid, key.clone()), None);
        }
        let count = removed.len() as u64;
        if count > 0 {
            self.ops.push(FrameOp {
                op: Op::delete_prefix(tid, prefix.to_vec()),
                old: None,
                removed,
            });
        }
        Ok(count)
    }
}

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
        let shared = &self.shared;
        let (sender, receiver) =
            mpsc::channel::<std::result::Result<(), String>>();

        // Phase A: become the generator (writer gate + file lock) or
        // wait until the current generator holds the file lock.
        let mut gate_guard: Option<std::sync::MutexGuard<'_, ()>> = None;
        let mut group = shared.lock_group();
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

        // Phase B: catch up + closure + queue, all under group→state
        // locks while the file lock is held for this process.
        let mut inner = shared.lock_state_write();
        macro_rules! abort {
            ($e:expr) => {{
                let taken =
                    abort_if_generator(shared, &mut group, gate_guard.is_some());
                drop(inner);
                drop(group);
                if let Some(taken) = taken {
                    run_leader(self, taken);
                }
                drop(gate_guard);
                return Err($e);
            }};
        }
        if let Err(e) = super::catch_up::catch_up_inner(shared, &mut inner, &mut group) {
            abort!(e)
        }
        if group.next_table_id < inner.state.next_table_id {
            group.next_table_id = inner.state.next_table_id;
        }
        let generation = group.generation;
        let (result, own_overlay, pending_ops, new_tables) = {
            let GroupInner {
                overlay,
                new_tables: group_new_tables,
                next_table_id,
                ..
            } = &mut *group;
            let mut tx = Tx {
                shared,
                state: &inner.state,
                group_overlay: overlay,
                group_new_tables,
                next_table_id,
                own_overlay: BTreeMap::new(),
                ops: Vec::new(),
                new_tables: Vec::new(),
            };
            let result = f(&mut tx);
            let Tx {
                own_overlay,
                ops,
                new_tables,
                ..
            } = tx;
            (result, own_overlay, ops, new_tables)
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
            });
            group.est_bytes += est;
            for (key, value) in own_overlay {
                group.overlay.insert(key, (generation, value));
            }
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
            Ok(Ok(())) => Ok(value),
            Ok(Err(message)) => Err(Error::Codec(format!(
                "group commit failed: {message}"
            ))),
            Err(_) => Err(Error::Codec(
                "group commit leader disappeared".into(),
            )),
        }
    }

    /// Register a table definition: creates the table in `__tables` if
    /// new, installs its secondary indexes, and rebuilds them from the
    /// current values. Re-defining replaces the index set.
    pub fn define(&self, def: TableDef) -> Result<()> {
        validate_table_name(&def.name)?;
        let name = def.name.clone();
        self.write(|tx| tx.ensure_table(&name).map(|_| ()))?;
        let shared = &self.shared;
        let mut group = shared.lock_group();
        let mut inner = shared.lock_state_write();
        super::catch_up::catch_up_inner(shared, &mut inner, &mut group)?;
        inner.index_maintainer.register_table(&def.name, &def.indexes);
        if let Some(tid) = inner.state.table_id(&def.name) {
            let entries = shared.table_entries(&inner.state, tid)?;
            inner
                .index_maintainer
                .rebuild(&def.name, Box::new(entries.into_iter()));
        }
        inner.table_defs.insert(def.name.clone(), def);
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
        let entries = match inner.state.table_id(table) {
            Some(tid) => shared.table_entries(&inner.state, tid)?,
            None => Vec::new(),
        };
        maintainer.rebuild(table, Box::new(entries.into_iter()));
        inner.maintainers.push((table.to_string(), maintainer));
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

