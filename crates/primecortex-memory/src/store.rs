//! SQLite-backed memory store: hybrid recall (FTS5 + recency + confidence,
//! optionally mixed with embedding cosine similarity), dedup-on-upsert,
//! decay, tag filtering and the knowledge-graph edges.
//!
//! Embeddings: the optional `embedding_json` column holds one JSON float
//! array per entry (`MemoryEntry::embedding`). It is populated by
//! [`MemoryStore::backfill_embeddings`] (or directly via `upsert` with an
//! embedding attached) and read by hybrid recall: when the query carries
//! a vector and [`RankWeights::vector`] is positive, cosine similarity
//! mixes into the score and strong vector hits surface even without an
//! FTS match. Without a query vector (or a zero vector weight) recall is
//! exactly the FTS/confidence/recency hybrid — unchanged.
//!
//! Storage notes:
//! - `memory_entries` is the source of truth. `memory_fts` is an external-
//!   content FTS5 index kept in sync by AFTER INSERT/UPDATE/DELETE triggers
//!   (the scaffold synced manually; triggers make every path — upsert,
//!   dedup-merge, decay — consistent by construction).
//! - `normalized_text` + a partial unique index implement dedup: a second
//!   upsert of the same normalized text + kind merges into the existing row
//!   (confidence boost) instead of duplicating it.
//! - Existing scaffold databases migrate in place: `open` adds missing
//!   columns/indexes/tables idempotently, then backfills + dedupes.

use crate::graph::{Relation, RelationKind};
use crate::rank::{
    RecallQuery, ScoredEntry, contradiction_decay_factor, cosine_similarity, fts_match_query,
    normalize_bm25, normalize_text, passes_tag_filter, rescore_with_graph, score_hit_with_vector,
    tag_overlap, texts_contradict,
};
use primecortex_provider::embeddings::Embedder;
use primecortex_types::{MemoryEntry, MemoryKind, PrimeCortexError, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashSet;
use std::path::Path;

/// Confidence gained when a duplicate upsert merges into an existing entry.
pub const DEDUP_BOOST: f32 = 0.08;
/// Confidence gained per explicit [`MemoryStore::reinforce`].
pub const REINFORCE_STEP: f32 = 0.05;
/// Default candidate pool for hybrid recall before the caller's `limit` cut.
const CANDIDATE_CAP: usize = 500;
/// Minimum cosine for a vector-only hit (no FTS match) to surface in
/// hybrid recall. Below this the entry stays out — a weak vector
/// resemblance must not crowd out real text matches.
const VECTOR_FLOOR: f32 = 0.35;

/// Local-first memory store.
pub struct MemoryStore {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_entries (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    normalized_text TEXT NOT NULL DEFAULT '',
    tags_json TEXT NOT NULL DEFAULT '[]',
    confidence REAL NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL,
    embedding_json TEXT,
    importance INTEGER,
    insight_count INTEGER
);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts
    USING fts5(id UNINDEXED, text, content='memory_entries', content_rowid='rowid');
CREATE TABLE IF NOT EXISTS memory_relations (
    entry_id TEXT NOT NULL,
    relation TEXT NOT NULL,
    target_id TEXT NOT NULL,
    weight REAL NOT NULL DEFAULT 1.0,
    PRIMARY KEY (entry_id, relation, target_id)
);
CREATE INDEX IF NOT EXISTS idx_memory_relations_target
    ON memory_relations (target_id);
";

const TRIGGERS: &str = "
CREATE TRIGGER IF NOT EXISTS memory_entries_ai AFTER INSERT ON memory_entries BEGIN
    INSERT INTO memory_fts(rowid, id, text) VALUES (new.rowid, new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS memory_entries_au AFTER UPDATE ON memory_entries BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, id, text) VALUES ('delete', old.rowid, old.id, old.text);
    INSERT INTO memory_fts(rowid, id, text) VALUES (new.rowid, new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS memory_entries_ad AFTER DELETE ON memory_entries BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, id, text) VALUES ('delete', old.rowid, old.id, old.text);
END;
";

impl MemoryStore {
    /// Open (creating if needed) the store at `path`, or in-memory for `:memory:`.
    ///
    /// Migration is idempotent: missing columns/indexes/tables are added,
    /// `normalized_text` is backfilled for pre-existing rows, FTS is rebuilt
    /// once (so trigger-era rows and scaffold-era rows share one index), and
    /// legacy duplicates merge under the same rule as [`MemoryStore::upsert`].
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn =
            Connection::open(path).map_err(|e| PrimeCortexError::Storage(format!("open: {e}")))?;
        conn.execute_batch(SCHEMA)
            .map_err(|e| PrimeCortexError::Storage(format!("schema: {e}")))?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// An ephemeral in-memory store (tests, evals).
    pub fn in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    fn migrate(&self) -> Result<()> {
        // Column added after the scaffold schema; ADD COLUMN is a no-op-safe
        // way to evolve existing files (duplicate-column errors are ignored
        // only for this exact column).
        match self.conn.execute(
            "ALTER TABLE memory_entries ADD COLUMN normalized_text TEXT NOT NULL DEFAULT ''",
            [],
        ) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("duplicate column") => {}
            Err(e) => return Err(storage(e)),
        }
        // Optional embedding vector (added with the Embedder wave); NULL
        // for every pre-existing row — backfill fills it lazily.
        match self.conn.execute(
            "ALTER TABLE memory_entries ADD COLUMN embedding_json TEXT",
            [],
        ) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("duplicate column") => {}
            Err(e) => return Err(storage(e)),
        }
        // Importance (Generative Agents) + insight_count (ExpeL), NULL for legacy rows.
        for stmt in [
            "ALTER TABLE memory_entries ADD COLUMN importance INTEGER",
            "ALTER TABLE memory_entries ADD COLUMN insight_count INTEGER",
        ] {
            match self.conn.execute(stmt, []) {
                Ok(_) => {}
                Err(e) if e.to_string().contains("duplicate column") => {}
                Err(e) => return Err(storage(e)),
            }
        }
        // Backfill rows written before normalized_text existed.
        let mut stmt = self
            .conn
            .prepare("SELECT id, text FROM memory_entries WHERE normalized_text = ''")
            .map_err(storage)?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;
        drop(stmt);
        for (id, text) in rows {
            self.conn
                .execute(
                    "UPDATE memory_entries SET normalized_text = ?1 WHERE id = ?2",
                    params![normalize_text(&text), id],
                )
                .map_err(storage)?;
        }
        self.conn
            .execute_batch(TRIGGERS)
            .map_err(|e| PrimeCortexError::Storage(format!("triggers: {e}")))?;
        // One rebuild unifies rows indexed by the old manual path with rows
        // the triggers will index from now on.
        self.conn
            .execute("INSERT INTO memory_fts(memory_fts) VALUES ('rebuild')", [])
            .map_err(storage)?;
        self.dedupe_existing()?;
        self.conn
            .execute_batch(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_memory_dedup
                 ON memory_entries (kind, normalized_text)
                 WHERE normalized_text <> '';",
            )
            .map_err(|e| PrimeCortexError::Storage(format!("dedup index: {e}")))?;
        Ok(())
    }

    /// Merge pre-existing duplicate (kind, normalized text) rows: the most
    /// recently used row survives with max confidence + boost; relations of
    /// merged rows are re-pointed at the survivor.
    fn dedupe_existing(&self) -> Result<()> {
        // Iterate dup groups until none remain (bounded: groups shrink by >=1).
        for _ in 0..10_000 {
            let group: Option<(String, String)> = self
                .conn
                .query_row(
                    "SELECT kind, normalized_text FROM memory_entries
                     WHERE normalized_text <> ''
                     GROUP BY kind, normalized_text HAVING COUNT(*) > 1 LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(storage)?;
            let Some((kind, norm)) = group else { break };
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, confidence, last_used_at, created_at FROM memory_entries
                     WHERE kind = ?1 AND normalized_text = ?2
                     ORDER BY last_used_at DESC, confidence DESC, rowid DESC",
                )
                .map_err(storage)?;
            let members: Vec<(String, f64, i64, i64)> = stmt
                .query_map(params![kind, norm], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage)?;
            drop(stmt);
            let Some((keep_id, keep_conf, keep_used, keep_created)) = members.first() else {
                break;
            };
            let keep_id = keep_id.clone();
            let mut merged_conf = *keep_conf;
            let mut merged_used = *keep_used;
            let mut merged_created = *keep_created;
            for (mid, mconf, mused, mcreated) in &members[1..] {
                merged_conf = merged_conf.max(*mconf);
                merged_used = merged_used.max(*mused);
                merged_created = merged_created.min(*mcreated);
                // Re-point each edge individually: a bulk UPDATE can violate
                // the relation PK when the survivor already has the same
                // (relation, other-end) edge. Colliding edges keep the
                // stronger weight instead of failing the migration.
                let outgoing: Vec<(String, String, f64)> = {
                    let mut s = self
                        .conn
                        .prepare(
                            "SELECT relation, target_id, weight FROM memory_relations WHERE entry_id = ?1",
                        )
                        .map_err(storage)?;
                    s.query_map(params![mid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                        .map_err(storage)?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(storage)?
                };
                for (rel, tgt, w) in outgoing {
                    let tgt = if tgt == *mid { keep_id.clone() } else { tgt };
                    if tgt == keep_id {
                        continue; // would become a self-edge on the survivor
                    }
                    let existing: Option<f64> = self
                        .conn
                        .query_row(
                            "SELECT weight FROM memory_relations
                             WHERE entry_id = ?1 AND relation = ?2 AND target_id = ?3",
                            params![keep_id, rel, tgt],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage)?;
                    let best = existing.map_or(w, |e| e.max(w));
                    self.conn
                        .execute(
                            "INSERT OR REPLACE INTO memory_relations (entry_id, relation, target_id, weight)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![keep_id, rel, tgt, best],
                        )
                        .map_err(storage)?;
                }
                self.conn
                    .execute(
                        "DELETE FROM memory_relations WHERE entry_id = ?1",
                        params![mid],
                    )
                    .map_err(storage)?;
                let incoming: Vec<(String, String, f64)> = {
                    let mut s = self
                        .conn
                        .prepare(
                            "SELECT entry_id, relation, weight FROM memory_relations WHERE target_id = ?1",
                        )
                        .map_err(storage)?;
                    s.query_map(params![mid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                        .map_err(storage)?
                        .collect::<std::result::Result<Vec<_>, _>>()
                        .map_err(storage)?
                };
                for (src, rel, w) in incoming {
                    if src == keep_id || src == *mid {
                        continue; // survivor self-edge or the merged row itself
                    }
                    let existing: Option<f64> = self
                        .conn
                        .query_row(
                            "SELECT weight FROM memory_relations
                             WHERE entry_id = ?1 AND relation = ?2 AND target_id = ?3",
                            params![src, rel, keep_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage)?;
                    let best = existing.map_or(w, |e| e.max(w));
                    self.conn
                        .execute(
                            "INSERT OR REPLACE INTO memory_relations (entry_id, relation, target_id, weight)
                             VALUES (?1, ?2, ?3, ?4)",
                            params![src, rel, keep_id, best],
                        )
                        .map_err(storage)?;
                }
                self.conn
                    .execute(
                        "DELETE FROM memory_relations WHERE target_id = ?1",
                        params![mid],
                    )
                    .map_err(storage)?;
                self.conn
                    .execute("DELETE FROM memory_entries WHERE id = ?1", params![mid])
                    .map_err(storage)?;
            }
            let _ = self.conn.execute(
                "DELETE FROM memory_relations WHERE entry_id = target_id",
                [],
            );
            let boosted = (merged_conf as f32 + DEDUP_BOOST).min(1.0);
            self.conn
                .execute(
                    "UPDATE memory_entries SET confidence = ?1, last_used_at = ?2, created_at = ?3 WHERE id = ?4",
                    params![f64::from(boosted), merged_used, merged_created, keep_id],
                )
                .map_err(storage)?;
        }
        Ok(())
    }

    /// Insert an entry, or merge it into an existing one when another entry
    /// already carries the same normalized text + kind. A merge keeps the
    /// existing id, takes `max(confidence)` plus [`DEDUP_BOOST`] (capped at
    /// 1.0), unions the tags, and refreshes `last_used_at` — recurrence is
    /// evidence, not a duplicate row. Entries whose text normalizes to empty
    /// never dedup. Re-upserting the *same id* is a plain replace.
    ///
    /// Returns the id of the row that now holds the entry.
    pub fn upsert(&self, entry: &MemoryEntry) -> Result<String> {
        let tags = serde_json::to_string(&entry.tags)?;
        let embedding_json = match &entry.embedding {
            Some(v) => Some(serde_json::to_string(v)?),
            None => None,
        };
        let norm = normalize_text(&entry.text);
        let kind = kind_str(entry.kind);
        if !norm.is_empty() {
            let existing: Option<(String, f64, String, Option<String>)> = self
                .conn
                .query_row(
                    "SELECT id, confidence, tags_json, embedding_json FROM memory_entries
                     WHERE kind = ?1 AND normalized_text = ?2 AND id <> ?3",
                    params![kind, norm, entry.id.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(storage)?;
            if let Some((keep_id, keep_conf, keep_tags_json, keep_embedding)) = existing {
                let mut merged_tags: Vec<String> =
                    serde_json::from_str(&keep_tags_json).unwrap_or_default();
                for t in &entry.tags {
                    if !merged_tags.iter().any(|m| m.eq_ignore_ascii_case(t)) {
                        merged_tags.push(t.clone());
                    }
                }
                let merged_tags_json = serde_json::to_string(&merged_tags)?;
                let boosted = (keep_conf as f32).max(entry.confidence) + DEDUP_BOOST;
                // Keep the survivor's vector unless the incoming entry
                // actually carries one (a re-upsert without an embedding
                // must not wipe a backfilled vector).
                let merged_embedding = embedding_json.clone().or(keep_embedding);
                self.conn
                    .execute(
                        "UPDATE memory_entries
                         SET confidence = ?1, tags_json = ?2, last_used_at = ?3, text = ?4, embedding_json = ?5
                         WHERE id = ?6",
                        params![
                            f64::from(boosted.min(1.0)),
                            merged_tags_json,
                            entry.last_used_at,
                            entry.text,
                            merged_embedding,
                            keep_id,
                        ],
                    )
                    .map_err(storage)?;
                // If the caller carried a different id, retire that stray row
                // so the dedup key stays unique.
                self.conn
                    .execute(
                        "DELETE FROM memory_entries WHERE id = ?1 AND id <> ?2",
                        params![entry.id.to_string(), keep_id],
                    )
                    .map_err(storage)?;
                return Ok(keep_id);
            }
        }
        self.conn
            .execute(
                "INSERT OR REPLACE INTO memory_entries
                    (id, kind, text, normalized_text, tags_json, confidence, created_at, last_used_at, embedding_json, importance, insight_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    entry.id.to_string(),
                    kind,
                    entry.text,
                    norm,
                    tags,
                    f64::from(entry.confidence),
                    entry.created_at,
                    entry.last_used_at,
                    embedding_json,
                    entry.importance.map(i64::from),
                    entry.insight_count.map(i64::from),
                ],
            )
            .map_err(storage)?;
        Ok(entry.id.to_string())
    }

    /// Hybrid recall: FTS5 relevance + recency + confidence (+ tag overlap
    /// + optional embedding cosine), combined by [`RecallQuery`] weights
    ///   and sorted by total score.
    ///
    /// - Non-empty query: FTS5 MATCH candidates ranked by the hybrid
    ///   score. With a query vector (`query.query_vector`) and a positive
    ///   `weights.vector`, cosine similarity mixes in and strong
    ///   vector-only hits (cosine >= [`VECTOR_FLOOR`]) that FTS missed are
    ///   merged in (their text term is 0.0 — they ranked on vectors only).
    /// - Empty query: all entries ranked by score (text term neutral 1.0);
    ///   a query vector still mixes in when configured.
    /// - Tag filter: entries must carry at least one of `query.tags`.
    ///   Applies to vector-only hits too.
    /// - `limit` caps the returned list (clamped to 1..=100).
    ///
    /// Without a query vector (or with `weights.vector == 0.0`) behavior
    /// is exactly the pre-vector FTS hybrid.
    pub fn recall_scored(
        &self,
        query: &RecallQuery,
        limit: usize,
    ) -> Result<Vec<ScoredEntry<MemoryEntry>>> {
        let limit = limit.clamp(1, 100);
        let cap = i64::try_from(CANDIDATE_CAP.max(limit)).unwrap_or(500);
        let vector_active = query.weights.vector > 0.0 && query.query_vector.is_some();
        let mut scored: Vec<ScoredEntry<MemoryEntry>> = match fts_match_query(&query.query) {
            Some(match_expr) => {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT e.id, e.kind, e.text, e.tags_json, e.confidence, e.created_at, e.last_used_at, bm25(memory_fts), e.embedding_json, e.importance, e.insight_count
                         FROM memory_fts JOIN memory_entries e ON e.id = memory_fts.id
                         WHERE memory_fts MATCH ?1
                         ORDER BY bm25(memory_fts) ASC LIMIT ?2",
                    )
                    .map_err(storage)?;
                let rows = stmt
                    .query_map(params![match_expr, cap], map_scored_row)
                    .map_err(storage)?;
                let mut raw: Vec<(MemoryEntry, f64)> = Vec::new();
                for r in rows {
                    let scored_row = r.map_err(storage)?;
                    if passes_tag_filter(&scored_row.entry.tags, &query.tags) {
                        // map_scored_row always sets bm25 = Some(..) for
                        // FTS-path rows; the unwrap_or keeps this total.
                        raw.push((scored_row.entry, scored_row.bm25.unwrap_or(0.0)));
                    }
                }
                let rels = normalize_bm25(&raw.iter().map(|(_, b)| *b).collect::<Vec<_>>());
                raw.into_iter()
                    .zip(rels)
                    .map(|((entry, bm), rel)| {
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
                            bm25: Some(bm),
                            cosine,
                        }
                    })
                    .collect()
            }
            None => {
                let mut stmt = self
                    .conn
                    .prepare(
                        "SELECT id, kind, text, tags_json, confidence, created_at, last_used_at, embedding_json, importance, insight_count
                         FROM memory_entries ORDER BY last_used_at DESC LIMIT ?1",
                    )
                    .map_err(storage)?;
                let rows = stmt
                    .query_map(params![cap], map_row_with_embedding)
                    .map_err(storage)?;
                let mut out = Vec::new();
                for r in rows {
                    let entry = row_to_entry(r.map_err(storage)?)?;
                    if !passes_tag_filter(&entry.tags, &query.tags) {
                        continue;
                    }
                    let cosine = entry_cosine(&entry, query);
                    let score = score_hit_with_vector(
                        1.0,
                        entry.confidence,
                        entry.last_used_at,
                        tag_overlap(&entry.tags, &query.tags),
                        query,
                        cosine,
                    );
                    out.push(ScoredEntry {
                        entry,
                        score,
                        bm25: None,
                        cosine,
                    });
                }
                out
            }
        };
        if vector_active {
            self.merge_vector_only_hits(query, &mut scored)?;
        }
        // Graph expansion + contradiction decay (default-on via
        // `weights.graph > 0.0`; with no edges and no contradicting
        // newer entries every score is bit-identical to before).
        if query.weights.graph > 0.0 {
            self.apply_graph_and_contradictions(query, &mut scored)?;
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

    /// Compatibility wrapper: ranked entries only (no scores), using the
    /// default weights evaluated now. Kept so existing callers keep working.
    /// No vector signal (weights.vector = 0.0): exactly the FTS hybrid.
    pub fn recall(&self, query: &str, limit: usize) -> Result<Vec<MemoryEntry>> {
        let now = chrono::Utc::now().timestamp();
        let q = RecallQuery::at(query, now);
        Ok(self
            .recall_scored(&q, limit)?
            .into_iter()
            .map(|s| s.entry)
            .collect())
    }

    /// 1-hop graph expansion + contradiction decay over an already
    /// scored candidate set (seeds).
    ///
    /// - Seeds keep their scores except for contradiction decay (below).
    /// - Every 1-hop neighbour of a seed that passes the tag filter
    ///   joins the candidate set with `graph = max_edge_weight ×
    ///   best-seed text relevance` and `text = 0.0` (same convention as
    ///   vector-only hits). Neighbours already present get the graph
    ///   bonus added to their `parts.graph` (max, not sum).
    /// - Contradiction decay: for each candidate, count *newer*
    ///   entries (by `last_used_at`, tie-break `created_at`) with
    ///   opposite polarity and ≥2 shared content tokens (see
    ///   [`crate::rank::texts_contradict`], honestly a heuristic).
    ///   The candidate's effective confidence is multiplied by
    ///   [`contradiction_decay_factor`] in the score (the stored row
    ///   is untouched). The pool is the full store (capped), not just
    ///   the seeds, so an older fact decays even when its contradictor
    ///   did not match the query text.
    /// - No edges + no contradictors => every score unchanged
    ///   (bit-stable): `graph` stays 0.0 and confidence is re-scored
    ///   with factor 1.0, which reproduces the original float exactly
    ///   for the terms that were already there.
    fn apply_graph_and_contradictions(
        &self,
        query: &RecallQuery,
        scored: &mut Vec<ScoredEntry<MemoryEntry>>,
    ) -> Result<()> {
        if scored.is_empty() {
            return Ok(());
        }
        // --- contradiction decay over the full store (bounded) ---
        let mut pool: Vec<MemoryEntry> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, kind, text, tags_json, confidence, created_at, last_used_at, embedding_json, importance, insight_count
                     FROM memory_entries ORDER BY last_used_at DESC LIMIT ?1",
                )
                .map_err(storage)?;
            let cap = i64::try_from(CANDIDATE_CAP).unwrap_or(500);
            let rows = stmt
                .query_map(params![cap], map_row_with_embedding)
                .map_err(storage)?;
            for r in rows {
                pool.push(row_to_entry(r.map_err(storage)?)?);
            }
        }
        let decay_for = |entry: &MemoryEntry| -> f32 {
            let mut contradictors = 0usize;
            for other in &pool {
                if other.id == entry.id {
                    continue;
                }
                let newer = other.last_used_at > entry.last_used_at
                    || (other.last_used_at == entry.last_used_at
                        && other.created_at > entry.created_at);
                if newer && texts_contradict(&entry.text, &other.text) {
                    contradictors += 1;
                }
            }
            contradiction_decay_factor(contradictors)
        };
        for hit in scored.iter_mut() {
            let factor = decay_for(&hit.entry);
            if factor < 1.0 {
                hit.score = rescore_with_graph(
                    hit.score,
                    hit.score.graph,
                    hit.score.confidence * factor,
                    &query.weights,
                );
            }
        }

        // --- 1-hop neighbours of the seeds ---
        let seed_relevance: std::collections::HashMap<String, f32> = scored
            .iter()
            .map(|s| (s.entry.id.to_string(), s.score.text.max(s.score.total)))
            .collect();
        let mut bonuses: std::collections::HashMap<String, f32> = std::collections::HashMap::new();
        for (seed_id, relevance) in &seed_relevance {
            let incoming = self.query_relations(
                "SELECT entry_id, relation, target_id, weight FROM memory_relations
                 WHERE target_id = ?1",
                params![seed_id],
            )?;
            for rel in incoming {
                let bonus = rel.weight.clamp(0.0, 1.0) * relevance;
                let slot = bonuses.entry(rel.entry_id).or_insert(0.0);
                if bonus > *slot {
                    *slot = bonus;
                }
            }
            let outgoing = self.query_relations(
                "SELECT entry_id, relation, target_id, weight FROM memory_relations
                 WHERE entry_id = ?1",
                params![seed_id],
            )?;
            for rel in outgoing {
                let bonus = rel.weight.clamp(0.0, 1.0) * relevance;
                let slot = bonuses.entry(rel.target_id).or_insert(0.0);
                if bonus > *slot {
                    *slot = bonus;
                }
            }
        }
        if bonuses.is_empty() {
            return Ok(());
        }
        let present: HashSet<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
        for hit in scored.iter_mut() {
            let id = hit.entry.id.to_string();
            if let Some(bonus) = bonuses.get(&id).copied() {
                let merged = hit.score.graph.max(bonus);
                hit.score =
                    rescore_with_graph(hit.score, merged, hit.score.confidence, &query.weights);
            }
        }
        for (neighbour_id, bonus) in bonuses {
            if present.contains(&neighbour_id) {
                continue;
            }
            let Some(entry) = self.get(&neighbour_id)? else {
                continue;
            };
            if !passes_tag_filter(&entry.tags, &query.tags) {
                continue;
            }
            let factor = decay_for(&entry);
            let effective = entry.confidence * factor;
            let mut score = score_hit_with_vector(
                0.0,
                effective,
                entry.last_used_at,
                tag_overlap(&entry.tags, &query.tags),
                query,
                None,
            );
            score = rescore_with_graph(score, bonus, effective, &query.weights);
            scored.push(ScoredEntry {
                entry,
                score,
                bm25: None,
                cosine: None,
            });
        }
        Ok(())
    }

    /// Merge entries that FTS did not return but whose embedding cosine
    /// against the query vector clears [`VECTOR_FLOOR`]. Their text term
    /// is 0.0 (no FTS match), so they rank below comparable text hits but
    /// can still surface when the vocabulary differs from the query.
    fn merge_vector_only_hits(
        &self,
        query: &RecallQuery,
        scored: &mut Vec<ScoredEntry<MemoryEntry>>,
    ) -> Result<()> {
        let Some(query_vector) = &query.query_vector else {
            return Ok(());
        };
        let seen: HashSet<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, kind, text, tags_json, confidence, created_at, last_used_at, embedding_json, importance, insight_count
                 FROM memory_entries
                 WHERE embedding_json IS NOT NULL AND embedding_json <> ''",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map([], map_row_with_embedding)
            .map_err(storage)?;
        for r in rows {
            let entry = row_to_entry(r.map_err(storage)?)?;
            if seen.contains(&entry.id.to_string()) {
                continue;
            }
            if !passes_tag_filter(&entry.tags, &query.tags) {
                continue;
            }
            let Some(embed) = &entry.embedding else {
                continue;
            };
            if embed.len() != query_vector.len() {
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
                entry,
                score,
                bm25: None,
                cosine: Some(cosine),
            });
        }
        Ok(())
    }

    /// Embed every entry that has no stored vector yet (and refresh
    /// entries whose embedding dimension differs from the embedder's)
    /// and persist the vectors. Returns how many rows were (re)embedded.
    ///
    /// Embedder failures abort the backfill with the provider error —
    /// a loud failure beats silently writing partial vectors. Entries
    /// already carrying a matching-dimension vector are left alone.
    pub async fn backfill_embeddings(&self, embedder: &dyn Embedder) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, text, embedding_json FROM memory_entries ORDER BY rowid")
            .map_err(storage)?;
        let rows: Vec<(String, String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;
        drop(stmt);
        let want_dim = embedder.dimension();
        let mut done = 0usize;
        for (id, text, embedding_json) in rows {
            let current: Option<Vec<f32>> = embedding_json
                .as_deref()
                .and_then(|j| serde_json::from_str(j).ok());
            if let Some(vec) = &current
                && (want_dim == 0 || vec.len() == want_dim)
            {
                continue;
            }
            let vector = embedder.embed(&text).await?;
            let json = serde_json::to_string(&vector)?;
            self.conn
                .execute(
                    "UPDATE memory_entries SET embedding_json = ?1 WHERE id = ?2",
                    params![json, id],
                )
                .map_err(storage)?;
            done += 1;
        }
        Ok(done)
    }

    /// Reinforce an entry after successful reuse (raises confidence, bumps time).
    pub fn reinforce(&self, id: &str) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn
            .execute(
                "UPDATE memory_entries SET confidence = MIN(1.0, confidence + ?1), last_used_at = ?2 WHERE id = ?3",
                params![f64::from(REINFORCE_STEP), now, id],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Decay stale entries in place: every entry not used for at least
    /// `min_age_secs` gets its stored confidence multiplied by the recency
    /// decay factor (floored at `floor`). Returns how many rows changed.
    ///
    /// Ranking already discounts age via the recency term; this is the
    /// persisted counterpart for long-term hygiene (curator-style).
    pub fn decay_stale(
        &self,
        now: i64,
        half_life_secs: i64,
        min_age_secs: i64,
        floor: f32,
    ) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, confidence, last_used_at FROM memory_entries WHERE last_used_at < ?1",
            )
            .map_err(storage)?;
        let rows: Vec<(String, f64, i64)> = stmt
            .query_map(params![now - min_age_secs], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;
        drop(stmt);
        let mut changed = 0usize;
        for (id, conf, used) in rows {
            let factor = crate::rank::decay_factor(now - used, half_life_secs, floor);
            if factor >= 0.999 {
                continue;
            }
            let next = ((conf as f32) * factor).clamp(0.0, 1.0);
            self.conn
                .execute(
                    "UPDATE memory_entries SET confidence = ?1 WHERE id = ?2",
                    params![f64::from(next), id],
                )
                .map_err(storage)?;
            changed += 1;
        }
        Ok(changed)
    }

    /// Fetch one entry by id.
    pub fn get(&self, id: &str) -> Result<Option<MemoryEntry>> {
        let row = self
            .conn
            .query_row(
                "SELECT id, kind, text, tags_json, confidence, created_at, last_used_at, embedding_json, importance, insight_count
                 FROM memory_entries WHERE id = ?1",
                params![id],
                map_row_with_embedding,
            )
            .optional()
            .map_err(storage)?;
        match row {
            Some(r) => Ok(Some(row_to_entry(r)?)),
            None => Ok(None),
        }
    }

    /// Add (or replace) a knowledge-graph edge. Both endpoints must exist;
    /// self-edges are rejected. Re-adding the same edge replaces its weight.
    pub fn add_relation(
        &self,
        entry_id: &str,
        relation: RelationKind,
        target_id: &str,
        weight: f32,
    ) -> Result<()> {
        if entry_id == target_id {
            return Err(PrimeCortexError::InvalidInput(
                "memory relation must not be a self-edge".into(),
            ));
        }
        for endpoint in [entry_id, target_id] {
            let exists: i64 = self
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM memory_entries WHERE id = ?1",
                    params![endpoint],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if exists == 0 {
                return Err(PrimeCortexError::NotFound(format!(
                    "memory entry not found: {endpoint}"
                )));
            }
        }
        self.conn
            .execute(
                "INSERT OR REPLACE INTO memory_relations (entry_id, relation, target_id, weight)
                 VALUES (?1, ?2, ?3, ?4)",
                params![entry_id, relation.as_str(), target_id, f64::from(weight)],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Remove one edge. Returns whether an edge was deleted.
    pub fn remove_relation(
        &self,
        entry_id: &str,
        relation: RelationKind,
        target_id: &str,
    ) -> Result<bool> {
        let n = self
            .conn
            .execute(
                "DELETE FROM memory_relations WHERE entry_id = ?1 AND relation = ?2 AND target_id = ?3",
                params![entry_id, relation.as_str(), target_id],
            )
            .map_err(storage)?;
        Ok(n > 0)
    }

    /// All outgoing edges of one entry, ordered by relation then target.
    pub fn relations_of(&self, entry_id: &str) -> Result<Vec<Relation>> {
        self.query_relations(
            "SELECT entry_id, relation, target_id, weight FROM memory_relations
             WHERE entry_id = ?1 ORDER BY relation, target_id",
            params![entry_id],
        )
    }

    /// All incoming edges pointing at one entry.
    pub fn relations_to(&self, target_id: &str) -> Result<Vec<Relation>> {
        self.query_relations(
            "SELECT entry_id, relation, target_id, weight FROM memory_relations
             WHERE target_id = ?1 ORDER BY relation, entry_id",
            params![target_id],
        )
    }

    /// All edges of one kind (e.g. every `contradicts` edge), weight-desc.
    pub fn relations_by_kind(&self, relation: RelationKind) -> Result<Vec<Relation>> {
        self.query_relations(
            "SELECT entry_id, relation, target_id, weight FROM memory_relations
             WHERE relation = ?1 ORDER BY weight DESC, entry_id, target_id",
            params![relation.as_str()],
        )
    }

    fn query_relations(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Relation>> {
        let mut stmt = self.conn.prepare(sql).map_err(storage)?;
        let rows = stmt.query_map(params, map_relation).map_err(storage)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(storage)?);
        }
        Ok(out)
    }

    /// Delete one entry (and its edges). Returns whether a row existed.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let n = self
            .conn
            .execute("DELETE FROM memory_entries WHERE id = ?1", params![id])
            .map_err(storage)?;
        let _ = self
            .conn
            .execute(
                "DELETE FROM memory_relations WHERE entry_id = ?1 OR target_id = ?1",
                params![id],
            )
            .map_err(storage)?;
        Ok(n > 0)
    }

    /// Newest `limit` entries (Generative-Agents memory stream order:
    /// most recently used first). Used by reflection triggers.
    pub fn recent_entries(&self, limit: usize) -> Result<Vec<MemoryEntry>> {
        let q = crate::rank::RecallQuery::at("", chrono::Utc::now().timestamp());
        let scored = self.recall_scored(&q, limit.clamp(1, 100))?;
        Ok(scored.into_iter().map(|s| s.entry).collect())
    }

    /// Number of stored entries.
    pub fn len(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM memory_entries", [], |r| r.get(0))
            .map_err(storage)?;
        Ok(n.max(0) as usize)
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

fn storage(e: rusqlite::Error) -> PrimeCortexError {
    PrimeCortexError::Storage(e.to_string())
}

type MemoryRow = (
    String,
    String,
    String,
    String,
    f64,
    i64,
    i64,
    Option<String>,
    Option<i64>,
    Option<i64>,
);

fn map_row_with_embedding(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn parse_embedding_json(raw: &Option<String>) -> Option<Vec<f32>> {
    let text = raw.as_deref()?;
    if text.is_empty() {
        return None;
    }
    serde_json::from_str(text).ok()
}

/// Cosine of `entry` against the query's vector, when both exist and the
/// dimensions match; `None` otherwise (the vector term then scores 0.0
/// and the entry is never a vector-only hit).
fn entry_cosine(entry: &MemoryEntry, query: &RecallQuery) -> Option<f32> {
    let embed = entry.embedding.as_ref()?;
    let query_vector = query.query_vector.as_ref()?;
    if embed.is_empty() || embed.len() != query_vector.len() {
        return None;
    }
    Some(cosine_similarity(embed, query_vector))
}

fn map_scored_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScoredEntry<MemoryEntry>> {
    let id: String = row.get(0)?;
    let kind: String = row.get(1)?;
    let text: String = row.get(2)?;
    let tags_json: String = row.get(3)?;
    let conf: f64 = row.get(4)?;
    let created: i64 = row.get(5)?;
    let used: i64 = row.get(6)?;
    let bm25: f64 = row.get(7)?;
    let embedding_json: Option<String> = row.get(8)?;
    let importance: Option<i64> = row.get(9)?;
    let insight_count: Option<i64> = row.get(10)?;
    let entry = MemoryEntry {
        id: id.parse().map_err(|_| rusqlite::Error::InvalidQuery)?,
        kind: kind_from_str(&kind),
        text,
        tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        confidence: conf as f32,
        created_at: created,
        last_used_at: used,
        embedding: parse_embedding_json(&embedding_json),
        importance: importance.and_then(|v| i32::try_from(v).ok()),
        insight_count: insight_count.and_then(|v| i32::try_from(v).ok()),
    };
    Ok(ScoredEntry {
        entry,
        score: crate::rank::ScoreParts {
            text: 0.0,
            recency: 0.0,
            confidence: 0.0,
            tag: 0.0,
            vector: 0.0,
            graph: 0.0,
            total: 0.0,
        },
        bm25: Some(bm25),
        cosine: None,
    })
}

fn map_relation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Relation> {
    let entry_id: String = row.get(0)?;
    let relation: String = row.get(1)?;
    let target_id: String = row.get(2)?;
    let weight: f64 = row.get(3)?;
    Ok(Relation {
        entry_id,
        relation: RelationKind::from_str_lossy(&relation),
        target_id,
        weight: weight as f32,
    })
}

fn row_to_entry(
    (id, kind, text, tags_json, conf, created, used, embedding_json, importance, insight_count): MemoryRow,
) -> Result<MemoryEntry> {
    Ok(MemoryEntry {
        id: id
            .parse()
            .map_err(|_| PrimeCortexError::Storage("corrupt memory id".into()))?,
        kind: kind_from_str(&kind),
        text,
        tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        confidence: conf as f32,
        created_at: created,
        last_used_at: used,
        embedding: parse_embedding_json(&embedding_json),
        importance: importance.and_then(|v| i32::try_from(v).ok()),
        insight_count: insight_count.and_then(|v| i32::try_from(v).ok()),
    })
}

fn kind_str(k: MemoryKind) -> &'static str {
    match k {
        MemoryKind::Fact => "fact",
        MemoryKind::Preference => "preference",
        MemoryKind::Lesson => "lesson",
        MemoryKind::Procedure => "procedure",
        MemoryKind::Insight => "insight",
    }
}

fn kind_from_str(s: &str) -> MemoryKind {
    match s {
        "preference" => MemoryKind::Preference,
        "lesson" => MemoryKind::Lesson,
        "procedure" => MemoryKind::Procedure,
        "insight" => MemoryKind::Insight,
        _ => MemoryKind::Fact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rank::RankWeights;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn filler_store() -> MemoryStore {
        // Filler rows give bm25 a sane IDF so text relevance differentiates.
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..20 {
            let mut f = MemoryEntry::new(
                MemoryKind::Fact,
                format!("filler doc {i} gardening cooking travel music"),
            );
            f.confidence = 0.5;
            f.last_used_at = NOW;
            store.upsert(&f).expect("filler");
        }
        store
    }

    #[test]
    fn upsert_then_fts_recall_still_works() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&MemoryEntry::new(
                MemoryKind::Lesson,
                "always run cargo clippy before committing",
            ))
            .expect("upsert");
        store
            .upsert(&MemoryEntry::new(
                MemoryKind::Fact,
                "the workspace uses edition 2024",
            ))
            .expect("upsert");
        assert_eq!(store.len().expect("len"), 2);
        let hits = store.recall("clippy", 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("clippy"));
    }

    #[test]
    fn reinforce_raises_confidence() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = MemoryEntry::new(MemoryKind::Fact, "ephemeral");
        e.confidence = 0.5;
        let id = e.id.to_string();
        store.upsert(&e).expect("upsert");
        store.reinforce(&id).expect("reinforce");
        let hits = store.recall("", 5).expect("recall");
        assert!(hits[0].confidence > 0.5);
    }

    #[test]
    fn hybrid_ranking_prefers_relevant_fresh_confident() {
        let store = filler_store();
        // Strong text match (all three query terms), fresh, confident.
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        // Weak text match (one term), equally fresh/confident.
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("b");
        // Strong text match but stale and unconfident.
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback notes",
                0.1,
                NOW - 180 * DAY,
            ))
            .expect("c");
        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 3).expect("recall");
        assert_eq!(hits.len(), 3);
        assert_eq!(hits[0].entry.text, "database migration rollback plan");
        assert_eq!(hits[2].entry.confidence, 0.1);
        assert!(hits[0].score.total > hits[1].score.total);
        assert!(hits[1].score.total > hits[2].score.total);
        assert!(hits[0].score.text >= hits[1].score.text);
        assert!(hits[0].score.recency > hits[2].score.recency);
    }

    #[test]
    fn weights_can_make_recency_decide() {
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW - 180 * DAY,
            ))
            .expect("old strong");
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("fresh weak");
        // Text term disabled: freshness alone must flip the order.
        let mut query = RecallQuery::at("database migration rollback", NOW);
        query.weights = RankWeights {
            text: 0.0,
            recency: 1.0,
            confidence: 0.0,
            tag: 0.0,
            vector: 0.0,
            graph: 0.0,
        };
        let hits = store.recall_scored(&query, 2).expect("recall");
        assert_eq!(hits[0].entry.text, "database");
    }

    #[test]
    fn tag_filter_excludes_non_matching() {
        let store = MemoryStore::in_memory().expect("store");
        let mut a = entry(MemoryKind::Fact, "deploy uses blue green", 0.9, NOW);
        a.tags = vec!["project:example".into()];
        let mut b = entry(MemoryKind::Fact, "deploy checklist", 0.9, NOW);
        b.tags = vec!["project:other".into()];
        store.upsert(&a).expect("a");
        store.upsert(&b).expect("b");
        let mut query = RecallQuery::at("deploy", NOW);
        query.tags = vec!["project:example".into()];
        let hits = store.recall_scored(&query, 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.text, "deploy uses blue green");
        // Empty query + tag filter behaves the same way.
        let mut q2 = RecallQuery::at("", NOW);
        q2.tags = vec!["PROJECT:OTHER".into()];
        let hits2 = store.recall_scored(&q2, 5).expect("recall");
        assert_eq!(hits2.len(), 1);
    }

    #[test]
    fn dedup_merges_same_normalized_text_and_kind() {
        let store = MemoryStore::in_memory().expect("store");
        let first = entry(MemoryKind::Lesson, "Always run CLIPPY!", 0.5, NOW - DAY);
        let first_id = first.id.to_string();
        store.upsert(&first).expect("first");
        let mut dupe = entry(MemoryKind::Lesson, "always  run clippy", 0.6, NOW);
        dupe.tags = vec!["ci".into()];
        let kept = store.upsert(&dupe).expect("dupe");
        assert_eq!(kept, first_id, "merge must keep the surviving row id");
        assert_eq!(store.len().expect("len"), 1);
        let merged = store.get(&first_id).expect("get").expect("row");
        assert!(
            (merged.confidence - 0.68).abs() < 1e-6,
            "max(0.5,0.6)+0.08: {}",
            merged.confidence
        );
        assert_eq!(merged.last_used_at, NOW);
        assert_eq!(merged.tags, vec!["ci".to_owned()]);
        // Same text, different kind: NOT a duplicate.
        store
            .upsert(&entry(MemoryKind::Fact, "always run clippy", 0.5, NOW))
            .expect("other kind");
        assert_eq!(store.len().expect("len"), 2);
        // Text normalizing to empty never dedups.
        store
            .upsert(&entry(MemoryKind::Fact, "!!!", 0.5, NOW))
            .expect("bang1");
        store
            .upsert(&entry(MemoryKind::Fact, "???", 0.5, NOW))
            .expect("bang2");
        assert_eq!(store.len().expect("len"), 4);
    }

    #[test]
    fn decay_stale_lowers_old_confidence_only() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(MemoryKind::Fact, "fresh fact", 0.8, NOW))
            .expect("fresh");
        store
            .upsert(&entry(MemoryKind::Fact, "stale fact", 0.8, NOW - 60 * DAY))
            .expect("stale");
        let changed = store
            .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay");
        assert_eq!(changed, 1);
        let all = store.recall("", 5).expect("recall");
        let stale = all
            .iter()
            .find(|e| e.text == "stale fact")
            .expect("stale row");
        let fresh = all
            .iter()
            .find(|e| e.text == "fresh fact")
            .expect("fresh row");
        // 60 days at 30-day half-life -> factor 0.25 -> 0.8 * 0.25 = 0.2
        assert!(
            (stale.confidence - 0.2).abs() < 1e-5,
            "stale conf {}",
            stale.confidence
        );
        assert_eq!(fresh.confidence, 0.8);
    }

    #[test]
    fn relations_round_trip_and_filters() {
        let store = MemoryStore::in_memory().expect("store");
        let a = entry(MemoryKind::Fact, "alpha fact", 0.9, NOW);
        let b = entry(MemoryKind::Fact, "beta fact", 0.9, NOW);
        let c = entry(MemoryKind::Fact, "gamma fact", 0.9, NOW);
        for e in [&a, &b, &c] {
            store.upsert(e).expect("upsert");
        }
        let (a_id, b_id, c_id) = (a.id.to_string(), b.id.to_string(), c.id.to_string());
        store
            .add_relation(&a_id, RelationKind::Supports, &b_id, 0.7)
            .expect("rel1");
        store
            .add_relation(&a_id, RelationKind::Contradicts, &c_id, 0.3)
            .expect("rel2");
        store
            .add_relation(&c_id, RelationKind::Supersedes, &b_id, 0.9)
            .expect("rel3");
        // Re-adding replaces the weight.
        store
            .add_relation(&a_id, RelationKind::Supports, &b_id, 0.8)
            .expect("rel1b");

        let out = store.relations_of(&a_id).expect("of");
        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .any(|r| r.relation == RelationKind::Supports && (r.weight - 0.8).abs() < 1e-6)
        );
        let incoming = store.relations_to(&b_id).expect("to");
        assert_eq!(incoming.len(), 2);
        let contra = store
            .relations_by_kind(RelationKind::Contradicts)
            .expect("by kind");
        assert_eq!(contra.len(), 1);
        assert_eq!(contra[0].target_id, c_id);
        // Self-edges and unknown endpoints are rejected.
        assert!(
            store
                .add_relation(&a_id, RelationKind::Supports, &a_id, 0.5)
                .is_err()
        );
        assert!(
            store
                .add_relation(&a_id, RelationKind::Supports, "nope", 0.5)
                .is_err()
        );
    }

    #[tokio::test]
    async fn backfill_persists_embeddings_and_second_run_is_noop() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration plan",
                0.9,
                NOW,
            ))
            .expect("a");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "gardening cooking notes",
                0.9,
                NOW,
            ))
            .expect("b");
        let emb = FakeEmbedder::default();
        let done = store.backfill_embeddings(&emb).await.expect("backfill");
        assert_eq!(done, 2);
        let hits = store.recall("", 10).expect("recall");
        for h in &hits {
            let v = h.embedding.as_ref().expect("embedding persisted");
            assert_eq!(v.len(), 64);
        }
        // Idempotent: matching-dimension vectors are left alone.
        let again = store
            .backfill_embeddings(&emb)
            .await
            .expect("backfill again");
        assert_eq!(again, 0);
    }

    #[tokio::test]
    async fn vector_recall_surfaces_semantic_hit_fts_misses() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = filler_store();
        let emb = FakeEmbedder::default();
        // Shares the query vocabulary (vector-close, but no exact query
        // term "rollback" for FTS to match on its own).
        let hit_text = "database migration plan deployment checklist";
        store
            .upsert(&entry(MemoryKind::Fact, hit_text, 0.9, NOW))
            .expect("hit");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "gardening cooking travel music recipes",
                0.9,
                NOW,
            ))
            .expect("far");
        let done = store.backfill_embeddings(&emb).await.expect("backfill");
        assert!(done >= 2);

        // FTS-only recall for "rollback" finds nothing (no entry contains it).
        let fts = store.recall("rollback", 10).expect("fts recall");
        assert!(fts.is_empty(), "FTS alone must miss: {fts:?}");

        // With a query vector, the vocabulary-close entry surfaces.
        let qv = emb.embed("database migration rollback").await.expect("qv");
        let mut query = RecallQuery::at("rollback", NOW).with_query_vector(qv);
        query.weights.vector = 0.5;
        let hits = store.recall_scored(&query, 10).expect("hybrid recall");
        assert!(
            hits.iter().any(|h| h.entry.text == hit_text),
            "vector hit must surface: {:?}",
            hits.iter().map(|h| &h.entry.text).collect::<Vec<_>>()
        );
        let hit = hits
            .iter()
            .find(|h| h.entry.text == hit_text)
            .expect("hit present");
        assert!(hit.cosine.expect("cosine present") > 0.3);
        assert!(
            hit.score.vector > 0.5,
            "vector term mapped: {}",
            hit.score.vector
        );

        // Same query with vector weight 0.0 stays pure FTS: no hit.
        let mut fts_only = RecallQuery::at("rollback", NOW);
        fts_only.weights.vector = 0.0;
        let hits = store.recall_scored(&fts_only, 10).expect("fts only");
        assert!(hits.is_empty(), "vector weight 0 must keep pure FTS");
    }

    #[tokio::test]
    async fn without_query_vector_recall_is_unchanged_fts() {
        use primecortex_provider::embeddings::FakeEmbedder;
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        let emb = FakeEmbedder::default();
        store.backfill_embeddings(&emb).await.expect("backfill");
        // No query vector: embeddings present but ignored — same order
        // as the FTS hybrid (fresh strong hit first).
        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 3).expect("recall");
        assert_eq!(hits[0].entry.text, "database migration rollback plan");
        assert!(hits.iter().all(|h| h.cosine.is_none()));
        assert!(hits.iter().all(|h| h.score.vector == 0.0));
    }

    #[test]
    fn temp_file_store_persists_and_migrates() {
        let dir = std::env::temp_dir().join(format!("pc-learn-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let store = MemoryStore::open(&path).expect("open");
            store
                .upsert(&entry(MemoryKind::Lesson, "persist across opens", 0.7, NOW))
                .expect("upsert");
        }
        {
            // Reopen: migration must be idempotent and lossless.
            let store = MemoryStore::open(&path).expect("reopen");
            assert_eq!(store.len().expect("len"), 1);
            let hits = store.recall("persist", 5).expect("recall");
            assert_eq!(hits.len(), 1);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod graph_recall_tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn filler_store() -> MemoryStore {
        let store = MemoryStore::in_memory().expect("store");
        for i in 0..20 {
            let mut f = MemoryEntry::new(
                MemoryKind::Fact,
                format!("filler doc {i} gardening cooking travel music"),
            );
            f.confidence = 0.5;
            f.last_used_at = NOW;
            store.upsert(&f).expect("filler");
        }
        store
    }

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn graph_entry(text: &str, conf: f32, used: i64, tags: &[&str]) -> MemoryEntry {
        let mut e = MemoryEntry::new(MemoryKind::Fact, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e.tags = tags.iter().map(|t| (*t).to_owned()).collect();
        e
    }

    #[test]
    fn edge_recall_lifts_neighbour_and_tag_filter_still_applies() {
        let store = MemoryStore::in_memory().expect("store");
        let seed = graph_entry("database migration rollback plan", 0.9, NOW, &[]);
        let neighbour = graph_entry("rollback runbook checklist", 0.9, NOW, &[]);
        let blocked = graph_entry("rollback secret notes", 0.9, NOW, &["other"]);
        for e in [&seed, &neighbour, &blocked] {
            store.upsert(e).expect("upsert");
        }
        store
            .add_relation(
                &seed.id.to_string(),
                RelationKind::Supports,
                &neighbour.id.to_string(),
                0.9,
            )
            .expect("edge neighbour");
        store
            .add_relation(
                &seed.id.to_string(),
                RelationKind::Supports,
                &blocked.id.to_string(),
                0.9,
            )
            .expect("edge blocked");

        // Baseline (graph disabled): neighbour does not match "database
        // migration" textually beyond "rollback" — FTS may still return
        // it via OR; use a query only the seed matches fully and assert
        // the graph term explicitly instead of absence.
        let mut off = RecallQuery::at("database migration rollback", NOW);
        off.weights.graph = 0.0;
        let base = store.recall_scored(&off, 10).expect("base recall");
        let base_neighbour = base.iter().find(|h| h.entry.id == neighbour.id);
        if let Some(hit) = base_neighbour {
            assert_eq!(hit.score.graph, 0.0, "graph off => no graph term");
        }

        let query = RecallQuery::at("database migration rollback", NOW);
        let hits = store.recall_scored(&query, 10).expect("graph recall");
        let lifted = hits
            .iter()
            .find(|h| h.entry.id == neighbour.id)
            .expect("1-hop neighbour must surface via edge");
        assert!(lifted.score.graph > 0.0, "graph bonus: {:?}", lifted.score);
        assert!(lifted.score.total > 0.0);

        // Tag filter still applies to expanded neighbours.
        let mut tagged = RecallQuery::at("database migration rollback", NOW);
        tagged.tags = vec!["missing-tag".to_owned()];
        let filtered = store.recall_scored(&tagged, 10).expect("tagged recall");
        assert!(
            filtered.is_empty(),
            "tag filter must exclude neighbours: {filtered:?}"
        );
    }

    #[test]
    fn contradiction_decay_lowers_older_entry_only() {
        let store = MemoryStore::in_memory().expect("store");
        let older = graph_entry("deploy uses blue green strategy", 0.9, NOW - 10 * DAY, &[]);
        let newer = graph_entry("deploy never uses blue green strategy", 0.9, NOW, &[]);
        // Same tokens minus the negator => opposite polarity, >=2 shared.
        store.upsert(&older).expect("older");
        store.upsert(&newer).expect("newer");

        let query = RecallQuery::at("deploy blue green", NOW);
        let hits = store.recall_scored(&query, 10).expect("recall");
        let old_hit = hits
            .iter()
            .find(|h| h.entry.id == older.id)
            .expect("older hit");
        let new_hit = hits
            .iter()
            .find(|h| h.entry.id == newer.id)
            .expect("newer hit");
        assert!(
            old_hit.score.confidence < 0.9,
            "older confidence must decay: {}",
            old_hit.score.confidence
        );
        assert_eq!(
            new_hit.score.confidence, 0.9,
            "newer entry is not decayed by the older one"
        );
        // Stored rows are untouched (decay is a ranking-time effect).
        let stored_old = store.get(&older.id.to_string()).expect("get").expect("row");
        assert_eq!(stored_old.confidence, 0.9);
    }

    #[test]
    fn without_edges_or_contradiction_ranking_is_bit_stable() {
        let store = filler_store();
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback plan",
                0.9,
                NOW,
            ))
            .expect("a");
        store
            .upsert(&entry(MemoryKind::Fact, "database", 0.9, NOW))
            .expect("b");
        store
            .upsert(&entry(
                MemoryKind::Fact,
                "database migration rollback notes",
                0.1,
                NOW - 180 * DAY,
            ))
            .expect("c");
        let mut off = RecallQuery::at("database migration rollback", NOW);
        off.weights.graph = 0.0;
        let baseline = store.recall_scored(&off, 3).expect("baseline");
        let on = RecallQuery::at("database migration rollback", NOW);
        let with_graph = store.recall_scored(&on, 3).expect("with graph default");
        assert_eq!(baseline.len(), with_graph.len());
        for (a, b) in baseline.iter().zip(with_graph.iter()) {
            assert_eq!(a.entry.id, b.entry.id);
            assert_eq!(
                a.score.total.to_bits(),
                b.score.total.to_bits(),
                "bit-stable totals"
            );
            assert_eq!(a.score.graph, 0.0);
            assert_eq!(b.score.graph, 0.0);
        }
    }

    #[test]
    fn polarity_heuristic_detects_negation() {
        assert_eq!(
            crate::rank::text_polarity("always deploy on friday"),
            Some(true)
        );
        assert_eq!(
            crate::rank::text_polarity("never deploy on friday"),
            Some(false)
        );
        assert_eq!(
            crate::rank::text_polarity("niemals freitags deployen"),
            Some(false)
        );
        assert!(crate::rank::texts_contradict(
            "deploy uses blue green strategy",
            "deploy never uses blue green strategy"
        ));
        assert!(!crate::rank::texts_contradict(
            "deploy uses blue green strategy",
            "deploy uses rolling strategy"
        ));
    }
}
