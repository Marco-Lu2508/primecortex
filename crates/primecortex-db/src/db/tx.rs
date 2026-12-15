//! Transaction closure handle: reads see own writes, queued
//! generations, then applied state.

use std::collections::{BTreeMap, BTreeSet};

use super::{DbShared, FrameOp, OverlayMap, validate_table_name};
use crate::codec::frame::Op;
use crate::error::Result;
use crate::state::State;

/// Transaction handle passed to `Db::write` closures. Reads see this
/// transaction's own writes, queued generations ahead of it, and the
/// latest applied state, in that order.
pub struct Tx<'a> {
    pub(crate) shared: &'a DbShared,
    pub(crate) state: &'a State,
    pub(crate) group_overlay: &'a OverlayMap,
    pub(crate) group_new_tables: &'a [(u64, String, u64)],
    pub(crate) next_table_id: &'a mut u64,
    pub(crate) own_overlay: BTreeMap<(u64, Vec<u8>), Option<Vec<u8>>>,
    pub(crate) ops: Vec<FrameOp>,
    pub(crate) new_tables: Vec<(u64, String)>,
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
            for (key, _) in map
                .range(prefix.to_vec()..)
                .take_while(|(k, _)| k.starts_with(prefix))
            {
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
