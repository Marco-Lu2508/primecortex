//! BM25 query execution over the inverted index (OR/AND, top-k via a
//! bounded heap, optional primary-key prefix filter).

use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap, HashMap};

use super::FtsMaintainer;
use super::index::FtsTable;
use super::tokenize::tokenize;

/// BM25 `k1` (term-frequency saturation).
const K1: f64 = 1.2;
/// BM25 `b` (document-length normalization strength).
const B: f64 = 0.75;

/// How query terms combine: any term matches (`Or`) or every distinct
/// query term must match (`And`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FtsMode {
    /// A document matching any query term is a candidate.
    #[default]
    Or,
    /// Only documents matching every distinct query term score.
    And,
}

/// One scored candidate in the bounded top-k heap. The heap is a
/// max-heap by "worstness" so the peeked entry is the weakest kept
/// result (lowest score; largest key among score ties).
#[derive(Debug)]
pub(crate) struct HeapEntry {
    pub(crate) score: f64,
    pub(crate) key: Vec<u8>,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.score == other.score && self.key == other.key
    }
}

impl Eq for HeapEntry {}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .partial_cmp(&self.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.key.cmp(&other.key))
    }
}

/// Bounded top-k keeper: retains the `capacity` best candidates seen
/// (highest score; smallest key among ties).
#[derive(Debug)]
pub(crate) struct TopK {
    capacity: usize,
    heap: BinaryHeap<HeapEntry>,
}

impl TopK {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            heap: BinaryHeap::new(),
        }
    }

    pub(crate) fn push(&mut self, key: Vec<u8>, score: f64) {
        if self.capacity == 0 || !score.is_finite() {
            return;
        }
        let entry = HeapEntry { score, key };
        if self.heap.len() < self.capacity {
            self.heap.push(entry);
            return;
        }
        let better = match self.heap.peek() {
            Some(worst) => {
                entry.score > worst.score || (entry.score == worst.score && entry.key < worst.key)
            }
            None => false,
        };
        if better {
            self.heap.pop();
            self.heap.push(entry);
        }
    }

    /// Drain into `(key, score)` sorted by score descending, then key.
    pub(crate) fn finish(self) -> Vec<(Vec<u8>, f64)> {
        let mut out: Vec<(Vec<u8>, f64)> = self
            .heap
            .into_iter()
            .map(|entry| (entry.key, entry.score))
            .collect();
        out.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        out
    }
}

impl FtsTable {
    /// BM25 search. Returns `(primary_key, score)` sorted by score
    /// descending, then key ascending. An empty (tokenless) query or
    /// `k == 0` yields an empty result.
    pub(crate) fn search(
        &self,
        query: &str,
        mode: FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Vec<(Vec<u8>, f64)> {
        if k == 0 {
            return Vec::new();
        }
        let terms: BTreeSet<String> = tokenize(query).into_iter().collect();
        if terms.is_empty() || self.live_docs == 0 {
            return Vec::new();
        }
        let n = self.live_docs as f64;
        let avgdl = self.total_len as f64 / n;
        // doc_seq -> (accumulated score, distinct terms matched)
        let mut scores: HashMap<u32, (f64, u32)> = HashMap::new();
        for term in &terms {
            let Some(list) = self.terms.get(term) else {
                if mode == FtsMode::And {
                    return Vec::new();
                }
                continue;
            };
            let df = list
                .iter()
                .filter(|p| {
                    !p.tombstone && self.docs.get(&p.doc_seq).is_some_and(|entry| entry.live)
                })
                .count() as f64;
            if df == 0.0 {
                if mode == FtsMode::And {
                    return Vec::new();
                }
                continue;
            }
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            for posting in list {
                if posting.tombstone {
                    continue;
                }
                let Some(entry) = self.docs.get(&posting.doc_seq) else {
                    continue;
                };
                if !entry.live {
                    continue;
                }
                if let Some(prefix) = prefix
                    && !entry.key.starts_with(prefix)
                {
                    continue;
                }
                let norm = if avgdl > 0.0 {
                    1.0 - B + B * (entry.len as f64 / avgdl)
                } else {
                    1.0
                };
                let tf = f64::from(posting.tf);
                let add = idf * tf * (K1 + 1.0) / (tf + K1 * norm);
                let slot = scores.entry(posting.doc_seq).or_insert((0.0, 0));
                slot.0 += add;
                slot.1 += 1;
            }
        }
        let needed = terms.len() as u32;
        let mut top = TopK::new(k);
        for (seq, (score, matched)) in &scores {
            if mode == FtsMode::And && *matched != needed {
                continue;
            }
            if let Some(entry) = self.docs.get(seq) {
                top.push(entry.key.clone(), *score);
            }
        }
        top.finish()
    }
}

impl FtsMaintainer {
    /// BM25 search on `table`; `None` when no FTS definition is
    /// registered for it.
    #[must_use]
    pub fn search(
        &self,
        table: &str,
        query: &str,
        mode: FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Option<Vec<(Vec<u8>, f64)>> {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables
            .get(table)
            .map(|index| index.search(query, mode, prefix, k))
    }
}
