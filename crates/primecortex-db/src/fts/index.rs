//! Inverted index: term -> postings sorted by doc_seq, with docs
//! tombstoned on delete/update and per-list posting compaction once
//! more than 25% of a list is tombstones.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::tokenize::tokenize;

/// One posting: document sequence and in-document term frequency.
/// Tombstoned postings stay in the list until compaction.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Posting {
    pub(crate) doc_seq: u32,
    pub(crate) tf: u16,
    pub(crate) tombstone: bool,
}

/// Per-document bookkeeping (length in tokens, liveness).
#[derive(Debug, Clone)]
pub(crate) struct DocEntry {
    pub(crate) key: Vec<u8>,
    pub(crate) len: u32,
    pub(crate) live: bool,
}

/// The inverted index for one table. `docs` is a dense array
/// indexed by doc sequence (`docs[seq]`, length `next_seq` with
/// `None` only for gaps a restored snapshot may carry): sequences
/// are allocated monotonically and never reused, so query-time
/// doc length/liveness/key lookups are O(1) array accesses
/// instead of tree descents per posting.
pub(crate) struct FtsTable {
    extract: super::FtsExtractFn,
    pub(crate) terms: BTreeMap<String, Vec<Posting>>,
    /// Per-term tombstone counts, kept in sync with `terms` posting
    /// flags so compaction checks are O(1) instead of rescanning the
    /// whole posting list on every delete.
    pub(crate) tombstone_counts: HashMap<String, u64>,
    pub(crate) docs: Vec<Option<DocEntry>>,
    pub(crate) key_to_seq: HashMap<Vec<u8>, u32>,
    pub(crate) next_seq: u32,
    pub(crate) total_len: u64,
    pub(crate) live_docs: u64,
}

fn term_counts(text: &str) -> BTreeMap<String, u16> {
    let mut counts: BTreeMap<String, u16> = BTreeMap::new();
    for token in tokenize(text) {
        let entry = counts.entry(token).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    counts
}

impl FtsTable {
    pub(crate) fn new(extract: super::FtsExtractFn) -> Self {
        Self {
            extract,
            terms: BTreeMap::new(),
            tombstone_counts: HashMap::new(),
            docs: Vec::new(),
            key_to_seq: HashMap::new(),
            next_seq: 0,
            total_len: 0,
            live_docs: 0,
        }
    }

    /// Live document count (documents with zero tokens included).
    pub(crate) fn live_docs(&self) -> u64 {
        self.live_docs
    }

    /// Approximate resident bytes (terms, postings, doc table, keys).
    pub(crate) fn memory_bytes(&self) -> u64 {
        let mut bytes: u64 = 0;
        for (term, postings) in &self.terms {
            bytes += (term.len() + 24 + postings.len() * 12) as u64;
        }
        for entry in self.docs.iter().flatten() {
            bytes += (entry.key.len() + 24) as u64;
        }
        bytes += (self.key_to_seq.len() * 16) as u64;
        bytes
    }

    fn tombstone_terms(&mut self, seq: u32, terms: BTreeSet<String>) {
        for term in terms {
            let mut compact = false;
            if let Some(list) = self.terms.get_mut(&term) {
                if let Ok(idx) = list.binary_search_by_key(&seq, |p| p.doc_seq)
                    && !list[idx].tombstone
                {
                    list[idx].tombstone = true;
                    *self.tombstone_counts.entry(term.clone()).or_insert(0) += 1;
                }
                // Compact once strictly more than 25% are tombstones.
                // The count is maintained incrementally (never rescanned).
                let tombstones = self.tombstone_counts.get(&term).copied().unwrap_or(0);
                compact = !list.is_empty() && tombstones * 4 > list.len() as u64;
            }
            if compact {
                self.compact_term(&term);
            }
        }
    }

    fn compact_term(&mut self, term: &str) {
        let remove = match self.terms.get_mut(term) {
            Some(list) => {
                list.retain(|p| !p.tombstone);
                list.is_empty()
            }
            None => false,
        };
        if remove {
            self.terms.remove(term);
            self.tombstone_counts.remove(term);
        } else {
            self.tombstone_counts.insert(term.to_string(), 0);
        }
    }

    /// Apply a put (an update is delete of the old text + insert).
    pub(crate) fn apply_put(&mut self, key: &[u8], old: Option<&[u8]>, new: &[u8]) {
        let counts = term_counts(&(self.extract)(new));
        let doc_len = counts.values().map(|tf| u64::from(*tf)).sum::<u64>() as u32;
        let seq = match self.key_to_seq.get(key) {
            Some(&seq) => {
                if let Some(old_value) = old {
                    let old_terms: BTreeSet<String> = term_counts(&(self.extract)(old_value))
                        .into_keys()
                        .collect();
                    self.tombstone_terms(seq, old_terms);
                }
                match self
                    .docs
                    .get_mut(seq as usize)
                    .and_then(|slot| slot.as_mut())
                {
                    Some(entry) => {
                        if entry.live {
                            self.total_len -= u64::from(entry.len);
                        } else {
                            entry.live = true;
                            self.live_docs += 1;
                        }
                        entry.len = doc_len;
                    }
                    None => {
                        self.docs.resize_with((seq as usize) + 1, || None);
                        self.docs[seq as usize] = Some(DocEntry {
                            key: key.to_vec(),
                            len: doc_len,
                            live: true,
                        });
                        self.live_docs += 1;
                    }
                }
                seq
            }
            None => {
                let seq = self.next_seq;
                self.next_seq = self.next_seq.saturating_add(1);
                self.key_to_seq.insert(key.to_vec(), seq);
                debug_assert_eq!(self.docs.len(), seq as usize);
                self.docs.resize_with((seq as usize) + 1, || None);
                self.docs[seq as usize] = Some(DocEntry {
                    key: key.to_vec(),
                    len: doc_len,
                    live: true,
                });
                self.live_docs += 1;
                seq
            }
        };
        self.total_len += u64::from(doc_len);
        for (term, tf) in counts {
            let mut revived = false;
            match self.terms.get_mut(&term) {
                Some(list) => match list.binary_search_by_key(&seq, |p| p.doc_seq) {
                    Ok(idx) => {
                        revived = list[idx].tombstone;
                        list[idx].tf = tf;
                        list[idx].tombstone = false;
                    }
                    Err(idx) => list.insert(
                        idx,
                        Posting {
                            doc_seq: seq,
                            tf,
                            tombstone: false,
                        },
                    ),
                },
                None => {
                    self.terms.insert(
                        term.clone(),
                        vec![Posting {
                            doc_seq: seq,
                            tf,
                            tombstone: false,
                        }],
                    );
                }
            }
            if revived && let Some(count) = self.tombstone_counts.get_mut(&term) {
                *count = count.saturating_sub(1);
            }
        }
    }

    /// Apply a delete: postings become tombstones, the doc is marked
    /// dead (its sequence is not reused by other keys).
    pub(crate) fn apply_delete(&mut self, key: &[u8], old: &[u8]) {
        let Some(&seq) = self.key_to_seq.get(key) else {
            return;
        };
        let terms: BTreeSet<String> = term_counts(&(self.extract)(old)).into_keys().collect();
        self.tombstone_terms(seq, terms);
        if let Some(entry) = self
            .docs
            .get_mut(seq as usize)
            .and_then(|slot| slot.as_mut())
            && entry.live
        {
            entry.live = false;
            self.live_docs -= 1;
            self.total_len -= u64::from(entry.len);
            entry.len = 0;
        }
    }

    /// Drop all index state and reinsert every `(key, value)` pair.
    pub(crate) fn rebuild(&mut self, entries: &[(Vec<u8>, Vec<u8>)]) {
        self.terms.clear();
        self.tombstone_counts.clear();
        self.docs.clear();
        self.key_to_seq.clear();
        self.next_seq = 0;
        self.total_len = 0;
        self.live_docs = 0;
        for (key, value) in entries {
            self.apply_put(key, None, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::FtsTable;

    fn plain_table() -> FtsTable {
        FtsTable::new(Arc::new(|value: &[u8]| {
            String::from_utf8_lossy(value).into_owned()
        }))
    }

    #[test]
    fn posting_compaction_over_25_percent_tombstones() {
        let mut index = plain_table();
        for i in 0..4u8 {
            let key = format!("k{i}");
            index.apply_put(key.as_bytes(), None, b"shared word");
        }
        assert_eq!(index.terms["shared"].len(), 4);
        // One tombstone of four is exactly 25%: no compaction yet.
        index.apply_delete(b"k0", b"shared word");
        assert_eq!(index.terms["shared"].len(), 4);
        // Two of four is over 25%: the list compacts to the live two.
        index.apply_delete(b"k1", b"shared word");
        assert_eq!(index.terms["shared"].len(), 2);
        assert!(index.terms["shared"].iter().all(|p| !p.tombstone));
        assert_eq!(index.live_docs(), 2);
        // Deleting the rest removes the term entirely.
        index.apply_delete(b"k2", b"shared word");
        index.apply_delete(b"k3", b"shared word");
        assert!(!index.terms.contains_key("shared"));
    }

    #[test]
    fn tombstone_counter_tracks_bulk_deletes_and_revives() {
        let mut index = plain_table();
        for i in 0..8u8 {
            let key = format!("k{i}");
            index.apply_put(key.as_bytes(), None, b"shared x");
        }
        // Third tombstone of eight crosses 25%: list compacts, count resets.
        index.apply_delete(b"k0", b"shared x");
        index.apply_delete(b"k1", b"shared x");
        assert_eq!(index.terms["shared"].len(), 8);
        assert_eq!(index.tombstone_counts["shared"], 2);
        index.apply_delete(b"k2", b"shared x");
        assert_eq!(index.terms["shared"].len(), 5);
        assert_eq!(index.tombstone_counts["shared"], 0);
        // Reviving a deleted doc re-inserts its posting live.
        index.apply_put(b"k0", None, b"shared x");
        assert_eq!(index.terms["shared"].len(), 6);
        assert!(index.terms["shared"].iter().all(|p| !p.tombstone));
        assert_eq!(
            index.tombstone_counts.get("shared").copied().unwrap_or(0),
            0
        );
        // Update tombstones then revives the same term: counter nets to 0.
        index.apply_put(b"k0", Some(b"shared x"), b"shared y");
        assert_eq!(index.tombstone_counts["shared"], 0);
        assert_eq!(index.live_docs(), 6);
    }

    #[test]
    fn update_replaces_postings() {
        let mut index = plain_table();
        index.apply_put(b"k", None, b"alpha beta");
        index.apply_put(b"k", Some(b"alpha beta"), b"gamma");
        assert!(!index.terms.contains_key("alpha"));
        assert_eq!(index.terms["gamma"].len(), 1);
        assert_eq!(index.total_len, 1);
    }
}
