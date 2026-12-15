//! Brute-force cosine vector-search maintainer: vectors are
//! normalized at insert, queries scan every live vector. Attached to
//! a table via [`crate::TableDef::with_vector`]; query through
//! `Db::search_vector` / `ReadView::search_vector`.

pub mod snapshot;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::fts::query::TopK;
use crate::maintainer::Maintainer;

/// Extractor producing the embedding for one stored value; `None`
/// means the value carries no vector (not indexed, not counted).
pub type VectorExtractFn = Arc<dyn Fn(&[u8]) -> Option<Vec<f32>> + Send + Sync>;

/// Vector definition for one table: dimensionality plus extractor.
#[derive(Clone)]
pub struct VectorDef {
    /// Required vector dimensionality.
    pub dims: usize,
    /// Embedding extractor applied to each stored value.
    pub extract: VectorExtractFn,
}

impl VectorDef {
    /// Define vector search with a dimensionality and extractor.
    pub fn new(
        dims: usize,
        extract: impl Fn(&[u8]) -> Option<Vec<f32>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            dims,
            extract: Arc::new(extract),
        }
    }
}

/// Normalized-vector storage and rejection counters for one table.
struct VectorTable {
    dims: usize,
    extract: VectorExtractFn,
    docs: BTreeMap<Vec<u8>, Vec<f32>>,
    wrong_dims: u64,
    zero_vectors: u64,
}

/// Normalize in place; `false` for zero-length or non-finite vectors.
fn normalize(vector: &mut [f32]) -> bool {
    let mut sum_sq = 0f64;
    for component in vector.iter() {
        if !component.is_finite() {
            return false;
        }
        sum_sq += f64::from(*component) * f64::from(*component);
    }
    if sum_sq == 0.0 || !sum_sq.is_finite() {
        return false;
    }
    let scale = (1.0 / sum_sq.sqrt()) as f32;
    for component in vector.iter_mut() {
        *component *= scale;
    }
    true
}

impl VectorTable {
    fn new(def: &VectorDef) -> Self {
        Self {
            dims: def.dims,
            extract: def.extract.clone(),
            docs: BTreeMap::new(),
            wrong_dims: 0,
            zero_vectors: 0,
        }
    }

    fn apply_put(&mut self, key: &[u8], new: &[u8]) {
        self.docs.remove(key);
        let Some(mut vector) = (self.extract)(new) else {
            return;
        };
        if vector.len() != self.dims {
            self.wrong_dims += 1;
            return;
        }
        if !normalize(&mut vector) {
            self.zero_vectors += 1;
            return;
        }
        self.docs.insert(key.to_vec(), vector);
    }

    fn apply_delete(&mut self, key: &[u8]) {
        self.docs.remove(key);
    }

    fn rebuild(&mut self, entries: &[(Vec<u8>, Vec<u8>)]) {
        self.docs.clear();
        self.wrong_dims = 0;
        self.zero_vectors = 0;
        for (key, value) in entries {
            self.apply_put(key, value);
        }
    }

    fn memory_bytes(&self) -> u64 {
        self.docs
            .values()
            .map(|vector| (vector.len() * 4 + 24) as u64)
            .sum::<u64>()
            + self.docs.keys().map(|key| key.len() as u64).sum::<u64>()
    }

    fn search(&self, query: &[f32], prefix: Option<&[u8]>, k: usize) -> Vec<(Vec<u8>, f32)> {
        if k == 0 || query.len() != self.dims {
            return Vec::new();
        }
        let mut query = query.to_vec();
        if !normalize(&mut query) {
            return Vec::new();
        }
        let mut top = TopK::new(k);
        for (key, vector) in &self.docs {
            if let Some(prefix) = prefix
                && !key.starts_with(prefix)
            {
                continue;
            }
            let mut dot = 0f64;
            for (q, v) in query.iter().zip(vector.iter()) {
                dot += f64::from(*q) * f64::from(*v);
            }
            top.push(key.clone(), dot);
        }
        top.finish()
            .into_iter()
            .map(|(key, score)| (key, score as f32))
            .collect()
    }
}

/// Multi-table vector maintainer, notified on every applied
/// put/delete through the [`Maintainer`] trait.
pub struct VectorMaintainer {
    tables: Mutex<HashMap<String, VectorTable>>,
}

impl Default for VectorMaintainer {
    fn default() -> Self {
        Self::new()
    }
}

impl VectorMaintainer {
    /// Create an empty maintainer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tables: Mutex::new(HashMap::new()),
        }
    }

    /// Register (or, with `None`, unregister) the vector definition
    /// for `table`, dropping any current vectors for it.
    pub fn register_table(&self, table: &str, def: Option<&VectorDef>) {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        match def {
            Some(def) => {
                tables.insert(table.to_string(), VectorTable::new(def));
            }
            None => {
                tables.remove(table);
            }
        }
    }

    /// Whether `table` has a vector definition registered.
    #[must_use]
    pub fn is_registered(&self, table: &str) -> bool {
        self.tables
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(table)
    }

    /// Cosine top-k search on `table`; `None` when no vector
    /// definition is registered for it.
    #[must_use]
    pub fn search(
        &self,
        table: &str,
        query: &[f32],
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Option<Vec<(Vec<u8>, f32)>> {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables
            .get(table)
            .map(|index| index.search(query, prefix, k))
    }

    /// Approximate total resident bytes of all registered vectors.
    #[must_use]
    pub fn memory_bytes(&self) -> u64 {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables.values().map(VectorTable::memory_bytes).sum()
    }

    /// Values rejected for having the wrong dimensionality.
    #[must_use]
    pub fn wrong_dims(&self) -> u64 {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables.values().map(|t| t.wrong_dims).sum()
    }

    /// Values rejected as zero (or non-finite) vectors.
    #[must_use]
    pub fn zero_vectors(&self) -> u64 {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables.values().map(|t| t.zero_vectors).sum()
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

impl Maintainer for VectorMaintainer {
    fn on_put(&self, table: &str, key: &[u8], _old: Option<&[u8]>, new: &[u8]) {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = tables.get_mut(table) {
            index.apply_put(key, new);
        }
    }

    fn on_delete(&self, table: &str, key: &[u8], _old: &[u8]) {
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = tables.get_mut(table) {
            index.apply_delete(key);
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
