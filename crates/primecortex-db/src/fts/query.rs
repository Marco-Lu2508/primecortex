//! BM25 query execution over the inverted index (OR/AND, top-k,
//! optional primary-key prefix filter, optional last-term prefix
//! expansion). Scoring uses dense per-doc arrays indexed by doc
//! sequence — no hash map and no tree lookups per posting — and
//! keys are materialized only for the final top-k.

use std::cmp::Ordering;
use std::collections::{BTreeSet, BinaryHeap};
use std::ops::Bound;

use super::FtsMaintainer;
use super::index::{DocEntry, FtsTable, Posting};
use super::tokenize::tokenize;

/// BM25 `k1` (term-frequency saturation).
const K1: f64 = 1.2;
/// BM25 `b` (document-length normalization strength).
const B: f64 = 0.75;

/// Shared cap on last-term prefix expansions for callers of
/// `search_term_prefix` (session search, memory recall): the last
/// tokenized query term expands to at most this many dictionary
/// terms, in lexicographic order.
pub const MAX_TERM_PREFIX_EXPANSIONS: usize = 64;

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
/// result (lowest score; largest key among score ties). Shared
/// with the vector maintainer's search.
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

/// One scoring term resolved against the index: its posting list
/// and inverse document frequency.
struct ResolvedTerm<'a> {
    postings: &'a [Posting],
    idf: f64,
}

/// One BM25 contribution: `idf * tf*(k1+1) / (tf + k1*norm)`.
fn bm25_add(idf: f64, tf: u16, doc_len: u32, avgdl: f64) -> f64 {
    let norm = if avgdl > 0.0 {
        1.0 - B + B * (f64::from(doc_len) / avgdl)
    } else {
        1.0
    };
    let tf = f64::from(tf);
    idf * tf * (K1 + 1.0) / (tf + K1 * norm)
}

impl FtsTable {
    fn doc_entry(&self, seq: u32) -> Option<&DocEntry> {
        self.docs.get(seq as usize).and_then(|slot| slot.as_ref())
    }

    /// Live document frequency of one posting list.
    fn live_df(&self, postings: &[Posting]) -> f64 {
        postings
            .iter()
            .filter(|p| !p.tombstone && self.doc_entry(p.doc_seq).is_some_and(|entry| entry.live))
            .count() as f64
    }

    fn term_idf(&self, df: f64) -> f64 {
        let n = self.live_docs as f64;
        (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
    }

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
        self.search_inner(query, mode, prefix, k, None)
    }

    /// BM25 search with last-term prefix expansion (see
    /// [`crate::FtsMaintainer::search_term_prefix`]).
    pub(crate) fn search_term_prefix(
        &self,
        query: &str,
        mode: FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
        max_expanded_terms: usize,
    ) -> Vec<(Vec<u8>, f64)> {
        self.search_inner(query, mode, prefix, k, Some(max_expanded_terms))
    }

    /// Shared query core. `term_prefix_max = None` is the exact
    /// search (bit-identical scores to the previous hash-map
    /// scorer: terms are still resolved in sorted order and each
    /// document's contributions added in that order). `Some(cap)`
    /// treats the last token of the tokenized query as a prefix:
    /// every dictionary term starting with it (at most `cap` in
    /// lexicographic order; `0` = the exact term only) forms one
    /// scoring group — documents matching any expanded term count
    /// the group once for `And`, and contribute each matched
    /// expanded term's BM25 addend.
    #[allow(clippy::too_many_arguments)]
    fn search_inner(
        &self,
        query: &str,
        mode: FtsMode,
        key_prefix: Option<&[u8]>,
        k: usize,
        term_prefix_max: Option<usize>,
    ) -> Vec<(Vec<u8>, f64)> {
        if k == 0 {
            return Vec::new();
        }
        let tokens = tokenize(query);
        if tokens.is_empty() || self.live_docs == 0 {
            return Vec::new();
        }
        let distinct: BTreeSet<String> = tokens.iter().cloned().collect();
        let last_token: Option<&String> = if term_prefix_max.is_some() {
            tokens.last()
        } else {
            None
        };
        let avgdl = self.total_len as f64 / self.live_docs as f64;
        let mut exact: Vec<ResolvedTerm<'_>> = Vec::new();
        for term in &distinct {
            if last_token == Some(term) {
                continue;
            }
            match self.terms.get(term) {
                Some(list) => {
                    let df = self.live_df(list);
                    if df == 0.0 {
                        if mode == FtsMode::And {
                            return Vec::new();
                        }
                        continue;
                    }
                    exact.push(ResolvedTerm {
                        postings: list,
                        idf: self.term_idf(df),
                    });
                }
                None => {
                    if mode == FtsMode::And {
                        return Vec::new();
                    }
                }
            }
        }
        let mut prefix_terms: Vec<ResolvedTerm<'_>> = Vec::new();
        if let Some(max_expanded) = term_prefix_max {
            let prefix_str: &str = last_token.map_or("", String::as_str);
            let expanded: Vec<&Vec<Posting>> = if max_expanded == 0 {
                self.terms.get(prefix_str).into_iter().collect()
            } else {
                self.terms
                    .range::<str, _>((Bound::Included(prefix_str), Bound::Unbounded))
                    .take_while(|(term, _)| term.starts_with(prefix_str))
                    .take(max_expanded)
                    .map(|(_, list)| list)
                    .collect()
            };
            for list in expanded {
                let df = self.live_df(list);
                if df > 0.0 {
                    prefix_terms.push(ResolvedTerm {
                        postings: list,
                        idf: self.term_idf(df),
                    });
                }
            }
            if mode == FtsMode::And && prefix_terms.is_empty() {
                return Vec::new();
            }
        }
        // Single-list fast path: score postings directly into a
        // candidate vector (no dense-array allocation or touched
        // bookkeeping).
        let single: Option<&ResolvedTerm<'_>> = match (exact.len(), prefix_terms.len()) {
            (1, 0) => Some(&exact[0]),
            (0, 1) => Some(&prefix_terms[0]),
            _ => None,
        };
        if let Some(term) = single {
            let mut cands: Vec<(u32, f64)> = Vec::new();
            for posting in term.postings {
                if posting.tombstone {
                    continue;
                }
                let Some(entry) = self.doc_entry(posting.doc_seq) else {
                    continue;
                };
                if !entry.live {
                    continue;
                }
                if let Some(pfx) = key_prefix
                    && !entry.key.starts_with(pfx)
                {
                    continue;
                }
                cands.push((
                    posting.doc_seq,
                    bm25_add(term.idf, posting.tf, entry.len, avgdl),
                ));
            }
            return self.top_k(cands, k);
        }
        // General path: dense accumulators indexed by doc seq.
        // A contribution is always > 0 (idf > 0 for df <= live
        // docs, tf >= 1), so `scores[seq] == 0.0` marks first
        // touch for the touched list.
        let doc_count = self.docs.len();
        let mut scores = vec![0.0f64; doc_count];
        let mut matched = vec![0u32; doc_count];
        let mut prefix_hit = if prefix_terms.is_empty() {
            Vec::new()
        } else {
            vec![false; doc_count]
        };
        let mut touched: Vec<u32> = Vec::new();
        for term in &exact {
            for posting in term.postings {
                if posting.tombstone {
                    continue;
                }
                let seq = posting.doc_seq as usize;
                let Some(entry) = self.docs.get(seq).and_then(|slot| slot.as_ref()) else {
                    continue;
                };
                if !entry.live {
                    continue;
                }
                if let Some(pfx) = key_prefix
                    && !entry.key.starts_with(pfx)
                {
                    continue;
                }
                if scores[seq] == 0.0 {
                    touched.push(posting.doc_seq);
                }
                scores[seq] += bm25_add(term.idf, posting.tf, entry.len, avgdl);
                matched[seq] += 1;
            }
        }
        for term in &prefix_terms {
            for posting in term.postings {
                if posting.tombstone {
                    continue;
                }
                let seq = posting.doc_seq as usize;
                let Some(entry) = self.docs.get(seq).and_then(|slot| slot.as_ref()) else {
                    continue;
                };
                if !entry.live {
                    continue;
                }
                if let Some(pfx) = key_prefix
                    && !entry.key.starts_with(pfx)
                {
                    continue;
                }
                if scores[seq] == 0.0 {
                    touched.push(posting.doc_seq);
                }
                scores[seq] += bm25_add(term.idf, posting.tf, entry.len, avgdl);
                if !prefix_hit[seq] {
                    prefix_hit[seq] = true;
                    matched[seq] += 1;
                }
            }
        }
        let needed = (exact.len() + usize::from(term_prefix_max.is_some())) as u32;
        let mut cands: Vec<(u32, f64)> = Vec::with_capacity(touched.len());
        for &seq in &touched {
            if mode == FtsMode::And && matched[seq as usize] != needed {
                continue;
            }
            cands.push((seq, scores[seq as usize]));
        }
        self.top_k(cands, k)
    }

    /// Select the top `k` candidates by (score descending, key
    /// ascending), materializing keys only for survivors. Large
    /// candidate sets are partitioned around the k-th score with
    /// `select_nth_unstable`; ties at the threshold are resolved
    /// by key. The result set is exactly the `k` best under that
    /// total order.
    fn top_k(&self, mut cands: Vec<(u32, f64)>, k: usize) -> Vec<(Vec<u8>, f64)> {
        if cands.is_empty() || k == 0 {
            return Vec::new();
        }
        let by_score_desc =
            |a: &(u32, f64), b: &(u32, f64)| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal);
        if cands.len() <= k.saturating_mul(8).max(64) {
            let mut hits: Vec<(Vec<u8>, f64)> = cands
                .into_iter()
                .filter_map(|(seq, score)| {
                    self.doc_entry(seq).map(|entry| (entry.key.clone(), score))
                })
                .collect();
            hits.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            hits.truncate(k);
            return hits;
        }
        cands.select_nth_unstable_by(k - 1, by_score_desc);
        let threshold = cands[k - 1].1;
        let mut greater: Vec<(Vec<u8>, f64)> = Vec::new();
        let mut equal: Vec<(Vec<u8>, f64)> = Vec::new();
        for (seq, score) in cands {
            if score > threshold {
                if let Some(entry) = self.doc_entry(seq) {
                    greater.push((entry.key.clone(), score));
                }
            } else if score == threshold
                && let Some(entry) = self.doc_entry(seq)
            {
                equal.push((entry.key.clone(), score));
            }
        }
        let need = k - greater.len().min(k);
        equal.sort_by(|a, b| a.0.cmp(&b.0));
        equal.truncate(need);
        let mut hits = greater;
        hits.extend(equal);
        hits.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        hits.truncate(k);
        hits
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

    /// BM25 search on `table` with last-term prefix expansion:
    /// the last token of the tokenized `query` matches every
    /// dictionary term starting with it (after the tokenizer's
    /// folding, so `stra` matches `strasse` from `straße`).
    /// `max_expanded_terms` caps the expansion in lexicographic
    /// order (`0` = exact last term only). In `And` mode the
    /// expanded group counts once: a document must match every
    /// other term and at least one expanded term. `None` when no
    /// FTS definition is registered for `table`.
    #[must_use]
    pub fn search_term_prefix(
        &self,
        table: &str,
        query: &str,
        mode: FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
        max_expanded_terms: usize,
    ) -> Option<Vec<(Vec<u8>, f64)>> {
        let tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        tables
            .get(table)
            .map(|index| index.search_term_prefix(query, mode, prefix, k, max_expanded_terms))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};
    use std::sync::Arc;

    use super::super::index::FtsTable;
    use super::super::tokenize::tokenize;
    use super::{B, FtsMode, K1};

    /// The pre-optimization scorer, kept as the oracle: hash-map
    /// accumulation over every posting, per-candidate key clones,
    /// full sort. Membership, order and (bitwise) scores of the
    /// dense scorer must match it exactly.
    fn oracle_search(
        table: &FtsTable,
        query: &str,
        mode: FtsMode,
        prefix: Option<&[u8]>,
        k: usize,
    ) -> Vec<(Vec<u8>, f64)> {
        if k == 0 {
            return Vec::new();
        }
        let terms: BTreeSet<String> = tokenize(query).into_iter().collect();
        if terms.is_empty() || table.live_docs == 0 {
            return Vec::new();
        }
        let entry_of = |seq: u32| table.docs.get(seq as usize).and_then(|slot| slot.as_ref());
        let n = table.live_docs as f64;
        let avgdl = table.total_len as f64 / n;
        let mut scores: HashMap<u32, (f64, u32)> = HashMap::new();
        for term in &terms {
            let Some(list) = table.terms.get(term) else {
                if mode == FtsMode::And {
                    return Vec::new();
                }
                continue;
            };
            let df = list
                .iter()
                .filter(|p| !p.tombstone && entry_of(p.doc_seq).is_some_and(|entry| entry.live))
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
                let Some(entry) = entry_of(posting.doc_seq) else {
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
                    1.0 - B + B * (f64::from(entry.len) / avgdl)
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
        let mut hits: Vec<(Vec<u8>, f64)> = scores
            .iter()
            .filter(|(_, (_, matched))| mode == FtsMode::Or || *matched == needed)
            .filter_map(|(seq, (score, _))| entry_of(*seq).map(|entry| (entry.key.clone(), *score)))
            .collect();
        hits.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        hits.truncate(k);
        hits
    }

    #[test]
    fn dense_scorer_matches_oracle_on_seeded_corpus() {
        let mut table = FtsTable::new(Arc::new(|value: &[u8]| {
            String::from_utf8_lossy(value).into_owned()
        }));
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let vocab: Vec<String> = (0..60).map(|i| format!("w{i}")).collect();
        let mut texts: Vec<String> = Vec::with_capacity(10_000);
        for i in 0..10_000u64 {
            let len = (next() % 25 + 3) as usize;
            let mut words: Vec<&str> = Vec::with_capacity(len);
            for _ in 0..len {
                words.push(vocab[(next() % 60) as usize].as_str());
            }
            let text = words.join(" ");
            let key = format!("doc{i:06}");
            table.apply_put(key.as_bytes(), None, text.as_bytes());
            texts.push(text);
        }
        for i in (0..10_000u64).step_by(97) {
            let key = format!("doc{i:06}");
            table.apply_delete(key.as_bytes(), texts[i as usize].as_bytes());
        }
        for i in (0..10_000u64).step_by(131) {
            let key = format!("doc{i:06}");
            table.apply_put(
                key.as_bytes(),
                Some(texts[i as usize].as_bytes()),
                b"w3 w3 w17 replaced",
            );
        }
        let queries: Vec<(&str, FtsMode, Option<&[u8]>, usize)> = vec![
            ("w3", FtsMode::Or, None, 10),
            ("w3 w17", FtsMode::Or, None, 10),
            ("w3 w17", FtsMode::And, None, 10),
            ("w3 w17 w42", FtsMode::Or, None, 25),
            ("w3 w17 w42", FtsMode::And, None, 25),
            ("missing", FtsMode::Or, None, 10),
            ("w3 missing", FtsMode::And, None, 10),
            ("w3 missing", FtsMode::Or, None, 10),
            ("w3", FtsMode::Or, Some(b"doc0001"), 10),
            ("w59", FtsMode::Or, None, 1_000),
            ("w0", FtsMode::And, None, 5),
            ("", FtsMode::Or, None, 10),
            ("w3", FtsMode::Or, None, 0),
            ("w3 w3 w3", FtsMode::Or, None, 10),
        ];
        for (query, mode, prefix, k) in queries {
            let got = table.search(query, mode, prefix, k);
            let want = oracle_search(&table, query, mode, prefix, k);
            assert_eq!(got, want, "query={query:?} mode={mode:?} k={k}");
        }
    }
}
