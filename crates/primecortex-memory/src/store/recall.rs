//! Hybrid recall: candidates from the CortexDB FTS index (text),
//! a recent scan (empty query), vector scan (vector-only hits) and
//! entity/relation index scans (boosts/expansion) — never a
//! whole-state clone. Scoring stays in `crate::rank`; the text
//! tokenizer for candidate generation is CortexDB's folding FTS
//! tokenizer (schön=schon, Straße=strasse, CJK bigrams).

use primecortex_db::{FtsMode, MAX_TERM_PREFIX_EXPANSIONS};
use primecortex_types::{MemoryEntry, Result};

use super::api::{MemoryStore, T_ENTRIES, db_err};
use super::recall_graph::{
    apply_entity_and_utility, apply_graph_and_contradictions, apply_rrf_fusion,
};
use super::state::{CANDIDATE_CAP, StoredMemoryEntry, VECTOR_FLOOR};
use super::upsert::decode_entry;
use crate::expel::{POOL_FAILURE_TAG, POOL_SUCCESS_TAG};
use crate::rank::{
    FusionMode, RecallQuery, ScoredEntry, cosine_similarity, normalize_bm25,
    normalize_bm25_sigmoid, passes_tag_filter, score_hit_with_vector, tag_overlap,
};

/// Whether `entry_tags` mark an ExpeL pool trajectory.
pub(crate) fn entry_is_pool(tags: &[String]) -> bool {
    tags.iter().any(|t| {
        t.eq_ignore_ascii_case(POOL_SUCCESS_TAG) || t.eq_ignore_ascii_case(POOL_FAILURE_TAG)
    })
}

/// Whether a query explicitly asks for pool trajectories.
pub(crate) fn query_allows_pool(query_tags: &[String]) -> bool {
    query_tags
        .iter()
        .any(|t| t.to_lowercase().starts_with("expel:"))
}

/// Default-recall visibility for pool trajectories.
pub(crate) fn entry_visible_in_recall(entry_tags: &[String], query_tags: &[String]) -> bool {
    !entry_is_pool(entry_tags) || query_allows_pool(query_tags)
}

/// Pre-filter (tag any-of + pool exclusion + as-of), applied before
/// the candidate cap.
pub(crate) fn entry_passes_filters(
    entry: &MemoryEntry,
    query_tags: &[String],
    as_of: Option<i64>,
) -> bool {
    passes_tag_filter(&entry.tags, query_tags)
        && entry_visible_in_recall(&entry.tags, query_tags)
        && as_of.is_none_or(|t| entry.is_valid_at(t))
}

/// Cosine of `entry` against the query vector, when dimensions match.
pub(crate) fn entry_cosine(entry: &MemoryEntry, query: &RecallQuery) -> Option<f32> {
    let embed = entry.embedding.as_ref()?;
    let query_vector = query.query_vector.as_ref()?;
    if embed.is_empty() || embed.len() != query_vector.len() {
        return None;
    }
    Some(cosine_similarity(embed, query_vector))
}

/// Scan every stored entry (read-side helpers for empty-query,
/// vector-only and graph-pool candidate sets).
pub(crate) fn scan_all_entries(store: &MemoryStore) -> Result<Vec<StoredMemoryEntry>> {
    let rows = store
        .db_handle()
        .scan_prefix(T_ENTRIES, b"")
        .map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for (_, bytes) in rows {
        out.push(decode_entry(&bytes)?);
    }
    Ok(out)
}

impl MemoryStore {
    /// Hybrid recall (see legacy docs): BM25 text relevance +
    /// recency + confidence (+ tag overlap + optional embedding
    /// cosine), combined by `RecallQuery` weights.
    pub fn recall_scored(
        &self,
        query: &RecallQuery,
        limit: usize,
    ) -> Result<Vec<ScoredEntry<MemoryEntry>>> {
        self.recall_scored_at(query, limit, None)
    }

    /// [`MemoryStore::recall_scored`] with a bi-temporal as-of filter.
    fn recall_scored_at(
        &self,
        query: &RecallQuery,
        limit: usize,
        as_of: Option<i64>,
    ) -> Result<Vec<ScoredEntry<MemoryEntry>>> {
        let limit = limit.clamp(1, 100);
        let cap = CANDIDATE_CAP.max(limit);
        let vector_active = query.weights.vector > 0.0 && query.query_vector.is_some();
        let textless = primecortex_db::fts::tokenize(&query.query).is_empty();
        let mut scored: Vec<ScoredEntry<MemoryEntry>> = if textless {
            // Empty query: recent scan, filter first, then cap.
            let mut rows: Vec<StoredMemoryEntry> = scan_all_entries(self)?
                .into_iter()
                .filter(|s| entry_passes_filters(&s.entry, &query.tags, as_of))
                .collect();
            rows.sort_by(|a, b| {
                b.entry
                    .last_used_at
                    .cmp(&a.entry.last_used_at)
                    .then_with(|| b.seq.cmp(&a.seq))
            });
            rows.truncate(cap);
            rows.into_iter()
                .map(|stored| {
                    let entry = stored.entry;
                    let cosine = entry_cosine(&entry, query);
                    let score = score_hit_with_vector(
                        1.0,
                        entry.confidence,
                        entry.last_used_at,
                        tag_overlap(&entry.tags, &query.tags),
                        query,
                        cosine,
                    );
                    ScoredEntry {
                        entry,
                        score,
                        bm25: None,
                        cosine,
                    }
                })
                .collect()
        } else {
            // Text query: FTS candidates over the whole index, then
            // filter, then the cap (so filtered-out rows never eat
            // candidate slots). CortexDB BM25 uses the same Okapi
            // formula/constants; scores are sign-flipped into the
            // legacy negative convention for `normalize_bm25`.
            let total = self.db.count_prefix(T_ENTRIES, b"").map_err(db_err)?;
            let hits = self
                .db
                .search_text_term_prefix(
                    T_ENTRIES,
                    &query.query,
                    FtsMode::Or,
                    None,
                    total.max(1),
                    MAX_TERM_PREFIX_EXPANSIONS,
                )
                .map_err(db_err)?;
            let mut raw: Vec<(StoredMemoryEntry, f64)> = Vec::with_capacity(hits.len());
            for (key, score) in hits {
                let Some(bytes) = self.db.get(T_ENTRIES, &key).map_err(db_err)? else {
                    continue;
                };
                let stored = decode_entry(&bytes)?;
                if entry_passes_filters(&stored.entry, &query.tags, as_of) {
                    raw.push((stored, score));
                }
            }
            raw.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.seq.cmp(&b.0.seq))
            });
            raw.truncate(cap);
            let raw_bms: Vec<f64> = raw.iter().map(|(_, s)| -s).collect();
            let rels = if query.weights.sigmoid_bm25 {
                let terms_count = query.query.split_whitespace().count();
                normalize_bm25_sigmoid(&raw_bms, terms_count)
            } else {
                normalize_bm25(&raw_bms)
            };
            raw.into_iter()
                .zip(rels)
                .map(|((stored, bm_score), rel)| {
                    let entry = stored.entry;
                    let cosine = entry_cosine(&entry, query);
                    let score = score_hit_with_vector(
                        rel,
                        entry.confidence,
                        entry.last_used_at,
                        tag_overlap(&entry.tags, &query.tags),
                        query,
                        cosine,
                    );
                    ScoredEntry {
                        entry,
                        score,
                        bm25: Some(-bm_score),
                        cosine,
                    }
                })
                .collect()
        };
        if vector_active {
            merge_vector_only_hits(self, query, as_of, &mut scored)?;
        }
        if query.weights.entity > 0.0 || query.weights.utility > 0.0 {
            apply_entity_and_utility(self, query, &mut scored)?;
        }
        if query.weights.graph > 0.0 {
            apply_graph_and_contradictions(self, query, as_of, &mut scored)?;
        }
        if query.weights.fusion == FusionMode::Rrf {
            apply_rrf_fusion(&mut scored);
        }
        if let Some(as_of) = as_of {
            scored.retain(|s| s.entry.is_valid_at(as_of));
        }
        scored.sort_by(|a, b| {
            b.score
                .total
                .partial_cmp(&a.score.total)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.entry.last_used_at.cmp(&a.entry.last_used_at))
                .then_with(|| {
                    b.entry
                        .confidence
                        .partial_cmp(&a.entry.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.entry.id.to_string().cmp(&b.entry.id.to_string()))
        });
        scored.truncate(limit);
        Ok(scored)
    }

    /// Ranked entries only (default weights, no vector signal).
    pub fn recall(&self, query: &str, limit: usize) -> Result<Vec<MemoryEntry>> {
        let now = chrono::Utc::now().timestamp();
        let q = RecallQuery::at(query, now);
        Ok(self
            .recall_scored(&q, limit)?
            .into_iter()
            .map(|s| s.entry)
            .collect())
    }

    /// As-of recall (bi-temporal predicate on both axes).
    pub fn recall_as_of(&self, query: &str, limit: usize, as_of: i64) -> Result<Vec<MemoryEntry>> {
        let q = RecallQuery::at(query, as_of);
        Ok(self
            .recall_scored_at(&q, limit, Some(as_of))?
            .into_iter()
            .map(|s| s.entry)
            .collect())
    }
}

/// Merge entries whose embedding cosine clears `VECTOR_FLOOR` but
/// text search missed (text term 0.0).
fn merge_vector_only_hits(
    store: &MemoryStore,
    query: &RecallQuery,
    as_of: Option<i64>,
    scored: &mut Vec<ScoredEntry<MemoryEntry>>,
) -> Result<()> {
    let Some(query_vector) = &query.query_vector else {
        return Ok(());
    };
    let seen: std::collections::HashSet<String> =
        scored.iter().map(|s| s.entry.id.to_string()).collect();
    for stored in scan_all_entries(store)? {
        let entry = &stored.entry;
        if seen.contains(&entry.id.to_string()) || !entry_passes_filters(entry, &query.tags, as_of)
        {
            continue;
        }
        let Some(embed) = &entry.embedding else {
            continue;
        };
        if embed.is_empty() || embed.len() != query_vector.len() {
            continue;
        }
        let cosine = cosine_similarity(embed, query_vector);
        if cosine < VECTOR_FLOOR {
            continue;
        }
        let score = score_hit_with_vector(
            0.0,
            entry.confidence,
            entry.last_used_at,
            tag_overlap(&entry.tags, &query.tags),
            query,
            Some(cosine),
        );
        scored.push(ScoredEntry {
            entry: entry.clone(),
            score,
            bm25: None,
            cosine: Some(cosine),
        });
    }
    Ok(())
}
