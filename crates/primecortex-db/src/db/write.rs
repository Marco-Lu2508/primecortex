//! Write path: transaction closures encode frames into the current
//! commit generation (see `commit` for group-commit leader duties).
//!
//! A writer runs its closure under the state write lock against the
//! latest applied state plus the visible overlay of queued generations,
//! appends its encoded frame contiguously, then either becomes leader
//! (writing + syncing + applying the generation immediately — no delay
//! for a lone writer) or waits on its completion channel while the
//! leader commits the generation it belongs to.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::mpsc;

use super::commit::{run_leader, take_current, Taken, GROUP_MAX_BYTES};
use super::{validate_table_name, Db, DbShared, FrameOp, GroupInner};
use crate::codec::frame::{encode_frame_into, Op};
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

    /// Table id for `table` (public helper for read-modify-write code).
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

fn take_if_leader(group: &mut GroupInner) -> Option<Taken> {
    if !group.leader_active && !group.buf.is_empty() {
        group.leader_active = true;
        Some(take_current(group))
    } else {
        None
    }
}

impl Db {
    /// Run a write transaction: `f` sees the latest state (after
    /// catch-up and queued generations) via [`Tx`]; on success its ops
    /// commit as one frame in a commit generation. Read-modify-write is
    /// safe across processes because the frame is written under the
    /// exclusive file lock against the caught-up state. If `f` returns
    /// an error, nothing is encoded. If the generation's write/sync
    /// fails, the error is returned here (and to every queued writer).
    pub fn write<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Tx<'_>) -> Result<T>,
    {
        let shared = &self.shared;
        let (sender, receiver) =
            mpsc::channel::<std::result::Result<(), String>>();
        let (value, taken) = {
            let mut inner = shared.lock_state_write();
            let mut group = shared.lock_group();
            super::catch_up::catch_up_inner(shared, &mut inner, &mut group)?;
            if group.next_txid <= inner.state.last_txid {
                group.next_txid = inner.state.last_txid + 1;
            }
            if group.next_table_id < inner.state.next_table_id {
                group.next_table_id = inner.state.next_table_id;
            }
            let txid = group.next_txid;
            // Split-borrow the group for the Tx; take the pieces back
            // after the closure drops the Tx.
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
            let value = result?;
            if pending_ops.is_empty() && new_tables.is_empty() {
                (value, None)
            } else {
                // A full buffer is handed to the leader first; this
                // frame then starts the next generation.
                let mut taken = if !group.leader_active
                    && group.buf.len() >= GROUP_MAX_BYTES
                {
                    take_if_leader(&mut group)
                } else {
                    None
                };
                let generation = group.generation;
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
                let ops_only: Vec<Op> = frame_ops.iter().map(|f| f.op.clone()).collect();
                let start = group.buf.len();
                let locs = {
                    let GroupInner { buf, scratch, .. } = &mut *group;
                    encode_frame_into(buf, scratch, txid, &ops_only)?
                };
                group.next_txid += 1;
                let len = group.buf.len() - start;
                group.frames.push(super::PreparedFrame {
                    start,
                    len,
                    txid,
                    generation,
                    ops: frame_ops,
                    locs,
                    seg_name: String::new(),
                    frame_offset: 0,
                    completed: Some(sender),
                });
                for (key, value) in own_overlay {
                    group.overlay.insert(key, (generation, value));
                }
                for (id, name) in new_tables {
                    group.new_tables.push((id, name, generation));
                }
                if taken.is_none() {
                    taken = take_if_leader(&mut group);
                }
                (value, taken)
            }
        };
        if let Some(taken) = taken {
            run_leader(self, taken);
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
        let mut inner = shared.lock_state_write();
        let mut group = shared.lock_group();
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
        maintainer: std::sync::Arc<dyn crate::maintainer::Maintainer>,
    ) -> Result<()> {
        validate_table_name(table)?;
        let shared = &self.shared;
        let mut inner = shared.lock_state_write();
        let mut group = shared.lock_group();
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

