//! Full-text search maintainer: tokenizer with diacritic folding and
//! CJK bigrams, an inverted index with tombstoned postings, and BM25
//! (OR/AND) top-k queries. Attached to a table via
//! [`crate::TableDef::with_fts`]; query through
//! `Db::search_text` / `ReadView::search_text`.

pub mod fold;
pub mod index;
pub mod query;
pub mod snapshot;
pub mod tokenize;

pub use query::{FtsMode, MAX_TERM_PREFIX_EXPANSIONS};
pub use tokenize::tokenize;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::maintainer::Maintainer;
use index::FtsTable;

/// Extractor producing the searchable text for one stored value.
pub type FtsExtractFn = Arc<dyn Fn(&[u8]) -> String + Send + Sync>;

/// Full-text definition for one table: which text to index.
#[derive(Clone)]
pub struct FtsDef {
    /// Text extractor applied to each stored value.
    pub extract: FtsExtractFn,
}

impl FtsDef {
    /// Define full-text indexing with a text extractor.
    pub fn new(extract: impl Fn(&[u8]) -> String + Send + Sync + 'static) -> Self {
        Self {
            extract: Arc::new(extract),
        }
    }
}

/// Multi-table full-text maintainer, notified on every applied
/// put/delete through the [`Maintainer`] trait.
pub struct FtsMaintainer {
    pub(crate) tables: Mutex<HashMap<String, FtsTable>>,
}

impl Default for FtsMaintainer {
    fn default() -> Self {
        Self::new()
    }
}

impl FtsMaintainer {
    /// Create an empty maintainer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tables: Mutex::new(HashMap::new()),
        }
    }

    /// Register (or, with `None`, unregister) the FTS definition for
    /// `table`, dropping any current index data for it.
    pub fn register_table(&self, table: &str, def: Option<&FtsDef>) {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        match def {
            Some(def) => {
                tables.insert(table.to_string(), FtsTable::new(def.extract.clone()));
            }
            None => {
                tables.remove(table);
            }
        }
    }

    /// Whether `table` has an FTS definition registered.
    #[must_use]
    pub fn is_registered(&self, table: &str) -> bool {
        self.tables
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(table)
    }

    /// Approximate total resident bytes of all registered indexes.
    #[must_use]
    pub fn memory_bytes(&self) -> u64 {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables.values().map(FtsTable::memory_bytes).sum()
    }

    /// Total live documents across registered tables.
    #[must_use]
    pub fn live_docs(&self) -> u64 {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables.values().map(FtsTable::live_docs).sum()
    }

    /// Snapshot blobs for every registered table, sorted by table
    /// name (for the DB snapshot writer).
    #[must_use]
    pub(crate) fn snapshot_all(&self) -> Vec<(String, Vec<u8>)> {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<(String, Vec<u8>)> = tables
            .iter()
            .map(|(name, table)| (name.clone(), table.snapshot_bytes()))
            .collect();
        out.sort();
        out
    }
}

impl Maintainer for FtsMaintainer {
    fn on_put(&self, table: &str, key: &[u8], old: Option<&[u8]>, new: &[u8]) {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = tables.get_mut(table) {
            index.apply_put(key, old, new);
        }
    }

    fn on_delete(&self, table: &str, key: &[u8], old: &[u8]) {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = tables.get_mut(table) {
            index.apply_delete(key, old);
        }
    }

    fn rebuild(&self, table: &str, iter: Box<dyn Iterator<Item = (Vec<u8>, Vec<u8>)> + Send>) {
        let entries: Vec<(Vec<u8>, Vec<u8>)> = iter.collect();
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = tables.get_mut(table) {
            index.rebuild(&entries);
        }
    }

    fn snapshot(&self, table: &str) -> Option<Vec<u8>> {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables.get(table).map(|index| index.snapshot_bytes())
    }

    fn restore(&self, table: &str, bytes: &[u8]) -> bool {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        match tables.get_mut(table) {
            Some(index) => index.restore_bytes(bytes),
            None => false,
        }
    }
}
