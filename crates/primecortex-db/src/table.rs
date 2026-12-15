//! Typed layer: [`Table<V>`] stores JSON values under raw byte keys via
//! a self-describing codec (`serde_json`), so stored types may contain
//! `serde_json::Value` and untagged enums. Composite keys are built with
//! [`crate::key::Key`].

use std::marker::PhantomData;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::Db;
use crate::db::validate_table_name;
use crate::error::Result;

/// A typed JSON table over CortexDB raw byte storage.
#[derive(Clone)]
pub struct Table<V> {
    db: Db,
    name: String,
    marker: PhantomData<fn() -> V>,
}

impl<V: Serialize + DeserializeOwned> Table<V> {
    /// Open (creating if needed) a typed table on `db`. Ensures the
    /// table row exists without touching any registered definition:
    /// secondary indexes/FTS/vector registered via [`crate::Db::define`]
    /// for this table stay installed (DB-9).
    pub fn new(db: Db, name: impl Into<String>) -> Result<Self> {
        let name = name.into();
        validate_table_name(&name)?;
        db.write(|tx| tx.ensure_table(&name).map(|_| ()))?;
        Ok(Self {
            db,
            name,
            marker: PhantomData,
        })
    }

    /// Table name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Store `value` JSON-encoded under `key`.
    pub fn put(&self, key: &[u8], value: &V) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        self.db.put(&self.name, key, &bytes)
    }

    /// Fetch and decode the value at `key`, if present.
    pub fn get(&self, key: &[u8]) -> Result<Option<V>> {
        match self.db.get(&self.name, key)? {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            None => Ok(None),
        }
    }

    /// Delete `key`; returns whether it existed.
    pub fn delete(&self, key: &[u8]) -> Result<bool> {
        self.db.delete(&self.name, key)
    }

    /// Delete every key with `prefix`; returns the count removed.
    pub fn delete_prefix(&self, prefix: &[u8]) -> Result<u64> {
        self.db.delete_prefix(&self.name, prefix)
    }

    /// All `(key, value)` pairs with `prefix`, in key order.
    pub fn scan_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, V)>> {
        let rows = self.db.scan_prefix(&self.name, prefix)?;
        let mut out = Vec::with_capacity(rows.len());
        for (key, bytes) in rows {
            out.push((key, serde_json::from_slice(&bytes)?));
        }
        Ok(out)
    }

    /// Number of keys with `prefix`.
    pub fn count_prefix(&self, prefix: &[u8]) -> Result<usize> {
        self.db.count_prefix(&self.name, prefix)
    }
}
