//! Secondary-index definitions and the maintainer trait.
//!
//! A [`Maintainer`] observes every applied put/delete (own commits and
//! frames caught up from other processes) and can be rebuilt from a full
//! table scan. The built-in [`IndexMaintainer`] implements secondary
//! indexes from [`IndexDef`] extractors; the `fts` and `vector`
//! modules implement full-text and vector maintainers against the
//! same trait.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use crate::fts::FtsDef;
use crate::vector::VectorDef;

/// Extractor producing every index key for one stored value.
pub type ExtractFn = Arc<dyn Fn(&[u8]) -> Vec<Vec<u8>> + Send + Sync>;

/// A secondary index over one table: `extract(value) -> index keys`,
/// stored as `(index_key, primary_key)` pairs.
#[derive(Clone)]
pub struct IndexDef {
    /// Index name, unique per table.
    pub name: String,
    /// Index-key extractor applied to each stored value.
    pub extract: ExtractFn,
}

impl IndexDef {
    /// Define an index with an extractor function.
    pub fn new(
        name: impl Into<String>,
        extract: impl Fn(&[u8]) -> Vec<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            extract: Arc::new(extract),
        }
    }
}

/// Schema for one table: name, secondary indexes, and optional
/// full-text / vector definitions. Registered at open via
/// `Db::define`; schema lives in code.
#[derive(Clone, Default)]
pub struct TableDef {
    /// Table name.
    pub name: String,
    /// Secondary indexes on this table.
    pub indexes: Vec<IndexDef>,
    /// Full-text (BM25) definition, if this table is text-searchable.
    pub fts: Option<FtsDef>,
    /// Vector (cosine) definition, if this table holds embeddings.
    pub vector: Option<VectorDef>,
}

impl TableDef {
    /// A table definition without indexes.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            indexes: Vec::new(),
            fts: None,
            vector: None,
        }
    }

    /// Attach a secondary index.
    #[must_use]
    pub fn with_index(mut self, index: IndexDef) -> Self {
        self.indexes.push(index);
        self
    }

    /// Attach full-text (BM25) search over extracted text.
    #[must_use]
    pub fn with_fts(mut self, fts: FtsDef) -> Self {
        self.fts = Some(fts);
        self
    }

    /// Attach brute-force cosine vector search.
    #[must_use]
    pub fn with_vector(mut self, vector: VectorDef) -> Self {
        self.vector = Some(vector);
        self
    }
}

/// Observer notified on every applied mutation. Implementations must be
/// safe to call from several threads (notifications are serialized by the
/// writer path, but `rebuild` may run under a read-side catch-up).
pub trait Maintainer: Send + Sync {
    /// A put was applied; `old` is the previous value, if any.
    fn on_put(&self, table: &str, key: &[u8], old: Option<&[u8]>, new: &[u8]);

    /// A delete was applied; `old` is the removed value.
    fn on_delete(&self, table: &str, key: &[u8], old: &[u8]);

    /// A prefix delete was applied; `removed` holds `(key, old_value)`
    /// pairs in key order. Default forwards to [`Self::on_delete`].
    fn on_delete_prefix(&self, table: &str, _prefix: &[u8], removed: &[(Vec<u8>, Vec<u8>)]) {
        for (key, old) in removed {
            self.on_delete(table, key, old);
        }
    }

    /// Rebuild this maintainer's structures for `table` from a full scan
    /// of `(key, value)` pairs. Called at registration and after a
    /// wholesale state reload.
    fn rebuild(&self, table: &str, iter: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + Send>);

    /// Serialize this maintainer's state for `table` into an index
    /// snapshot. Default `None`: the snapshot stores no maintainer
    /// blobs and loaders rebuild from values via [`Self::rebuild`].
    /// Called by the snapshot writer under the commit locks;
    /// implementations must not call back into the database.
    fn snapshot(&self, _table: &str) -> Option<Vec<u8>> {
        None
    }

    /// Restore state previously produced by [`Self::snapshot`] for
    /// `table`. Return `false` to decline (unknown/foreign blob): the
    /// loader then rebuilds from values via [`Self::rebuild`], exactly
    /// as it does when no blob is present.
    fn restore(&self, _table: &str, _bytes: &[u8]) -> bool {
        false
    }
}

/// Built-in secondary-index maintainer backing [`IndexDef`]s.
#[derive(Default)]
pub struct IndexMaintainer {
    inner: Mutex<IndexInner>,
}

/// `(table, index)` identity for index storage.
type IndexId = (String, String);
/// `(index_key, primary_key)` pairs for one index.
type IndexPairs = BTreeSet<(Vec<u8>, Vec<u8>)>;

#[derive(Default)]
struct IndexInner {
    // (table, index) -> extractor
    extractors: HashMap<IndexId, ExtractFn>,
    // (table, index) -> {(index_key, primary_key)}
    data: HashMap<IndexId, IndexPairs>,
}

impl IndexMaintainer {
    /// Create an empty maintainer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the extractor set for `table` and drop its current index
    /// data (a following `rebuild` repopulates it).
    pub fn register_table(&self, table: &str, indexes: &[IndexDef]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.extractors.retain(|(t, _), _| t != table);
        inner.data.retain(|(t, _), _| t != table);
        for index in indexes {
            inner
                .extractors
                .insert((table.into(), index.name.clone()), index.extract.clone());
            inner
                .data
                .insert((table.into(), index.name.clone()), BTreeSet::new());
        }
    }

    /// Index names registered for `table`.
    #[must_use]
    pub fn indexes_of(&self, table: &str) -> Vec<String> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .extractors
            .keys()
            .filter(|(t, _)| t == table)
            .map(|(_, name)| name.clone())
            .collect()
    }

    /// Extractor registered for one `(table, index)`, if any. Used by
    /// the write-transaction view so queued own writes can be matched
    /// against an index that the applied maintainer does not see yet.
    pub(crate) fn extractor(&self, table: &str, index: &str) -> Option<ExtractFn> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .extractors
            .get(&(table.to_string(), index.to_string()))
            .cloned()
    }

    /// Primary keys whose index key starts with `prefix`, ordered by
    /// `(index_key, primary_key)`.
    #[must_use]
    pub fn scan(&self, table: &str, index: &str, prefix: &[u8]) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let set = inner.data.get(&(table.into(), index.into()))?;
        let start = (prefix.to_vec(), Vec::new());
        Some(
            set.range(start..)
                .take_while(|(ikey, _)| ikey.starts_with(prefix))
                .cloned()
                .collect(),
        )
    }
}

impl Maintainer for IndexMaintainer {
    fn on_put(&self, table: &str, key: &[u8], old: Option<&[u8]>, new: &[u8]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let names: Vec<String> = inner
            .extractors
            .keys()
            .filter(|(t, _)| t == table)
            .map(|(_, n)| n.clone())
            .collect();
        for name in names {
            let id = (table.to_string(), name);
            let Some(extract) = inner.extractors.get(&id).cloned() else {
                continue;
            };
            let set = inner.data.entry(id).or_default();
            if let Some(old_value) = old {
                for ikey in extract(old_value) {
                    set.remove(&(ikey, key.to_vec()));
                }
            }
            for ikey in extract(new) {
                set.insert((ikey, key.to_vec()));
            }
        }
    }

    fn on_delete(&self, table: &str, key: &[u8], old: &[u8]) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let names: Vec<String> = inner
            .extractors
            .keys()
            .filter(|(t, _)| t == table)
            .map(|(_, n)| n.clone())
            .collect();
        for name in names {
            let id = (table.to_string(), name);
            let Some(extract) = inner.extractors.get(&id).cloned() else {
                continue;
            };
            if let Some(set) = inner.data.get_mut(&id) {
                for ikey in extract(old) {
                    set.remove(&(ikey, key.to_vec()));
                }
            }
        }
    }

    fn rebuild(&self, table: &str, iter: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + Send>) {
        let entries: Vec<(Vec<u8>, Vec<u8>)> = iter.collect();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let names: Vec<String> = inner
            .extractors
            .keys()
            .filter(|(t, _)| t == table)
            .map(|(_, n)| n.clone())
            .collect();
        for name in names {
            let id = (table.to_string(), name);
            let Some(extract) = inner.extractors.get(&id).cloned() else {
                continue;
            };
            let set = inner.data.entry(id).or_default();
            set.clear();
            for (key, value) in &entries {
                for ikey in extract(value) {
                    set.insert((ikey, key.clone()));
                }
            }
        }
    }
}
