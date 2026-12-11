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

use crate::expel::{POOL_FAILURE_TAG, POOL_SUCCESS_TAG};
use crate::graph::{Relation, RelationKind};
use crate::rank::{
    FusionMode, RecallQuery, ScoredEntry, contradiction_decay_factor, cosine_similarity,
    entity_boost, entity_match_weight, entry_entity_links, extract_query_entities, fts_match_query,
    normalize_bm25, normalize_bm25_sigmoid, normalize_text, passes_tag_filter,
    rescore_with_entity_utility, rescore_with_graph, rrf_fuse, score_hit_with_vector, tag_overlap,
    texts_contradict, utility_update,
};
use primecortex_provider::embeddings::Embedder;
use primecortex_types::{MemoryEntry, MemoryKind, PrimeCortexError, Result};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use std::collections::{HashMap, HashSet};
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
/// Current schema version, persisted as `PRAGMA user_version`. Version 1
/// is the first versioned migration: it introduces the internal
/// `confidence_anchor` column (absolute `decay_stale` semantics),
/// backfills entity links for legacy rows, repairs FTS-trigger drift
/// and stops rebuilding the FTS index on every open.
const SCHEMA_VERSION: i64 = 1;
/// Milliseconds a writer waits on a locked database before failing with
/// `SQLITE_BUSY` (multi-process agent + CLI access is a real shape).
const BUSY_TIMEOUT_MS: i64 = 5_000;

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
    insight_count INTEGER,
    valid_from INTEGER,
    valid_until INTEGER,
    expired_at INTEGER,
    source_text TEXT,
    state_key TEXT,
    q_utility REAL,
    confidence_anchor REAL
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
CREATE TABLE IF NOT EXISTS memory_entity_links (
    entity_tag TEXT NOT NULL,
    entry_id TEXT NOT NULL,
    weight REAL NOT NULL DEFAULT 0.3,
    PRIMARY KEY (entity_tag, entry_id)
);
CREATE INDEX IF NOT EXISTS idx_memory_entity_links_entry
    ON memory_entity_links (entry_id);
";

/// Trigger names, in lockstep with [`TRIGGER_STATEMENTS`].
const TRIGGER_NAMES: [&str; 3] = [
    "memory_entries_ai",
    "memory_entries_au",
    "memory_entries_ad",
];

/// The FTS5 sync triggers (external-content index on `memory_entries`).
/// They are dropped and recreated verbatim during migration / drift
/// repair, so a tampered or stale trigger definition can never silently
/// desync the index: recreation is idempotent by construction.
const TRIGGER_STATEMENTS: [&str; 3] = [
    "CREATE TRIGGER memory_entries_ai AFTER INSERT ON memory_entries BEGIN
    INSERT INTO memory_fts(rowid, id, text) VALUES (new.rowid, new.id, new.text);
END",
    "CREATE TRIGGER memory_entries_au AFTER UPDATE ON memory_entries BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, id, text) VALUES ('delete', old.rowid, old.id, old.text);
    INSERT INTO memory_fts(rowid, id, text) VALUES (new.rowid, new.id, new.text);
END",
    "CREATE TRIGGER memory_entries_ad AFTER DELETE ON memory_entries BEGIN
    INSERT INTO memory_fts(memory_fts, rowid, id, text) VALUES ('delete', old.rowid, old.id, old.text);
END",
];

/// RAII transaction guard: rolls back on drop unless committed, so
/// every multi-statement operation below is all-or-nothing even on an
/// early `?` return. `BEGIN IMMEDIATE` takes the reserved lock up front,
/// closing the precheck-then-write race window against other processes
/// (the `busy_timeout` pragma makes them wait instead of failing).
/// Nested guards (a transactional helper calling another transactional
/// store method, e.g. playbook outcome recording saving bullets) use a
/// SAVEPOINT instead of a second `BEGIN`, so composition stays atomic.
struct TxGuard<'c> {
    conn: &'c Connection,
    committed: bool,
    savepoint: Option<String>,
}

impl<'c> TxGuard<'c> {
    fn begin(conn: &'c Connection) -> Result<Self> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SAVEPOINT_SEQ: AtomicUsize = AtomicUsize::new(0);
        if conn.is_autocommit() {
            conn.execute_batch("BEGIN IMMEDIATE").map_err(storage)?;
            Ok(Self {
                conn,
                committed: false,
                savepoint: None,
            })
        } else {
            let name = format!("pc_sp_{}", SAVEPOINT_SEQ.fetch_add(1, Ordering::Relaxed));
            conn.execute_batch(&format!("SAVEPOINT {name}"))
                .map_err(storage)?;
            Ok(Self {
                conn,
                committed: false,
                savepoint: Some(name),
            })
        }
    }

    fn commit(mut self) -> Result<()> {
        match &self.savepoint {
            Some(name) => self
                .conn
                .execute_batch(&format!("RELEASE {name}"))
                .map_err(storage)?,
            None => self.conn.execute_batch("COMMIT").map_err(storage)?,
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for TxGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        match &self.savepoint {
            Some(name) => {
                let _ = self.conn.execute_batch(&format!("ROLLBACK TO {name}"));
                let _ = self.conn.execute_batch(&format!("RELEASE {name}"));
            }
            None => {
                let _ = self.conn.execute_batch("ROLLBACK");
            }
        }
    }
}

impl MemoryStore {
    /// Open (creating if needed) the store at `path`, or in-memory for `:memory:`.
    ///
    /// Every connection gets `journal_mode=WAL`, a 5 s `busy_timeout`,
    /// `foreign_keys=ON` and `synchronous=NORMAL` first (multi-process
    /// agent + CLI access to the same file is a supported shape).
    ///
    /// Migration is versioned (`PRAGMA user_version`) and transactional:
    /// a legacy database (version 0) is upgraded in one transaction —
    /// missing columns are added, `normalized_text` is backfilled and
    /// repaired, FTS triggers are recreated verbatim, the FTS index is
    /// rebuilt once, legacy duplicates merge, entity links are
    /// backfilled from `entity:` tags, indexes are built and the
    /// version is stamped last, so an interrupted migration rolls back
    /// cleanly and the next `open` retries it. A current-version
    /// database is a fast path: no writes at all unless FTS-trigger
    /// drift is detected, in which case the triggers are recreated and
    /// the index rebuilt (also transactional).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn =
            Connection::open(path).map_err(|e| PrimeCortexError::Storage(format!("open: {e}")))?;
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = {BUSY_TIMEOUT_MS};
             PRAGMA foreign_keys = ON;
             PRAGMA synchronous = NORMAL;"
        ))
        .map_err(|e| PrimeCortexError::Storage(format!("pragmas: {e}")))?;
        let store = Self { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Run `f` in one immediate transaction on this store's connection
    /// (a savepoint when already inside one). Crate-visible so composite
    /// helpers in sibling modules (playbook outcome recording) can make
    /// several store calls atomic without nesting `BEGIN`s.
    pub(crate) fn with_tx<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let tx = TxGuard::begin(&self.conn)?;
        let value = f(&self.conn)?;
        tx.commit()?;
        Ok(value)
    }

    /// Crate-visible connection access for sibling modules (`lessons`)
    /// that implement their own typed queries/transactions on this
    /// store's tables without going through `memory_entries` helpers.
    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    /// An ephemeral in-memory store (tests, evals).
    pub fn in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    fn migrate(&self) -> Result<()> {
        let version: i64 = self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(storage)?;
        if version >= SCHEMA_VERSION {
            // Current schema: no writes (no per-open FTS rebuild, which
            // used to mask trigger bugs and make `open` a writer) unless
            // the FTS triggers drifted from the expected definitions.
            self.repair_trigger_drift_if_needed()?;
            // Additive `lessons` table (see `lessons` module): created
            // idempotently so version-1 databases predating the lesson
            // store gain it on open, without a schema-version bump.
            self.conn
                .execute_batch(crate::lessons::LESSONS_SCHEMA)
                .map_err(storage)?;
            return Ok(());
        }
        self.with_tx(Self::migrate_legacy)
    }

    /// Legacy (version 0) -> [`SCHEMA_VERSION`] upgrade, in one
    /// transaction. `PRAGMA user_version` is stamped last, so a failure
    /// anywhere rolls the whole upgrade back (the file stays at version
    /// 0, pre-migration state intact) and the next `open` retries —
    /// no half-migrated, unopenable database.
    fn migrate_legacy(conn: &Connection) -> Result<()> {
        conn.execute_batch(SCHEMA)
            .map_err(|e| PrimeCortexError::Storage(format!("schema: {e}")))?;
        // Additive lesson-store table (same transaction — see `lessons`).
        conn.execute_batch(crate::lessons::LESSONS_SCHEMA)
            .map_err(|e| PrimeCortexError::Storage(format!("lessons schema: {e}")))?;
        Self::ensure_columns(conn)?;
        Self::backfill_normalized(conn)?;
        // Recreate triggers verbatim (idempotent drift repair), then one
        // rebuild unifies rows indexed by the old manual path — and heals
        // any ghost rows left by pre-fix REPLACE upserts — with rows the
        // triggers index from now on.
        Self::recreate_triggers(conn)?;
        conn.execute("INSERT INTO memory_fts(memory_fts) VALUES ('rebuild')", [])
            .map_err(storage)?;
        Self::dedupe_existing(conn)?;
        Self::backfill_entity_links(conn)?;
        // The dedup unique index is a correctness guard (the runtime
        // precheck alone has a cross-process race window outside the
        // BEGIN IMMEDIATE transaction). If it cannot be built — e.g.
        // duplicates survived the merge above, or the index name is
        // taken by a foreign object — fail `open` with the reason
        // instead of panicking or hanging; the transaction rollback
        // above leaves the database untouched and retryable.
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_memory_dedup
             ON memory_entries (kind, normalized_text)
             WHERE normalized_text <> '';",
        )
        .map_err(|e| {
            PrimeCortexError::Storage(format!("migrate: dedup unique index idx_memory_dedup: {e}"))
        })?;
        // `state_key` has no query path yet (index only) — best effort,
        // a failure here must never brick an otherwise usable store.
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_memory_state_key
             ON memory_entries (state_key) WHERE state_key IS NOT NULL",
            [],
        );
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .map_err(|e| PrimeCortexError::Storage(format!("user_version: {e}")))?;
        Ok(())
    }

    /// Fast path for current-version databases: compare the stored FTS
    /// trigger definitions against [`TRIGGER_STATEMENTS`] (whitespace-
    /// and `IF NOT EXISTS`-insensitive). On any drift — missing,
    /// renamed-body or foreign trigger — recreate them verbatim and
    /// rebuild the index, transactionally.
    fn repair_trigger_drift_if_needed(&self) -> Result<()> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT name, sql FROM sqlite_master
                 WHERE type = 'trigger' AND name IN (?1, ?2, ?3)",
            )
            .map_err(storage)?;
        let stored: HashMap<String, String> = stmt
            .query_map(
                params![TRIGGER_NAMES[0], TRIGGER_NAMES[1], TRIGGER_NAMES[2]],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    ))
                },
            )
            .map_err(storage)?
            .collect::<std::result::Result<HashMap<_, _>, _>>()
            .map_err(storage)?;
        drop(stmt);
        let drifted = TRIGGER_NAMES
            .iter()
            .zip(TRIGGER_STATEMENTS)
            .any(|(name, expected)| {
                stored
                    .get(*name)
                    .is_none_or(|sql| normalize_trigger_sql(sql) != normalize_trigger_sql(expected))
            });
        if !drifted {
            return Ok(());
        }
        self.with_tx(|conn| {
            Self::recreate_triggers(conn)?;
            conn.execute("INSERT INTO memory_fts(memory_fts) VALUES ('rebuild')", [])
                .map_err(storage)?;
            Ok(())
        })
    }

    /// Drop and recreate the FTS sync triggers verbatim. Idempotent:
    /// running it on a healthy database changes nothing semantically.
    fn recreate_triggers(conn: &Connection) -> Result<()> {
        for name in TRIGGER_NAMES {
            conn.execute(&format!("DROP TRIGGER IF EXISTS {name}"), [])
                .map_err(|e| PrimeCortexError::Storage(format!("drop trigger {name}: {e}")))?;
        }
        for stmt in TRIGGER_STATEMENTS {
            conn.execute(stmt, [])
                .map_err(|e| PrimeCortexError::Storage(format!("create trigger: {e}")))?;
        }
        Ok(())
    }

    /// Backfill `normalized_text` for pre-normalization rows and repair
    /// stale (non-empty but wrong) values left by raw-SQL/legacy paths.
    /// Rows whose text legitimately normalizes to empty (`"!!!"`) keep
    /// `''` and are not rewritten (their computed value already matches).
    fn backfill_normalized(conn: &Connection) -> Result<()> {
        let mut stmt = conn
            .prepare("SELECT id, text, normalized_text FROM memory_entries")
            .map_err(storage)?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;
        drop(stmt);
        for (id, text, stored_norm) in rows {
            let norm = normalize_text(&text);
            if norm != stored_norm {
                conn.execute(
                    "UPDATE memory_entries SET normalized_text = ?1 WHERE id = ?2",
                    params![norm, id],
                )
                .map_err(storage)?;
            }
        }
        Ok(())
    }

    /// Backfill `memory_entity_links` for every row from its `entity:`
    /// tags. Legacy rows (written before entity links existed) otherwise
    /// never get links — the entity boost would stay dead for the whole
    /// migrated corpus until each row happened to be re-upserted.
    /// Runs once, inside the versioned legacy migration.
    fn backfill_entity_links(conn: &Connection) -> Result<()> {
        let mut stmt = conn
            .prepare("SELECT id, tags_json, text FROM memory_entries ORDER BY rowid")
            .map_err(storage)?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;
        drop(stmt);
        for (id, tags_json, text) in rows {
            let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
            Self::refresh_entity_links(conn, &id, &tags, &text)?;
        }
        Ok(())
    }

    /// Add every column a legacy database may lack, discovered via
    /// `PRAGMA table_info(memory_entries)` (never by trial-and-error
    /// ALTERs matching English error strings, so a column added twice —
    /// or a future column — cannot silently desync the row mapper).
    /// All added columns are nullable (except `normalized_text`, whose
    /// `NOT NULL DEFAULT ''` backfill runs right after), so legacy rows
    /// read back with `None` semantics and no data is rewritten/lost.
    /// `confidence_anchor` is store-internal (absolute decay semantics,
    /// see [`MemoryStore::decay_stale`]) and never exposed on
    /// `MemoryEntry`.
    fn ensure_columns(conn: &Connection) -> Result<()> {
        let mut stmt = conn
            .prepare("PRAGMA table_info(memory_entries)")
            .map_err(storage)?;
        let cols: HashSet<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(storage)?
            .collect::<std::result::Result<_, _>>()
            .map_err(storage)?;
        drop(stmt);
        for (name, ddl) in [
            (
                "normalized_text",
                "ALTER TABLE memory_entries ADD COLUMN normalized_text TEXT NOT NULL DEFAULT ''",
            ),
            (
                "embedding_json",
                "ALTER TABLE memory_entries ADD COLUMN embedding_json TEXT",
            ),
            (
                "importance",
                "ALTER TABLE memory_entries ADD COLUMN importance INTEGER",
            ),
            (
                "insight_count",
                "ALTER TABLE memory_entries ADD COLUMN insight_count INTEGER",
            ),
            (
                "valid_from",
                "ALTER TABLE memory_entries ADD COLUMN valid_from INTEGER",
            ),
            (
                "valid_until",
                "ALTER TABLE memory_entries ADD COLUMN valid_until INTEGER",
            ),
            (
                "expired_at",
                "ALTER TABLE memory_entries ADD COLUMN expired_at INTEGER",
            ),
            (
                "source_text",
                "ALTER TABLE memory_entries ADD COLUMN source_text TEXT",
            ),
            (
                "state_key",
                "ALTER TABLE memory_entries ADD COLUMN state_key TEXT",
            ),
            (
                "q_utility",
                "ALTER TABLE memory_entries ADD COLUMN q_utility REAL",
            ),
            (
                "confidence_anchor",
                "ALTER TABLE memory_entries ADD COLUMN confidence_anchor REAL",
            ),
        ] {
            if !cols.contains(name) {
                conn.execute(ddl, []).map_err(storage)?;
            }
        }
        Ok(())
    }

    /// Re-point every relation touching `from_id` at `to_id` (used when
    /// `from_id` is merged away into `to_id`), then delete `from_id`'s
    /// remaining edges. Colliding edges keep the stronger weight
    /// instead of violating the relation PK; edges that would become
    /// self-edges on the survivor (including `from <-> to` edges) are
    /// dropped. No dangling edges: after this call nothing references
    /// `from_id` any more.
    fn repoint_relations(conn: &Connection, from_id: &str, to_id: &str) -> Result<()> {
        // Outgoing edges are re-pointed individually: a bulk UPDATE can
        // violate the relation PK when the survivor already has the
        // same (relation, other-end) edge.
        let outgoing: Vec<(String, String, f64)> = {
            let mut s = conn
                .prepare(
                    "SELECT relation, target_id, weight FROM memory_relations WHERE entry_id = ?1",
                )
                .map_err(storage)?;
            let rows = s
                .query_map(params![from_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage)?;
            drop(s);
            rows
        };
        for (rel, tgt, w) in outgoing {
            let tgt = if tgt == from_id {
                to_id.to_owned()
            } else {
                tgt
            };
            if tgt == to_id {
                continue; // would become a self-edge on the survivor
            }
            let existing: Option<f64> = conn
                .query_row(
                    "SELECT weight FROM memory_relations
                     WHERE entry_id = ?1 AND relation = ?2 AND target_id = ?3",
                    params![to_id, rel, tgt],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)?;
            let best = existing.map_or(w, |e| e.max(w));
            conn.execute(
                "INSERT OR REPLACE INTO memory_relations (entry_id, relation, target_id, weight)
                 VALUES (?1, ?2, ?3, ?4)",
                params![to_id, rel, tgt, best],
            )
            .map_err(storage)?;
        }
        conn.execute(
            "DELETE FROM memory_relations WHERE entry_id = ?1",
            params![from_id],
        )
        .map_err(storage)?;
        let incoming: Vec<(String, String, f64)> = {
            let mut s = conn
                .prepare(
                    "SELECT entry_id, relation, weight FROM memory_relations WHERE target_id = ?1",
                )
                .map_err(storage)?;
            let rows = s
                .query_map(params![from_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage)?;
            drop(s);
            rows
        };
        for (src, rel, w) in incoming {
            if src == to_id || src == from_id {
                continue; // survivor self-edge or the merged row itself
            }
            let existing: Option<f64> = conn
                .query_row(
                    "SELECT weight FROM memory_relations
                     WHERE entry_id = ?1 AND relation = ?2 AND target_id = ?3",
                    params![src, rel, to_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)?;
            let best = existing.map_or(w, |e| e.max(w));
            conn.execute(
                "INSERT OR REPLACE INTO memory_relations (entry_id, relation, target_id, weight)
                 VALUES (?1, ?2, ?3, ?4)",
                params![src, rel, to_id, best],
            )
            .map_err(storage)?;
        }
        conn.execute(
            "DELETE FROM memory_relations WHERE target_id = ?1",
            params![from_id],
        )
        .map_err(storage)?;
        Ok(())
    }

    /// Merge pre-existing duplicate (kind, normalized text) rows: the most
    /// recently used row survives with max confidence + boost; relations of
    /// merged rows are re-pointed at the survivor.
    fn dedupe_existing(conn: &Connection) -> Result<()> {
        // (id, confidence, last_used_at, created_at, text, tags_json,
        // embedding_json, importance, insight_count, valid_from,
        // valid_until, expired_at, source_text, state_key, q_utility)
        type DedupeMember = (
            String,
            f64,
            i64,
            i64,
            String,
            String,
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<f64>,
        );
        // Iterate dup groups until none remain (bounded: groups shrink by >=1).
        for _ in 0..10_000 {
            let group: Option<(String, String)> = conn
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
            let mut stmt = conn
                .prepare(
                    "SELECT id, confidence, last_used_at, created_at, text, tags_json,
                            embedding_json, importance, insight_count, valid_from,
                            valid_until, expired_at, source_text, state_key, q_utility
                     FROM memory_entries
                     WHERE kind = ?1 AND normalized_text = ?2
                     ORDER BY last_used_at DESC, confidence DESC, rowid DESC",
                )
                .map_err(storage)?;
            let members: Vec<DedupeMember> = stmt
                .query_map(params![kind, norm], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                        r.get(12)?,
                        r.get(13)?,
                        r.get(14)?,
                    ))
                })
                .map_err(storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage)?;
            drop(stmt);
            let Some(survivor) = members.first() else {
                break;
            };
            let keep_id = survivor.0.clone();
            let keep_text = survivor.4.clone();
            let mut merged_conf = survivor.1;
            let mut merged_used = survivor.2;
            let mut merged_created = survivor.3;
            let mut merged_tags: Vec<String> =
                serde_json::from_str(&survivor.5).unwrap_or_default();
            let mut merged_embedding = survivor.6.clone();
            let mut merged_importance = survivor.7;
            let mut merged_insight = survivor.8;
            let mut merged_valid_from = survivor.9;
            let mut merged_valid_until = survivor.10;
            let mut merged_expired = survivor.11;
            let mut merged_source = survivor.12.clone();
            let mut merged_state = survivor.13.clone();
            let mut merged_q = survivor.14;
            for m in &members[1..] {
                let mid = &m.0;
                merged_conf = merged_conf.max(m.1);
                merged_used = merged_used.max(m.2);
                merged_created = merged_created.min(m.3);
                // Same merge rule as the runtime dedup in `upsert`:
                // tags union (case-insensitive), importance takes the
                // max, insight counts add up, the embedding and the
                // optional v2 fields fall back to the loser's value
                // only when the survivor has none.
                let loser_tags: Vec<String> = serde_json::from_str(&m.5).unwrap_or_default();
                for t in &loser_tags {
                    if !merged_tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                        merged_tags.push(t.clone());
                    }
                }
                if merged_embedding.is_none() {
                    merged_embedding = m.6.clone();
                }
                merged_importance = match (merged_importance, m.7) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                merged_insight = match (merged_insight, m.8) {
                    (Some(a), Some(b)) => Some(a + b),
                    (a, b) => a.or(b),
                };
                if merged_valid_from.is_none() {
                    merged_valid_from = m.9;
                }
                if merged_valid_until.is_none() {
                    merged_valid_until = m.10;
                }
                if merged_expired.is_none() {
                    merged_expired = m.11;
                }
                if merged_source.is_none() {
                    merged_source = m.12.clone();
                }
                if merged_state.is_none() {
                    merged_state = m.13.clone();
                }
                if merged_q.is_none() {
                    merged_q = m.14;
                }
                Self::repoint_relations(conn, mid, &keep_id)?;
                conn.execute(
                    "DELETE FROM memory_entity_links WHERE entry_id = ?1",
                    params![mid],
                )
                .map_err(storage)?;
                conn.execute("DELETE FROM memory_entries WHERE id = ?1", params![mid])
                    .map_err(storage)?;
            }
            let _ = conn.execute(
                "DELETE FROM memory_relations WHERE entry_id = target_id",
                [],
            );
            let boosted = (merged_conf as f32 + DEDUP_BOOST).min(1.0);
            let merged_tags_json = serde_json::to_string(&merged_tags)?;
            conn.execute(
                "UPDATE memory_entries
                 SET confidence = ?1, confidence_anchor = ?1, last_used_at = ?2, created_at = ?3,
                     tags_json = ?4, embedding_json = ?5, importance = ?6, insight_count = ?7,
                     valid_from = ?8, valid_until = ?9, expired_at = ?10,
                     source_text = ?11, state_key = ?12, q_utility = ?13
                 WHERE id = ?14",
                params![
                    f64::from(boosted),
                    merged_used,
                    merged_created,
                    merged_tags_json,
                    merged_embedding,
                    merged_importance,
                    merged_insight,
                    merged_valid_from,
                    merged_valid_until,
                    merged_expired,
                    merged_source,
                    merged_state,
                    merged_q,
                    keep_id,
                ],
            )
            .map_err(storage)?;
            // Survivor entity links derive from the merged tags — the
            // losers' links were deleted with their rows above.
            Self::refresh_entity_links(conn, &keep_id, &merged_tags, &keep_text)?;
        }
        Ok(())
    }

    /// Rebuild the `memory_entity_links` rows for one entry from its
    /// `entity:` tags (see [`crate::rank::entry_entity_links`] for the
    /// primary/secondary weighting). Called on every upsert path
    /// (insert, replace, dedup-merge) so links never outlive their tags.
    fn refresh_entity_links(
        conn: &Connection,
        entry_id: &str,
        tags: &[String],
        text: &str,
    ) -> Result<()> {
        conn.execute(
            "DELETE FROM memory_entity_links WHERE entry_id = ?1",
            params![entry_id],
        )
        .map_err(storage)?;
        for (tag, weight) in entry_entity_links(tags, text) {
            conn.execute(
                "INSERT OR REPLACE INTO memory_entity_links (entity_tag, entry_id, weight)
                 VALUES (?1, ?2, ?3)",
                params![tag, entry_id, f64::from(weight)],
            )
            .map_err(storage)?;
        }
        Ok(())
    }

    /// Insert an entry, or merge it into an existing one when another entry
    /// already carries the same normalized text + kind. A merge keeps the
    /// existing id, takes `max(confidence)` plus [`DEDUP_BOOST`] (capped at
    /// 1.0), unions the tags, takes `max(last_used_at)` /
    /// `min(created_at)`, merges importance (max) and insight counts
    /// (sum), re-points the retired row's relations at the survivor
    /// (no dangling edges), and refreshes `last_used_at` — recurrence is
    /// evidence, not a duplicate row. Entries whose text normalizes to empty
    /// never dedup. Re-upserting the *same id* is a plain replace of all
    /// fields with the incoming values.
    ///
    /// The whole operation (precheck, merge/repoint or insert, entity-link
    /// refresh) runs in one `BEGIN IMMEDIATE` transaction, so a partial
    /// update can never persist and a concurrent writer cannot slip a
    /// duplicate between precheck and insert.
    ///
    /// Same-id replace deliberately uses
    /// `INSERT ... ON CONFLICT(id) DO UPDATE` instead of
    /// `INSERT OR REPLACE`: REPLACE deletes the conflicting row, which
    /// leaves ghost rows in the external-content FTS5 index (its DELETE
    /// trigger does not fire for the implicit delete), and every later
    /// FTS recall touching the old terms fails with
    /// `fts5: missing row`. The UPSERT keeps the `rowid`, so the UPDATE
    /// trigger syncs the index cleanly. A conflict on the dedup unique
    /// index (different id, same kind+normalized text) surfacing here
    /// means the precheck missed a row inserted concurrently — inside
    /// the immediate transaction that cannot happen, so such a conflict
    /// is reported as a storage error (and rolled back) rather than
    /// silently deleting the foreign row.
    ///
    /// Returns the id of the row that now holds the entry.
    pub fn upsert(&self, entry: &MemoryEntry) -> Result<String> {
        self.with_tx(|conn| Self::upsert_inner(conn, entry))
    }

    fn upsert_inner(conn: &Connection, entry: &MemoryEntry) -> Result<String> {
        let tags = serde_json::to_string(&entry.tags)?;
        let embedding_json = match &entry.embedding {
            Some(v) => Some(serde_json::to_string(v)?),
            None => None,
        };
        let norm = normalize_text(&entry.text);
        let kind = kind_str(entry.kind);
        if !norm.is_empty() {
            // (id, confidence, tags_json, embedding_json, last_used_at,
            //  created_at, importance, insight_count)
            type ExistingRow = (
                String,
                f64,
                String,
                Option<String>,
                i64,
                i64,
                Option<i64>,
                Option<i64>,
            );
            let existing: Option<ExistingRow> = conn
                .query_row(
                    "SELECT id, confidence, tags_json, embedding_json, last_used_at,
                            created_at, importance, insight_count
                     FROM memory_entries
                     WHERE kind = ?1 AND normalized_text = ?2 AND id <> ?3",
                    params![kind, norm, entry.id.to_string()],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(storage)?;
            if let Some((
                keep_id,
                keep_conf,
                keep_tags_json,
                keep_embedding,
                keep_used,
                keep_created,
                keep_importance,
                keep_insight,
            )) = existing
            {
                let mut merged_tags: Vec<String> =
                    serde_json::from_str(&keep_tags_json).unwrap_or_default();
                for t in &entry.tags {
                    if !merged_tags.iter().any(|m| m.eq_ignore_ascii_case(t)) {
                        merged_tags.push(t.clone());
                    }
                }
                let merged_tags_json = serde_json::to_string(&merged_tags)?;
                let boosted = ((keep_conf as f32).max(entry.confidence) + DEDUP_BOOST).min(1.0);
                // Keep the survivor's vector unless the incoming entry
                // actually carries one (a re-upsert without an embedding
                // must not wipe a backfilled vector).
                let merged_embedding = embedding_json.clone().or(keep_embedding);
                // Counts merge, never silently drop the incoming side:
                // importance is a rating (max), insight_count is a tally
                // of sightings (sum) — ExpeL `Add` of an existing text
                // must not lose either count.
                let merged_importance = match (keep_importance, entry.importance) {
                    (Some(a), Some(b)) => Some(a.max(i64::from(b))),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(i64::from(b)),
                    (None, None) => None,
                };
                let merged_insight = match (keep_insight, entry.insight_count) {
                    (Some(a), Some(b)) => Some(a + i64::from(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(i64::from(b)),
                    (None, None) => None,
                };
                conn.execute(
                    "UPDATE memory_entries
                     SET confidence = ?1, confidence_anchor = ?1, tags_json = ?2,
                         last_used_at = ?3, created_at = ?4, text = ?5, embedding_json = ?6,
                         importance = ?7, insight_count = ?8,
                         valid_from = COALESCE(?10, valid_from),
                         valid_until = COALESCE(?11, valid_until),
                         expired_at = COALESCE(?12, expired_at),
                         source_text = COALESCE(?13, source_text),
                         state_key = COALESCE(?14, state_key),
                         q_utility = COALESCE(?15, q_utility)
                     WHERE id = ?9",
                    params![
                        f64::from(boosted),
                        merged_tags_json,
                        keep_used.max(entry.last_used_at),
                        keep_created.min(entry.created_at),
                        entry.text,
                        merged_embedding,
                        merged_importance,
                        merged_insight,
                        keep_id,
                        entry.valid_from,
                        entry.valid_until,
                        entry.expired_at,
                        entry.source_text.as_deref(),
                        entry.state_key.as_deref(),
                        entry.q_utility.map(f64::from),
                    ],
                )
                .map_err(storage)?;
                // Retire the caller's stray row (if any): re-point its
                // relations at the survivor FIRST so nothing dangles,
                // then delete the row and its entity links. All inside
                // the upsert transaction.
                Self::repoint_relations(conn, &entry.id.to_string(), &keep_id)?;
                conn.execute(
                    "DELETE FROM memory_entries WHERE id = ?1 AND id <> ?2",
                    params![entry.id.to_string(), keep_id],
                )
                .map_err(storage)?;
                conn.execute(
                    "DELETE FROM memory_entity_links WHERE entry_id = ?1 AND entry_id <> ?2",
                    params![entry.id.to_string(), keep_id],
                )
                .map_err(storage)?;
                Self::refresh_entity_links(conn, &keep_id, &merged_tags, &entry.text)?;
                return Ok(keep_id);
            }
        }
        conn.execute(
            "INSERT INTO memory_entries
                (id, kind, text, normalized_text, tags_json, confidence, created_at, last_used_at, embedding_json, importance, insight_count, valid_from, valid_until, expired_at, source_text, state_key, q_utility, confidence_anchor)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?6)
             ON CONFLICT(id) DO UPDATE SET
                kind = excluded.kind,
                text = excluded.text,
                normalized_text = excluded.normalized_text,
                tags_json = excluded.tags_json,
                confidence = excluded.confidence,
                confidence_anchor = excluded.confidence_anchor,
                created_at = excluded.created_at,
                last_used_at = excluded.last_used_at,
                embedding_json = excluded.embedding_json,
                importance = excluded.importance,
                insight_count = excluded.insight_count,
                valid_from = excluded.valid_from,
                valid_until = excluded.valid_until,
                expired_at = excluded.expired_at,
                source_text = excluded.source_text,
                state_key = excluded.state_key,
                q_utility = excluded.q_utility",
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
                entry.valid_from,
                entry.valid_until,
                entry.expired_at,
                entry.source_text.as_deref(),
                entry.state_key.as_deref(),
                entry.q_utility.map(f64::from),
            ],
        )
        .map_err(storage)?;
        Self::refresh_entity_links(conn, &entry.id.to_string(), &entry.tags, &entry.text)?;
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
    /// - ExpeL pool trajectories (tagged `expel:success`/`expel:failure`)
    ///   are excluded from default recall; they surface only when the
    ///   query explicitly filters by an `expel:` tag. Insights stay
    ///   visible as before.
    /// - `limit` caps the returned list (clamped to 1..=100).
    ///
    /// Without a query vector (or with `weights.vector == 0.0`) behavior
    /// is exactly the pre-vector FTS hybrid.
    pub fn recall_scored(
        &self,
        query: &RecallQuery,
        limit: usize,
    ) -> Result<Vec<ScoredEntry<MemoryEntry>>> {
        self.recall_scored_at(query, limit, None)
    }

    /// [`MemoryStore::recall_scored`] with an optional bi-temporal
    /// as-of filter: when `as_of` is set, only entries whose valid-time
    /// *and* transaction-time intervals contain the instant survive
    /// (see [`MemoryEntry::is_valid_at`]); `None` is the plain current
    /// view. The tag/as-of (and pool) filters are applied in SQL
    /// *before* the candidate cap, so a target outside the newest/best
    /// 500 rows is still found; a final retain pass keeps the same
    /// guarantee for graph neighbours merged in afterwards.
    fn recall_scored_at(
        &self,
        query: &RecallQuery,
        limit: usize,
        as_of: Option<i64>,
    ) -> Result<Vec<ScoredEntry<MemoryEntry>>> {
        let limit = limit.clamp(1, 100);
        let cap = i64::try_from(CANDIDATE_CAP.max(limit)).unwrap_or(500);
        let vector_active = query.weights.vector > 0.0 && query.query_vector.is_some();
        let mut scored: Vec<ScoredEntry<MemoryEntry>> = match fts_match_query(&query.query) {
            Some(match_expr) => {
                // Tag/as-of/pool filters in SQL, BEFORE the LIMIT cap:
                // the cap now cuts only filtered rows, so hits beyond
                // the best 500 raw FTS rows are no longer invisible.
                let (filter_sql, filter_params) = sql_recall_filter("e", &query.tags, as_of);
                let sql = format!(
                    "SELECT e.id, e.kind, e.text, e.tags_json, e.confidence, e.created_at, e.last_used_at, bm25(memory_fts), e.embedding_json, e.importance, e.insight_count, e.valid_from, e.valid_until, e.expired_at, e.source_text, e.state_key, e.q_utility
                     FROM memory_fts JOIN memory_entries e ON e.id = memory_fts.id
                     WHERE memory_fts MATCH ?{filter_sql}
                     ORDER BY bm25(memory_fts) ASC LIMIT ?"
                );
                let mut stmt = self.conn.prepare(&sql).map_err(storage)?;
                let mut all_params: Vec<Value> = vec![Value::Text(match_expr)];
                all_params.extend(filter_params);
                all_params.push(Value::Integer(cap));
                let rows = stmt
                    .query_map(params_from_iter(all_params), map_scored_row)
                    .map_err(storage)?;
                let mut raw: Vec<(MemoryEntry, f64)> = Vec::new();
                for r in rows {
                    let scored_row = r.map_err(storage)?;
                    if passes_tag_filter(&scored_row.entry.tags, &query.tags)
                        && entry_visible_in_recall(&scored_row.entry.tags, &query.tags)
                    {
                        // map_scored_row always sets bm25 = Some(..) for
                        // FTS-path rows; the unwrap_or keeps this total.
                        raw.push((scored_row.entry, scored_row.bm25.unwrap_or(0.0)));
                    }
                }
                let raw_bms: Vec<f64> = raw.iter().map(|(_, b)| *b).collect();
                let rels = if query.weights.sigmoid_bm25 {
                    let terms = query.query.split_whitespace().count();
                    normalize_bm25_sigmoid(&raw_bms, terms)
                } else {
                    normalize_bm25(&raw_bms)
                };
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
                // Same filter-before-cap rule on the empty-query path:
                // SQL filters first, `ORDER BY last_used_at` + LIMIT
                // only ever see rows that pass.
                let (filter_sql, filter_params) = sql_recall_filter("e", &query.tags, as_of);
                let sql = format!(
                    "SELECT e.id, e.kind, e.text, e.tags_json, e.confidence, e.created_at, e.last_used_at, e.embedding_json, e.importance, e.insight_count, e.valid_from, e.valid_until, e.expired_at, e.source_text, e.state_key, e.q_utility
                     FROM memory_entries e WHERE 1 = 1{filter_sql}
                     ORDER BY e.last_used_at DESC LIMIT ?"
                );
                let mut stmt = self.conn.prepare(&sql).map_err(storage)?;
                let mut all_params = filter_params;
                all_params.push(Value::Integer(cap));
                let rows = stmt
                    .query_map(params_from_iter(all_params), map_row_with_embedding)
                    .map_err(storage)?;
                let mut out = Vec::new();
                for r in rows {
                    let entry = row_to_entry(r.map_err(storage)?)?;
                    if !passes_tag_filter(&entry.tags, &query.tags)
                        || !entry_visible_in_recall(&entry.tags, &query.tags)
                    {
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
            self.merge_vector_only_hits(query, as_of, &mut scored)?;
        }
        // Entity boost + utility blend (opt-in via weights; with both at
        // 0.0 this block is skipped and scores are bit-identical).
        if query.weights.entity > 0.0 || query.weights.utility > 0.0 {
            self.apply_entity_and_utility(query, &mut scored)?;
        }
        // Graph expansion + contradiction decay (default-on via
        // `weights.graph > 0.0`; with no edges and no contradicting
        // newer entries every score is bit-identical to before).
        if query.weights.graph > 0.0 {
            self.apply_graph_and_contradictions(query, as_of, &mut scored)?;
        }
        // RRF fusion (opt-in): replaces totals with normalised fused
        // scores; the weighted-sum default path never enters here.
        if query.weights.fusion == FusionMode::Rrf {
            apply_rrf_fusion(&mut scored);
        }
        // Bi-temporal as-of retain (safety net for entries merged in
        // after the SQL-filtered seed fetch — graph neighbours — and
        // for the plain path; seeds already passed the SQL predicate.
        // Plain recall_scored/recall keep the unfiltered current view).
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

    /// As-of recall: hybrid recall as it was valid at instant `as_of`
    /// (unix seconds). Candidates must satisfy the bi-temporal
    /// predicate: `valid_from <= as_of < valid_until` (with
    /// `valid_from` falling back to `created_at`, open ends otherwise)
    /// *and* `created_at <= as_of < expired_at`. Recency/confidence
    /// terms are evaluated at `as_of` (the query's `now`). Plain
    /// [`MemoryStore::recall`] is unchanged and applies no temporal
    /// filter (current view).
    pub fn recall_as_of(&self, query: &str, limit: usize, as_of: i64) -> Result<Vec<MemoryEntry>> {
        let q = RecallQuery::at(query, as_of);
        Ok(self
            .recall_scored_at(&q, limit, Some(as_of))?
            .into_iter()
            .map(|s| s.entry)
            .collect())
    }

    /// Fill the entity/utility score parts for the current candidates
    /// and recompute totals:
    ///
    /// - Utility: every candidate's `q_utility` (neutral `0.5` when
    ///   unscored) becomes its utility part.
    /// - Entity boost: only candidates that already passed a floor of
    ///   this recall — an FTS hit (`bm25` present) or a vector hit at or
    ///   above [`VECTOR_FLOOR`] cosine — may be lifted by a query-entity
    ///   link (Mem0-style: entity resemblance must never surface an
    ///   entry that neither text nor vector matched). `n_linked` for the
    ///   [`entity_boost`] denominator is the entry's total link count.
    fn apply_entity_and_utility(
        &self,
        query: &RecallQuery,
        scored: &mut [ScoredEntry<MemoryEntry>],
    ) -> Result<()> {
        let query_entities = if query.weights.entity > 0.0 {
            extract_query_entities(&query.query)
        } else {
            Vec::new()
        };
        let mut links_by_entry: HashMap<String, Vec<(String, f32)>> = HashMap::new();
        if !query_entities.is_empty() {
            let mut stmt = self
                .conn
                .prepare("SELECT entity_tag, entry_id, weight FROM memory_entity_links")
                .map_err(storage)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, f64>(2)?,
                    ))
                })
                .map_err(storage)?;
            for r in rows {
                let (tag, entry_id, weight) = r.map_err(storage)?;
                links_by_entry
                    .entry(entry_id)
                    .or_default()
                    .push((tag, weight as f32));
            }
        }
        for hit in scored.iter_mut() {
            let links = links_by_entry
                .get(&hit.entry.id.to_string())
                .cloned()
                .unwrap_or_default();
            let floor_passed = hit.bm25.is_some() || hit.cosine.is_some_and(|c| c >= VECTOR_FLOOR);
            let boost = if floor_passed && !query_entities.is_empty() {
                let m = entity_match_weight(&links, &query_entities);
                entity_boost(m, links.len())
            } else {
                0.0
            };
            hit.score = rescore_with_entity_utility(
                hit.score,
                boost,
                hit.entry.effective_q_utility(),
                &query.weights,
            );
        }
        Ok(())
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
    ///   is untouched). The pool is the query-filtered store (capped,
    ///   same tag/pool/as-of SQL filter as the seeds), not just the
    ///   seeds, so an older fact decays even when its contradictor did
    ///   not match the query text.
    /// - No edges + no contradictors => every score unchanged
    ///   (bit-stable): `graph` stays 0.0 and confidence is re-scored
    ///   with factor 1.0, which reproduces the original float exactly
    ///   for the terms that were already there.
    fn apply_graph_and_contradictions(
        &self,
        query: &RecallQuery,
        as_of: Option<i64>,
        scored: &mut Vec<ScoredEntry<MemoryEntry>>,
    ) -> Result<()> {
        if scored.is_empty() {
            return Ok(());
        }
        // --- contradiction decay over the store (bounded) ---
        // The pool obeys the same SQL pre-filter as the seeds (tags,
        // pool exclusion, as-of) before its cap, so entries from
        // outside the query's scope cannot decay its candidates.
        let mut pool: Vec<MemoryEntry> = Vec::new();
        {
            let (filter_sql, filter_params) = sql_recall_filter("e", &query.tags, as_of);
            let sql = format!(
                "SELECT e.id, e.kind, e.text, e.tags_json, e.confidence, e.created_at, e.last_used_at, e.embedding_json, e.importance, e.insight_count, e.valid_from, e.valid_until, e.expired_at, e.source_text, e.state_key, e.q_utility
                 FROM memory_entries e WHERE 1 = 1{filter_sql}
                 ORDER BY e.last_used_at DESC LIMIT ?"
            );
            let mut stmt = self.conn.prepare(&sql).map_err(storage)?;
            let cap = i64::try_from(CANDIDATE_CAP).unwrap_or(500);
            let mut all_params = filter_params;
            all_params.push(Value::Integer(cap));
            let rows = stmt
                .query_map(params_from_iter(all_params), map_row_with_embedding)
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
            if !passes_tag_filter(&entry.tags, &query.tags)
                || !entry_visible_in_recall(&entry.tags, &query.tags)
            {
                continue;
            }
            if as_of.is_some_and(|t| !entry.is_valid_at(t)) {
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
            // Neighbours join after the entity/utility pass; carry their
            // learned utility so a positive utility weight still applies
            // (entity stays 0.0 — neighbours passed no text/vector floor).
            score.utility = entry.effective_q_utility();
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
        as_of: Option<i64>,
        scored: &mut Vec<ScoredEntry<MemoryEntry>>,
    ) -> Result<()> {
        let Some(query_vector) = &query.query_vector else {
            return Ok(());
        };
        let seen: HashSet<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
        let (filter_sql, filter_params) = sql_recall_filter("e", &query.tags, as_of);
        let sql = format!(
            "SELECT e.id, e.kind, e.text, e.tags_json, e.confidence, e.created_at, e.last_used_at, e.embedding_json, e.importance, e.insight_count, e.valid_from, e.valid_until, e.expired_at, e.source_text, e.state_key, e.q_utility
             FROM memory_entries e
             WHERE e.embedding_json IS NOT NULL AND e.embedding_json <> ''{filter_sql}"
        );
        let mut stmt = self.conn.prepare(&sql).map_err(storage)?;
        let rows = stmt
            .query_map(params_from_iter(filter_params), map_row_with_embedding)
            .map_err(storage)?;
        for r in rows {
            let entry = row_to_entry(r.map_err(storage)?)?;
            if seen.contains(&entry.id.to_string()) {
                continue;
            }
            if !passes_tag_filter(&entry.tags, &query.tags)
                || !entry_visible_in_recall(&entry.tags, &query.tags)
            {
                continue;
            }
            if as_of.is_some_and(|t| !entry.is_valid_at(t)) {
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
    /// Embedder failures abort the backfill with the provider error.
    /// Each vector is persisted with its own atomic UPDATE as soon as
    /// it is embedded (the embed calls are network awaits and cannot
    /// hold a transaction open), so a failure mid-run leaves the
    /// already-embedded rows embedded — a re-run simply resumes on the
    /// remaining rows. Entries already carrying a matching-dimension
    /// vector are left alone.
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

    /// Close the bi-temporal intervals of `old_id` because `new_id`
    /// supersedes it: the old row's `valid_until` becomes the new row's
    /// `valid_from` (falling back to the new row's `created_at` when no
    /// explicit validity start was set) and its `expired_at` becomes
    /// now (the transaction instant at which the supersession was
    /// recorded — deliberately the wall clock, so `expired_at` stays a
    /// recording-time fact even for back-dated validity intervals).
    /// The old row is kept (history stays queryable via
    /// [`MemoryStore::recall_as_of`]); only its intervals close.
    /// Errors when either id is unknown or both ids are equal.
    /// `add_relation` with [`RelationKind::Supersedes`] calls this for
    /// the edge's target automatically.
    pub fn apply_supersession(&self, new_id: &str, old_id: &str) -> Result<()> {
        self.with_tx(|conn| Self::apply_supersession_inner(conn, new_id, old_id))
    }

    fn apply_supersession_inner(conn: &Connection, new_id: &str, old_id: &str) -> Result<()> {
        if new_id == old_id {
            return Err(PrimeCortexError::InvalidInput(
                "memory entry cannot supersede itself".into(),
            ));
        }
        let boundary: Option<(Option<i64>, i64)> = conn
            .query_row(
                "SELECT valid_from, created_at FROM memory_entries WHERE id = ?1",
                params![new_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        let Some((valid_from, created_at)) = boundary else {
            return Err(PrimeCortexError::NotFound(format!(
                "memory entry not found: {new_id}"
            )));
        };
        let old_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memory_entries WHERE id = ?1",
                params![old_id],
                |r| r.get(0),
            )
            .map_err(storage)?;
        if old_exists == 0 {
            return Err(PrimeCortexError::NotFound(format!(
                "memory entry not found: {old_id}"
            )));
        }
        let until = valid_from.unwrap_or(created_at);
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "UPDATE memory_entries SET valid_until = ?1, expired_at = ?2 WHERE id = ?3",
            params![until, now, old_id],
        )
        .map_err(storage)?;
        Ok(())
    }

    /// Record a reuse outcome for one entry (MemRL-style): its learned
    /// utility moves toward `reward` via `Q <- Q + 0.1 * (r - Q)`
    /// (starting from neutral `0.5` when unscored), clamped to
    /// `[0, 1]` — see [`utility_update`]. Errors when the entry does
    /// not exist. Positive `utility` weight in ranking then blends
    /// the learned Q into the score.
    pub fn record_memory_outcome(&self, entry_id: &str, reward: f32) -> Result<()> {
        // SELECT-then-UPDATE inside one immediate transaction: two
        // concurrent processes can no longer lose each other's update.
        self.with_tx(|conn| {
            let current: Option<Option<f64>> = conn
                .query_row(
                    "SELECT q_utility FROM memory_entries WHERE id = ?1",
                    params![entry_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)?;
            let Some(stored) = current else {
                return Err(PrimeCortexError::NotFound(format!(
                    "memory entry not found: {entry_id}"
                )));
            };
            let next = utility_update(stored.map(|v| v as f32), reward);
            conn.execute(
                "UPDATE memory_entries SET q_utility = ?1 WHERE id = ?2",
                params![f64::from(next), entry_id],
            )
            .map_err(storage)?;
            Ok(())
        })
    }

    /// Reinforce an entry after successful reuse (raises confidence, bumps time).
    ///
    /// The step applies to the undeayed anchor (`confidence_anchor`,
    /// falling back to the stored confidence for legacy rows) and the
    /// result becomes the new anchor at `now`: reuse revalidates the
    /// entry, so a previously decay-persisted drop does not permanently
    /// cap it — and [`MemoryStore::decay_stale`] stays absolute from
    /// the new anchor. Unknown ids remain a silent no-op (historical
    /// behaviour callers rely on).
    pub fn reinforce(&self, id: &str) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn
            .execute(
                "UPDATE memory_entries
                 SET confidence = MIN(1.0, COALESCE(confidence_anchor, confidence) + ?1),
                     confidence_anchor = MIN(1.0, COALESCE(confidence_anchor, confidence) + ?1),
                     last_used_at = ?2
                 WHERE id = ?3",
                params![f64::from(REINFORCE_STEP), now, id],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Decay stale entries in place with **absolute** semantics: every
    /// entry not used for at least `min_age_secs` gets its stored
    /// confidence set to
    /// `confidence_anchor * decay_factor(now - last_used_at, half_life, floor)`
    /// (clamped to `[0, 1]`; `floor` floors the decay *factor*, not the
    /// resulting confidence). `confidence_anchor` is the undeayed
    /// confidence basis written by upsert/reinforce/dedup-merge; for
    /// legacy rows without one, the first decay call anchors at the
    /// then-stored confidence.
    ///
    /// Because the result is recomputed from the anchor — never from
    /// the previously decayed value — repeated calls with the same
    /// evidence are idempotent (same `now` ⇒ same confidence, and the
    /// second call reports `changed = 0`), while a later `now` decays
    /// further in absolute terms. The old compounding behaviour
    /// (`0.8 → 0.2 → 0.05 → 0.0125` on identical calls) is gone.
    /// Returns how many rows actually changed value.
    ///
    /// Ranking already discounts age via the recency term; this is the
    /// persisted counterpart for long-term hygiene (curator-style).
    /// The whole scan+update runs in one immediate transaction.
    pub fn decay_stale(
        &self,
        now: i64,
        half_life_secs: i64,
        min_age_secs: i64,
        floor: f32,
    ) -> Result<usize> {
        self.with_tx(|conn| Self::decay_stale_inner(conn, now, half_life_secs, min_age_secs, floor))
    }

    fn decay_stale_inner(
        conn: &Connection,
        now: i64,
        half_life_secs: i64,
        min_age_secs: i64,
        floor: f32,
    ) -> Result<usize> {
        let mut stmt = conn
            .prepare(
                "SELECT id, confidence, last_used_at, confidence_anchor
                 FROM memory_entries WHERE last_used_at < ?1",
            )
            .map_err(storage)?;
        let rows: Vec<(String, f64, i64, Option<f64>)> = stmt
            .query_map(params![now - min_age_secs], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;
        drop(stmt);
        let mut changed = 0usize;
        for (id, conf, used, anchor) in rows {
            let factor = crate::rank::decay_factor(now - used, half_life_secs, floor);
            if factor >= 0.999 {
                continue;
            }
            let anchor = anchor.unwrap_or(conf);
            let next = ((anchor as f32) * factor).clamp(0.0, 1.0);
            if (f64::from(next) - conf).abs() < 1e-12 {
                continue; // already at the absolute value for this `now`
            }
            conn.execute(
                "UPDATE memory_entries SET confidence = ?1, confidence_anchor = ?2 WHERE id = ?3",
                params![f64::from(next), anchor, id],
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
                "SELECT id, kind, text, tags_json, confidence, created_at, last_used_at, embedding_json, importance, insight_count, valid_from, valid_until, expired_at, source_text, state_key, q_utility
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
    /// Endpoint checks, the edge write and the supersession interval
    /// closing run in one immediate transaction, so an edge can never
    /// persist without its temporal effect (or vice versa).
    pub fn add_relation(
        &self,
        entry_id: &str,
        relation: RelationKind,
        target_id: &str,
        weight: f32,
    ) -> Result<()> {
        self.with_tx(|conn| {
            if entry_id == target_id {
                return Err(PrimeCortexError::InvalidInput(
                    "memory relation must not be a self-edge".into(),
                ));
            }
            for endpoint in [entry_id, target_id] {
                let exists: i64 = conn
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
            conn.execute(
                "INSERT OR REPLACE INTO memory_relations (entry_id, relation, target_id, weight)
                 VALUES (?1, ?2, ?3, ?4)",
                params![entry_id, relation.as_str(), target_id, f64::from(weight)],
            )
            .map_err(storage)?;
            // A supersedes edge also closes the bi-temporal intervals of the
            // superseded (target) entry — the graph link and the temporal
            // record are two views of the same fact.
            if relation == RelationKind::Supersedes {
                Self::apply_supersession_inner(conn, entry_id, target_id)?;
            }
            Ok(())
        })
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
    /// Relations/links and the entry itself are removed in one
    /// transaction (links/edges first), so nothing can dangle.
    pub fn delete(&self, id: &str) -> Result<bool> {
        self.with_tx(|conn| {
            conn.execute(
                "DELETE FROM memory_relations WHERE entry_id = ?1 OR target_id = ?1",
                params![id],
            )
            .map_err(storage)?;
            conn.execute(
                "DELETE FROM memory_entity_links WHERE entry_id = ?1",
                params![id],
            )
            .map_err(storage)?;
            let n = conn
                .execute("DELETE FROM memory_entries WHERE id = ?1", params![id])
                .map_err(storage)?;
            Ok(n > 0)
        })
    }

    /// Newest `limit` entries (Generative-Agents memory stream order:
    /// most recently used first). Used by reflection triggers.
    pub fn recent_entries(&self, limit: usize) -> Result<Vec<MemoryEntry>> {
        let q = crate::rank::RecallQuery::at("", chrono::Utc::now().timestamp());
        let scored = self.recall_scored(&q, limit.clamp(1, 100))?;
        Ok(scored.into_iter().map(|s| s.entry).collect())
    }

    /// Additive explicit-tag lookup (state-signature retrieval):
    /// every entry carrying at least one of `tags` (any-of,
    /// case-insensitive, via `json_each` like the recall filter),
    /// most recently used first, `limit` clamped to 1..=500.
    ///
    /// Unlike [`MemoryStore::recall_scored`] this helper applies NO
    /// pool-visibility exclusion: it is an explicit caller-side tag
    /// query, the same admissibility an `expel:`-filtered recall
    /// already grants. Callers doing state retrieval filter/score
    /// the rows themselves (repo hard filter, token overlap).
    /// Corrupt `tags_json` rows simply never match (the `json_valid`
    /// CASE mirrors [`sql_recall_filter`]).
    pub fn entries_with_any_tag(&self, tags: &[String], limit: usize) -> Result<Vec<MemoryEntry>> {
        let limit = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        let mut ors: Vec<String> = Vec::new();
        let mut params: Vec<Value> = Vec::new();
        for tag in tags {
            ors.push(
                "EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(e.tags_json) \
                 THEN e.tags_json ELSE '[]' END) je WHERE lower(je.value) = lower(?))"
                    .to_owned(),
            );
            params.push(Value::Text(tag.clone()));
        }
        params.push(Value::Integer(limit));
        let sql = format!(
            "SELECT e.id, e.kind, e.text, e.tags_json, e.confidence, e.created_at, e.last_used_at, e.embedding_json, e.importance, e.insight_count, e.valid_from, e.valid_until, e.expired_at, e.source_text, e.state_key, e.q_utility \
             FROM memory_entries e WHERE ({}) ORDER BY e.last_used_at DESC LIMIT ?",
            ors.join(" OR ")
        );
        let mut stmt = self.conn.prepare(&sql).map_err(storage)?;
        let rows = stmt
            .query_map(params_from_iter(params), map_row_with_embedding)
            .map_err(storage)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(row_to_entry(r.map_err(storage)?)?);
        }
        Ok(out)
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

/// Entry ids of `scored` ranked by one score-part accessor, descending
/// (ties: id ascending, so fusion input is deterministic).
fn rank_ids_by(
    scored: &[ScoredEntry<MemoryEntry>],
    key: fn(&crate::rank::ScoreParts) -> f32,
) -> Vec<String> {
    let mut ids: Vec<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
    let part: HashMap<String, f32> = scored
        .iter()
        .map(|s| (s.entry.id.to_string(), key(&s.score)))
        .collect();
    ids.sort_by(|a, b| {
        part.get(b)
            .copied()
            .unwrap_or(0.0)
            .partial_cmp(&part.get(a).copied().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(b))
    });
    ids
}

/// Replace each candidate's total with its normalised RRF score
/// (best fused candidate = 1.0) over the total/text/recency rankings —
/// plus the vector ranking when any candidate carries vector signal.
/// Other score parts are left untouched for inspection.
fn apply_rrf_fusion(scored: &mut [ScoredEntry<MemoryEntry>]) {
    if scored.len() < 2 {
        return;
    }
    let by_total = rank_ids_by(scored, |p| p.total);
    let by_text = rank_ids_by(scored, |p| p.text);
    let by_recency = rank_ids_by(scored, |p| p.recency);
    let by_vector = rank_ids_by(scored, |p| p.vector);
    let mut rankings: Vec<&[String]> = vec![&by_total, &by_text, &by_recency];
    if scored.iter().any(|s| s.score.vector > 0.0) {
        rankings.push(&by_vector);
    }
    let fused = rrf_fuse(&rankings, 60.0);
    let Some(best) = fused.first().map(|(_, score)| *score) else {
        return;
    };
    if best <= 0.0 {
        return;
    }
    let fused_map: HashMap<String, f64> = fused.into_iter().collect();
    for hit in scored.iter_mut() {
        let score = fused_map
            .get(&hit.entry.id.to_string())
            .copied()
            .unwrap_or(0.0);
        hit.score.total = ((score / best) as f32).clamp(0.0, 1.0);
    }
}

pub(crate) fn storage(e: rusqlite::Error) -> PrimeCortexError {
    PrimeCortexError::Storage(e.to_string())
}

/// Whitespace/`IF NOT EXISTS`-insensitive normal form of a trigger
/// definition, for drift comparison against [`TRIGGER_STATEMENTS`].
fn normalize_trigger_sql(sql: &str) -> String {
    let lowered = sql.to_lowercase().replace("if not exists", " ");
    lowered
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(';')
        .trim()
        .to_owned()
}

/// Whether `entry_tags` mark the entry as an ExpeL experience-pool
/// trajectory (tagged [`POOL_SUCCESS_TAG`] / [`POOL_FAILURE_TAG`]).
/// Pool trajectories are raw run logs for insight extraction — they
/// must not pollute ordinary recall (see [`entry_visible_in_recall`]).
fn entry_is_pool(tags: &[String]) -> bool {
    tags.iter().any(|t| {
        t.eq_ignore_ascii_case(POOL_SUCCESS_TAG) || t.eq_ignore_ascii_case(POOL_FAILURE_TAG)
    })
}

/// Whether a recall query explicitly asks for pool trajectories: any
/// `expel:`-prefixed filter tag (the pool tags themselves or an
/// `expel:<task>` scope) makes pool entries admissible — they still
/// have to pass the normal any-of tag filter.
fn query_allows_pool(query_tags: &[String]) -> bool {
    query_tags
        .iter()
        .any(|t| t.to_lowercase().starts_with("expel:"))
}

/// Default-recall visibility: pool trajectories stay out of
/// `recall`/`recall_scored` unless the query explicitly filters by an
/// `expel:` tag. Insights (`kind=insight`, never pool-tagged by the
/// ExpeL helpers) are unaffected and stay visible.
fn entry_visible_in_recall(entry_tags: &[String], query_tags: &[String]) -> bool {
    !entry_is_pool(entry_tags) || query_allows_pool(query_tags)
}

/// SQL fragment (plus bound params, in order) applying the tag filter,
/// the ExpeL-pool exclusion and the bi-temporal as-of predicate
/// *inside* the candidate query, so `LIMIT` (the candidate cap) only
/// ever cuts already-filtered rows. Without this, a tag/as-of query
/// whose hits sit beyond the newest/best 500 rows returned nothing.
///
/// - Tags: `EXISTS` over `json_each(tags_json)` (any-of, case-insensitive;
///   the `json_valid` CASE keeps corrupt `tags_json` from erroring the
///   whole query — such rows simply fail the tag filter, exactly like
///   the Rust-side [`passes_tag_filter`] fallback they pair with).
/// - Pool: when the query does not explicitly ask for `expel:` entries,
///   rows carrying a pool tag are excluded (`NOT EXISTS`).
/// - As-of: mirrors [`MemoryEntry::is_valid_at`] on both axes
///   (`COALESCE(valid_from, created_at)` start, open `None` ends).
///
/// The Rust-side checks remain as the authoritative post-filter; this
/// SQL is the pre-filter that makes the cap correct.
fn sql_recall_filter(
    alias: &str,
    query_tags: &[String],
    as_of: Option<i64>,
) -> (String, Vec<Value>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();
    let tags_json =
        format!("CASE WHEN json_valid({alias}.tags_json) THEN {alias}.tags_json ELSE '[]' END");
    if !query_tags.is_empty() {
        let mut ors: Vec<String> = Vec::new();
        for tag in query_tags {
            ors.push(format!(
                "EXISTS (SELECT 1 FROM json_each({tags_json}) je WHERE lower(je.value) = lower(?))"
            ));
            params.push(Value::Text(tag.clone()));
        }
        clauses.push(format!("({})", ors.join(" OR ")));
    }
    if !query_allows_pool(query_tags) {
        clauses.push(format!(
            "NOT EXISTS (SELECT 1 FROM json_each({tags_json}) je \
             WHERE lower(je.value) = lower(?) OR lower(je.value) = lower(?))"
        ));
        params.push(Value::Text(POOL_SUCCESS_TAG.to_owned()));
        params.push(Value::Text(POOL_FAILURE_TAG.to_owned()));
    }
    if let Some(as_of) = as_of {
        clauses.push(format!(
            "({alias}.created_at <= ? AND ({alias}.expired_at IS NULL OR ? < {alias}.expired_at) \
             AND COALESCE({alias}.valid_from, {alias}.created_at) <= ? \
             AND ({alias}.valid_until IS NULL OR ? < {alias}.valid_until))"
        ));
        for _ in 0..4 {
            params.push(Value::Integer(as_of));
        }
    }
    if clauses.is_empty() {
        (String::new(), params)
    } else {
        (format!(" AND {}", clauses.join(" AND ")), params)
    }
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
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<f64>,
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
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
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
    let valid_from: Option<i64> = row.get(11)?;
    let valid_until: Option<i64> = row.get(12)?;
    let expired_at: Option<i64> = row.get(13)?;
    let source_text: Option<String> = row.get(14)?;
    let state_key: Option<String> = row.get(15)?;
    let q_utility: Option<f64> = row.get(16)?;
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
        valid_from,
        valid_until,
        expired_at,
        source_text,
        state_key,
        q_utility: q_utility.map(|v| v as f32),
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
            entity: 0.0,
            utility: 0.5,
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
    (
        id,
        kind,
        text,
        tags_json,
        conf,
        created,
        used,
        embedding_json,
        importance,
        insight_count,
        valid_from,
        valid_until,
        expired_at,
        source_text,
        state_key,
        q_utility,
    ): MemoryRow,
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
        valid_from,
        valid_until,
        expired_at,
        source_text,
        state_key,
        q_utility: q_utility.map(|v| v as f32),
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
            entity: 0.0,
            utility: 0.0,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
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

    /// M-01 pin (audit repro): a same-id `INSERT OR REPLACE` used to
    /// leave a ghost row in the external-content FTS5 index, after
    /// which every recall touching the old terms failed with
    /// `fts5: missing row` in the same process. The upsert is now a
    /// rowid-stable `ON CONFLICT(id) DO UPDATE` in a transaction.
    #[test]
    fn same_id_upsert_replaces_text_without_fts_ghost_rows() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = entry(MemoryKind::Fact, "alpha beta sharedterm", 0.9, NOW);
        let id = e.id.to_string();
        store.upsert(&e).expect("first insert");
        e.text = "gamma delta sharedterm".to_owned();
        store.upsert(&e).expect("same-id replace");
        assert_eq!(store.len().expect("len"), 1);
        let hits = store.recall("gamma", 5).expect("recall new term");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].text.contains("gamma"));
        // The exact audit failure: recalling the OLD term must not
        // error with `fts5: missing row` — it simply finds nothing.
        let old = store
            .recall("beta", 5)
            .expect("recall old term must not error");
        assert!(old.is_empty(), "old term gone after replace: {old:?}");
        let shared = store
            .recall("sharedterm", 5)
            .expect("recall shared term must not error");
        assert_eq!(shared.len(), 1);
        // A second rotation stays clean too.
        let mut e2 = store.get(&id).expect("get").expect("row");
        e2.text = "epsilon zeta sharedterm".to_owned();
        store.upsert(&e2).expect("second same-id replace");
        assert_eq!(store.recall("epsilon", 5).expect("epsilon").len(), 1);
        assert!(store.recall("gamma", 5).expect("gamma gone").is_empty());
        assert_eq!(
            store.recall("sharedterm", 5).expect("shared again").len(),
            1
        );
        assert_eq!(store.len().expect("len"), 1);
    }

    /// M-06 pin: the runtime dedup merge must re-point the retired
    /// row's relations at the survivor (no dangling edges) and merge
    /// the counts instead of silently dropping the incoming side.
    #[test]
    fn dedup_merge_repoints_relations_and_merges_counts() {
        let store = MemoryStore::in_memory().expect("store");
        let mut survivor = entry(MemoryKind::Fact, "alpha fact", 0.5, NOW - DAY);
        survivor.tags = vec!["keep".to_owned()];
        survivor.importance = Some(3);
        survivor.insight_count = Some(2);
        let survivor_id = survivor.id.to_string();
        store.upsert(&survivor).expect("survivor");
        let mut stray = entry(MemoryKind::Fact, "beta fact", 0.9, NOW);
        let stray_id = stray.id.to_string();
        store.upsert(&stray).expect("stray row");
        let x = entry(MemoryKind::Fact, "gamma fact", 0.9, NOW);
        let x_id = x.id.to_string();
        let y = entry(MemoryKind::Fact, "delta fact", 0.9, NOW);
        let y_id = y.id.to_string();
        store.upsert(&x).expect("x");
        store.upsert(&y).expect("y");
        // Edges of the stray row (and a colliding survivor edge).
        store
            .add_relation(&stray_id, RelationKind::Supports, &x_id, 0.9)
            .expect("stray->x");
        store
            .add_relation(&survivor_id, RelationKind::Supports, &x_id, 0.3)
            .expect("survivor->x");
        store
            .add_relation(&y_id, RelationKind::Extends, &stray_id, 0.6)
            .expect("y->stray");
        store
            .add_relation(&stray_id, RelationKind::Supports, &survivor_id, 0.8)
            .expect("stray->survivor (becomes self-edge, dropped)");

        // Re-upsert the stray's id with the survivor's normalized text:
        // this is the merge path.
        stray.text = "ALPHA fact!!".to_owned();
        stray.confidence = 0.7;
        stray.tags = vec!["plus".to_owned()];
        stray.importance = Some(7);
        stray.insight_count = Some(4);
        let kept = store.upsert(&stray).expect("merge upsert");
        assert_eq!(kept, survivor_id);
        assert!(store.get(&stray_id).expect("get stray").is_none());
        assert!(store.relations_of(&stray_id).expect("of stray").is_empty());
        assert!(store.relations_to(&stray_id).expect("to stray").is_empty());

        let merged = store.get(&survivor_id).expect("get").expect("survivor");
        assert_eq!(merged.importance, Some(7), "importance = max(3, 7)");
        assert_eq!(merged.insight_count, Some(6), "insight_count = 2 + 4");
        assert!(
            (merged.confidence - 0.78).abs() < 1e-6,
            "max(0.5, 0.7) + 0.08: {}",
            merged.confidence
        );
        assert_eq!(merged.last_used_at, NOW, "last_used_at = max");
        assert_eq!(merged.created_at, survivor.created_at, "created_at = min");
        assert!(merged.tags.iter().any(|t| t == "keep"));
        assert!(merged.tags.iter().any(|t| t == "plus"));

        let out = store.relations_of(&survivor_id).expect("of survivor");
        assert_eq!(out.len(), 1, "no self-edge, one survivor edge: {out:?}");
        assert_eq!(out[0].relation, RelationKind::Supports);
        assert_eq!(out[0].target_id, x_id);
        assert!(
            (out[0].weight - 0.9).abs() < 1e-6,
            "collision keeps max weight"
        );
        let incoming = store.relations_to(&survivor_id).expect("to survivor");
        assert_eq!(incoming.len(), 1, "y->stray re-pointed: {incoming:?}");
        assert_eq!(incoming[0].entry_id, y_id);
        assert_eq!(incoming[0].relation, RelationKind::Extends);
    }

    /// M-12 pin: `decay_stale` is absolute (anchor-based), so repeated
    /// calls with the same evidence are idempotent instead of
    /// compounding (0.8 -> 0.2 -> 0.05 -> 0.0125).
    #[test]
    fn decay_stale_is_absolute_and_idempotent() {
        let store = MemoryStore::in_memory().expect("store");
        let stale = entry(MemoryKind::Fact, "stale fact", 0.8, NOW - 60 * DAY);
        let stale_id = stale.id.to_string();
        store.upsert(&stale).expect("stale");
        let fresh = entry(MemoryKind::Fact, "fresh fact", 0.8, NOW);
        let fresh_id = fresh.id.to_string();
        store.upsert(&fresh).expect("fresh");

        let first = store
            .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay 1");
        assert_eq!(first, 1);
        let conf = |s: &MemoryStore| s.get(&stale_id).expect("get").expect("row").confidence;
        assert!((conf(&store) - 0.2).abs() < 1e-5, "0.8 * 0.25");
        for _ in 0..2 {
            let again = store
                .decay_stale(NOW, 30 * DAY, 7 * DAY, 0.0)
                .expect("decay again");
            assert_eq!(again, 0, "same evidence must be a no-op");
            assert!((conf(&store) - 0.2).abs() < 1e-5, "no compounding");
        }
        // Later instant: absolute from the anchor (90 d -> factor 0.125
        // -> 0.1), not compounded off the already-decayed 0.2. The
        // formerly fresh entry is now 30 d old (factor 0.5 -> 0.4),
        // so both rows change exactly once.
        let later = store
            .decay_stale(NOW + 30 * DAY, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay later");
        assert_eq!(later, 2);
        assert!((conf(&store) - 0.1).abs() < 1e-5, "anchor 0.8 * 0.125");
        let fresh_conf = store
            .get(&fresh_id)
            .expect("get fresh")
            .expect("fresh row")
            .confidence;
        assert!((fresh_conf - 0.4).abs() < 1e-5, "fresh anchor 0.8 * 0.5");
        let later_again = store
            .decay_stale(NOW + 30 * DAY, 30 * DAY, 7 * DAY, 0.0)
            .expect("decay later again");
        assert_eq!(later_again, 0);
        // Reinforce revalidates from the anchor: 0.8 + 0.05.
        store.reinforce(&stale_id).expect("reinforce");
        assert!(
            (conf(&store) - 0.85).abs() < 1e-6,
            "anchor-based reinforce: {}",
            conf(&store)
        );
    }

    /// M-03 pin (empty-query/tag path): the candidate cap must apply
    /// after the tag filter, so a tagged entry older than the newest
    /// 500 rows is still found.
    #[test]
    fn tag_filter_applies_before_candidate_cap() {
        let store = MemoryStore::in_memory().expect("store");
        let mut target = entry(
            MemoryKind::Fact,
            "rare tagged target",
            0.9,
            NOW - 1000 * DAY,
        );
        target.tags = vec!["target:big".to_owned()];
        let target_id = target.id.to_string();
        store.upsert(&target).expect("target");
        for i in 0..510 {
            let mut f = entry(
                MemoryKind::Fact,
                format!("filler number {i} common words").as_str(),
                0.5,
                NOW - i64::from(i) * 60,
            );
            f.tags = vec!["filler".to_owned()];
            store.upsert(&f).expect("filler");
        }
        let mut q = RecallQuery::at("", NOW);
        q.tags = vec!["target:big".to_owned()];
        let hits = store.recall_scored(&q, 10).expect("tagged recall");
        assert_eq!(hits.len(), 1, "target beyond the 500 cap must surface");
        assert_eq!(hits[0].entry.id.to_string(), target_id);
    }

    /// Neon crosscheck: ExpeL pool trajectories stay out of default
    /// recall, surface only with an explicit `expel:` tag filter, and
    /// insights / ordinary facts remain visible.
    #[test]
    fn pool_trajectories_excluded_from_default_recall() {
        let store = MemoryStore::in_memory().expect("store");
        let success_id =
            crate::expel::pool_add(&store, "fix-flaky", "reproduced race then fixed", true)
                .expect("pool success");
        let failure_id = crate::expel::pool_add(
            &store,
            "fix-flaky",
            "patched blindly without reproducing",
            false,
        )
        .expect("pool failure");
        let insight_id = crate::expel::apply_insight_op(
            &store,
            None,
            crate::expel::InsightOp::Add {
                text: "always reproduce races first".to_owned(),
            },
        )
        .expect("insight add")
        .expect("insight id");
        let fact = entry(MemoryKind::Fact, "ordinary kitchen fact", 0.9, NOW);
        let fact_id = fact.id.to_string();
        store.upsert(&fact).expect("fact");

        let default_q = RecallQuery::at("", NOW);
        let default_hits = store
            .recall_scored(&default_q, 100)
            .expect("default recall");
        let default_ids: Vec<String> = default_hits
            .iter()
            .map(|h| h.entry.id.to_string())
            .collect();
        assert!(
            !default_ids.contains(&success_id),
            "pool success hidden: {default_ids:?}"
        );
        assert!(!default_ids.contains(&failure_id), "pool failure hidden");
        assert!(default_ids.contains(&insight_id), "insight stays visible");
        assert!(
            default_ids.contains(&fact_id),
            "ordinary fact stays visible"
        );
        // FTS path too: pool text terms must not surface by default.
        let fts_hits = store.recall("reproduced race", 10).expect("fts recall");
        assert!(
            !fts_hits.iter().any(|h| h.id.to_string() == success_id),
            "pool hidden on FTS path: {fts_hits:?}"
        );

        let mut tagged = RecallQuery::at("", NOW);
        tagged.tags = vec!["expel:success".to_owned()];
        let tagged_hits = store
            .recall_scored(&tagged, 10)
            .expect("expel-tagged recall");
        assert!(
            tagged_hits
                .iter()
                .any(|h| h.entry.id.to_string() == success_id),
            "pool visible with explicit expel: filter"
        );
        assert!(
            !tagged_hits
                .iter()
                .any(|h| h.entry.id.to_string() == failure_id),
            "any-of tag filter still applies"
        );
        let mut task_q = RecallQuery::at("reproduced", NOW);
        task_q.tags = vec!["expel:fix-flaky".to_owned()];
        let task_hits = store.recall_scored(&task_q, 10).expect("task recall");
        assert!(
            task_hits
                .iter()
                .any(|h| h.entry.id.to_string() == success_id),
            "pool visible via expel:<task> filter: {task_hits:?}"
        );
    }

    #[test]
    fn open_sets_wal_busy_timeout_foreign_keys_and_user_version() {
        let dir = std::env::temp_dir().join(format!("pc10-pragma-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let store = MemoryStore::open(&path).expect("open");
            let journal_mode: String = store
                .conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .expect("journal_mode");
            assert_eq!(journal_mode, "wal");
            let busy: i64 = store
                .conn
                .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                .expect("busy_timeout");
            assert_eq!(busy, BUSY_TIMEOUT_MS);
            let fk: i64 = store
                .conn
                .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                .expect("foreign_keys");
            assert_eq!(fk, 1);
            let version: i64 = store
                .conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .expect("user_version");
            assert_eq!(version, SCHEMA_VERSION);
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

#[cfg(test)]
mod v2_tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 24 * 3600;

    fn entry(kind: MemoryKind, text: &str, conf: f32, used: i64) -> MemoryEntry {
        let mut e = MemoryEntry::new(kind, text);
        e.confidence = conf;
        e.created_at = used - 10 * DAY;
        e.last_used_at = used;
        e
    }

    fn timed(text: &str, created: i64) -> MemoryEntry {
        let mut e = entry(MemoryKind::Fact, text, 0.9, created);
        e.created_at = created;
        e.last_used_at = created;
        e
    }

    fn ids(entries: &[MemoryEntry]) -> Vec<String> {
        entries.iter().map(|e| e.id.to_string()).collect()
    }

    #[test]
    fn old_schema_db_migrates_without_data_loss() {
        let dir = std::env::temp_dir().join(format!("pc8-migration-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        // Hand-build a pre-v2 database: no v2 columns, no normalized_text,
        // no FTS, no triggers — exactly what an old install left behind.
        {
            let conn = rusqlite::Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE memory_entries (
                    id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    text TEXT NOT NULL,
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    confidence REAL NOT NULL,
                    created_at INTEGER NOT NULL,
                    last_used_at INTEGER NOT NULL
                 );
                 INSERT INTO memory_entries (id, kind, text, tags_json, confidence, created_at, last_used_at)
                 VALUES ('11111111-1111-1111-1111-111111111111', 'fact', 'legacy alpha fact', '[]', 0.7, 1000, 2000);",
            )
            .expect("legacy db");
        }
        {
            let store = MemoryStore::open(&path).expect("open migrates");
            assert_eq!(store.len().expect("len"), 1);
            let got = store
                .get("11111111-1111-1111-1111-111111111111")
                .expect("get")
                .expect("legacy row survives");
            assert_eq!(got.text, "legacy alpha fact");
            assert_eq!(got.confidence, 0.7);
            assert_eq!(got.valid_from, None);
            assert_eq!(got.valid_until, None);
            assert_eq!(got.expired_at, None);
            assert_eq!(got.source_text, None);
            assert_eq!(got.state_key, None);
            assert_eq!(got.q_utility, None);
            let hits = store.recall("legacy", 5).expect("recall");
            assert_eq!(hits.len(), 1);
            // New fields are writable after migration.
            let mut updated = got.clone();
            updated.valid_from = Some(1500);
            updated.q_utility = Some(0.8);
            store.upsert(&updated).expect("upsert after migration");
            let again = store.get(&got.id.to_string()).expect("get").expect("row");
            assert_eq!(again.valid_from, Some(1500));
            assert_eq!(again.q_utility, Some(0.8));
        }
        // Reopen stays idempotent.
        let store = MemoryStore::open(&path).expect("reopen");
        assert_eq!(store.len().expect("len"), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn as_of_recall_filters_both_temporal_axes() {
        let store = MemoryStore::in_memory().expect("store");
        let mut past = timed("temporal past fact", NOW - 20 * DAY);
        past.valid_from = Some(NOW - 10 * DAY);
        past.valid_until = Some(NOW + 10 * DAY);
        let mut future = timed("temporal future fact", NOW - 20 * DAY);
        future.valid_from = Some(NOW + 10 * DAY);
        let mut expired = timed("temporal expired fact", NOW - 20 * DAY);
        expired.expired_at = Some(NOW - 5 * DAY);
        for e in [&past, &future, &expired] {
            store.upsert(e).expect("upsert");
        }
        let (past_id, future_id, expired_id) = (
            past.id.to_string(),
            future.id.to_string(),
            expired.id.to_string(),
        );
        // At NOW: past valid, future not yet valid, expired already closed.
        let now_ids = ids(&store.recall_as_of("temporal", 10, NOW).expect("as_of now"));
        assert!(now_ids.contains(&past_id), "{now_ids:?}");
        assert!(!now_ids.contains(&future_id), "{now_ids:?}");
        assert!(!now_ids.contains(&expired_id), "{now_ids:?}");
        // In the past (before past.valid_from, before future.valid_from,
        // after expired.created): only the then-current row shows.
        let then_ids = ids(&store
            .recall_as_of("temporal", 10, NOW - 15 * DAY)
            .expect("as_of past"));
        assert!(then_ids.contains(&expired_id), "{then_ids:?}");
        assert!(!then_ids.contains(&past_id), "{then_ids:?}");
        assert!(!then_ids.contains(&future_id), "{then_ids:?}");
        // After past.valid_until it drops out; future has begun.
        let later_ids = ids(&store
            .recall_as_of("temporal", 10, NOW + 20 * DAY)
            .expect("as_of later"));
        assert!(later_ids.contains(&future_id), "{later_ids:?}");
        assert!(!later_ids.contains(&past_id), "{later_ids:?}");
        // Plain recall() is the unfiltered current view: all three.
        let current_ids = ids(&store.recall("temporal", 10).expect("recall"));
        assert!(current_ids.contains(&past_id), "{current_ids:?}");
        assert!(current_ids.contains(&future_id), "{current_ids:?}");
        assert!(current_ids.contains(&expired_id), "{current_ids:?}");
    }

    #[test]
    fn supersession_closes_intervals_and_supersedes_links_hook() {
        let store = MemoryStore::in_memory().expect("store");
        let old = timed("version one statement", NOW - 30 * DAY);
        let mut new = timed("version two statement", NOW - DAY);
        new.valid_from = Some(NOW - DAY);
        store.upsert(&old).expect("old");
        store.upsert(&new).expect("new");
        store
            .apply_supersession(&new.id.to_string(), &old.id.to_string())
            .expect("supersede");
        let closed = store
            .get(&old.id.to_string())
            .expect("get")
            .expect("old row kept");
        assert_eq!(
            closed.valid_until,
            Some(NOW - DAY),
            "valid_until = new.valid_from"
        );
        assert!(
            closed.expired_at.is_some(),
            "expired_at = recording instant"
        );
        // Before the boundary the old fact was the visible one...
        let before = ids(&store
            .recall_as_of("version", 10, NOW - 2 * DAY)
            .expect("as_of before"));
        assert!(before.contains(&old.id.to_string()), "{before:?}");
        assert!(!before.contains(&new.id.to_string()), "{before:?}");
        // ...at NOW the new fact holds and the old interval is closed.
        let now_ids = ids(&store.recall_as_of("version", 10, NOW).expect("as_of now"));
        assert!(now_ids.contains(&new.id.to_string()), "{now_ids:?}");
        assert!(!now_ids.contains(&old.id.to_string()), "{now_ids:?}");

        // Fallback: no valid_from on the new row -> its created_at bounds.
        let old2 = timed("channel note one", NOW - 30 * DAY);
        let new2 = timed("channel note two", NOW - 3 * DAY);
        store.upsert(&old2).expect("old2");
        store.upsert(&new2).expect("new2");
        store
            .add_relation(
                &new2.id.to_string(),
                RelationKind::Supersedes,
                &old2.id.to_string(),
                1.0,
            )
            .expect("supersedes edge");
        let closed2 = store.get(&old2.id.to_string()).expect("get").expect("row");
        assert_eq!(
            closed2.valid_until,
            Some(NOW - 3 * DAY),
            "created_at fallback"
        );
        assert!(closed2.expired_at.is_some());

        // Self-supersession and unknown ids are rejected.
        assert!(
            store
                .apply_supersession(&new.id.to_string(), &new.id.to_string())
                .is_err()
        );
        assert!(
            store
                .apply_supersession("00000000-0000-0000-0000-000000000099", &old.id.to_string())
                .is_err()
        );
        assert!(
            store
                .apply_supersession(&new.id.to_string(), "00000000-0000-0000-0000-000000000099")
                .is_err()
        );
    }

    #[test]
    fn entity_boost_lifts_match_only_with_positive_weight_and_floor() {
        let store = MemoryStore::in_memory().expect("store");
        let mut a = entry(MemoryKind::Fact, "deploy Alpha server", 0.9, NOW);
        a.tags = vec!["entity:Alpha".into()];
        let mut b = entry(MemoryKind::Fact, "deploy Beta server", 0.9, NOW);
        b.tags = vec!["entity:Beta".into()];
        // Matches the entity tag but neither query term: no text floor,
        // so it must never be lifted into the results by the boost.
        let mut c = entry(MemoryKind::Fact, "unrelated gamma notes", 0.9, NOW);
        c.tags = vec!["entity:Alpha".into()];
        for e in [&a, &b, &c] {
            store.upsert(e).expect("upsert");
        }
        let mut off = RecallQuery::at("deploy Alpha server", NOW);
        off.weights.graph = 0.0;
        off.weights.entity = 0.0;
        off.weights.utility = 0.0;
        let base = store.recall_scored(&off, 10).expect("base recall");
        let base_a = base.iter().find(|h| h.entry.id == a.id).expect("a present");
        assert_eq!(base_a.score.entity, 0.0, "zero weight: no entity term");
        assert!(
            !base.iter().any(|h| h.entry.id == c.id),
            "c has no text floor"
        );

        let mut on = RecallQuery::at("deploy Alpha server", NOW);
        on.weights.graph = 0.0;
        on.weights.utility = 0.0;
        on.weights.entity = 0.5;
        let boosted = store.recall_scored(&on, 10).expect("boosted recall");
        let hit_a = boosted
            .iter()
            .find(|h| h.entry.id == a.id)
            .expect("a present");
        let hit_b = boosted
            .iter()
            .find(|h| h.entry.id == b.id)
            .expect("b present");
        // Alpha link weight 1.0 (only entity, first in text), n_linked 1
        // => boost = 1.0 * 0.5 / 1 = 0.5; Beta entry matches no query entity.
        assert!((hit_a.score.entity - 0.5).abs() < 1e-6, "{:?}", hit_a.score);
        assert_eq!(hit_b.score.entity, 0.0);
        assert!(
            hit_a.score.total > base_a.score.total,
            "boost lifts the match"
        );
        assert!(
            !boosted.iter().any(|h| h.entry.id == c.id),
            "entity boost must not surface floor-less entries"
        );
    }

    #[test]
    fn utility_blend_and_record_memory_outcome() {
        let store = MemoryStore::in_memory().expect("store");
        let mut x = entry(MemoryKind::Fact, "utility alpha report", 0.9, NOW);
        x.q_utility = Some(1.0);
        let mut y = entry(MemoryKind::Fact, "utility beta report", 0.9, NOW);
        y.q_utility = Some(0.0);
        store.upsert(&x).expect("x");
        store.upsert(&y).expect("y");

        // Zero utility weight: learned Q must not move the total.
        let mut off = RecallQuery::at("utility report", NOW);
        off.weights.graph = 0.0;
        off.weights.utility = 0.0;
        off.weights.entity = 0.0;
        let base = store.recall_scored(&off, 10).expect("base");
        let bx = base.iter().find(|h| h.entry.id == x.id).expect("x");
        let by = base.iter().find(|h| h.entry.id == y.id).expect("y");
        assert!(
            (bx.score.total - by.score.total).abs() < 1e-6,
            "symmetric fixtures"
        );

        let mut on = RecallQuery::at("utility report", NOW);
        // Isolate the utility term (other weights 0) so the blend is
        // visible without the [0, 1] total clamp eating it.
        on.weights = crate::rank::RankWeights {
            text: 0.0,
            recency: 0.0,
            confidence: 0.0,
            tag: 0.0,
            vector: 0.0,
            graph: 0.0,
            entity: 0.0,
            utility: 0.5,
            fusion: FusionMode::WeightedSum,
            sigmoid_bm25: false,
        };
        let blended = store.recall_scored(&on, 10).expect("blended");
        let hx = blended.iter().find(|h| h.entry.id == x.id).expect("x");
        let hy = blended.iter().find(|h| h.entry.id == y.id).expect("y");
        assert_eq!(hx.score.utility, 1.0);
        assert_eq!(hy.score.utility, 0.0);
        assert!(hx.score.total > hy.score.total + 0.4, "Q blends anteilig");

        // Outcome learning: Q <- Q + 0.1 * (r - Q) from neutral 0.5.
        let mut z = entry(MemoryKind::Fact, "outcome learning entry", 0.5, NOW);
        z.q_utility = None;
        let zid = z.id.to_string();
        store.upsert(&z).expect("z");
        store.record_memory_outcome(&zid, 1.0).expect("reward");
        let after = store.get(&zid).expect("get").expect("row");
        assert!((after.q_utility.expect("q") - 0.55).abs() < 1e-6);
        store.record_memory_outcome(&zid, 0.0).expect("penalty");
        let after2 = store.get(&zid).expect("get").expect("row");
        assert!((after2.q_utility.expect("q") - 0.495).abs() < 1e-6);
        assert!(
            store
                .record_memory_outcome("00000000-0000-0000-0000-000000000099", 1.0)
                .is_err()
        );
    }

    #[test]
    fn v2_fields_persist_through_upsert_and_recall() {
        let store = MemoryStore::in_memory().expect("store");
        let mut e = entry(MemoryKind::Fact, "provenance check entry", 0.9, NOW);
        e.valid_from = Some(NOW - DAY);
        e.valid_until = Some(NOW + DAY);
        e.source_text = Some("verbatim snippet from the transcript".into());
        e.state_key = Some("project:provenance".into());
        e.q_utility = Some(0.8);
        store.upsert(&e).expect("upsert");
        let got = store.get(&e.id.to_string()).expect("get").expect("row");
        assert_eq!(got.valid_from, Some(NOW - DAY));
        assert_eq!(got.valid_until, Some(NOW + DAY));
        assert_eq!(got.expired_at, None);
        assert_eq!(
            got.source_text.as_deref(),
            Some("verbatim snippet from the transcript")
        );
        assert_eq!(got.state_key.as_deref(), Some("project:provenance"));
        assert_eq!(got.q_utility, Some(0.8));
        let hits = store.recall("provenance", 5).expect("recall");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].source_text, got.source_text,
            "recall carries source_text"
        );
    }

    #[test]
    fn rrf_fusion_reranks_candidates_when_enabled() {
        let store = MemoryStore::in_memory().expect("store");
        store
            .upsert(&entry(MemoryKind::Fact, "fusion alpha strong", 0.9, NOW))
            .expect("a");
        store
            .upsert(&entry(MemoryKind::Fact, "fusion beta", 0.9, NOW))
            .expect("b");
        let mut weighted = RecallQuery::at("fusion alpha strong", NOW);
        weighted.weights.graph = 0.0;
        let base = store.recall_scored(&weighted, 10).expect("weighted");
        assert_eq!(base.len(), 2);
        let mut fused_q = RecallQuery::at("fusion alpha strong", NOW);
        fused_q.weights.graph = 0.0;
        fused_q.weights.fusion = FusionMode::Rrf;
        let fused = store.recall_scored(&fused_q, 10).expect("rrf");
        assert_eq!(fused.len(), 2);
        // Normalised RRF totals: best fused candidate = 1.0 exactly.
        assert!(
            (fused[0].score.total - 1.0).abs() < 1e-6,
            "{:?}",
            fused[0].score
        );
        assert!(fused[0].score.total > fused[1].score.total);
        // The strong text+total winner stays first under fusion too.
        assert_eq!(fused[0].entry.text, "fusion alpha strong");
    }

    /// M-03 pin (as-of path): an entry valid at `as_of` but outside the
    /// newest 500 rows must still be found — the as-of predicate runs
    /// in SQL before the candidate cap.
    #[test]
    fn as_of_recall_finds_entry_beyond_candidate_cap() {
        let store = MemoryStore::in_memory().expect("store");
        let target = timed("ancient valid fact", NOW - 1000 * DAY);
        let target_id = target.id.to_string();
        store.upsert(&target).expect("target");
        for i in 0..510 {
            let f = timed(
                &format!("fresh filler {i}"),
                NOW - 10 * DAY + i64::from(i) * 60,
            );
            store.upsert(&f).expect("filler");
        }
        // At NOW-500d the fillers did not exist yet (created later);
        // the target was valid. Old code took the 500 newest rows
        // first and filtered them all away -> 0 hits.
        let hits = store
            .recall_as_of("", 10, NOW - 500 * DAY)
            .expect("as_of recall");
        assert_eq!(hits.len(), 1, "only the then-valid target: {hits:?}");
        assert_eq!(hits[0].id.to_string(), target_id);
        let fts_hits = store
            .recall_as_of("ancient", 10, NOW - 500 * DAY)
            .expect("as_of fts recall");
        assert!(
            fts_hits.iter().any(|h| h.id.to_string() == target_id),
            "FTS as-of finds the target too"
        );
    }

    /// M-05 pin: legacy rows with `entity:` tags get their
    /// `memory_entity_links` backfilled by the versioned migration,
    /// and `user_version` is stamped.
    #[test]
    fn legacy_entity_links_backfilled_on_migration() {
        let dir = std::env::temp_dir().join(format!("pc10-entity-backfill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let conn = rusqlite::Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE memory_entries (
                    id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    text TEXT NOT NULL,
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    confidence REAL NOT NULL,
                    created_at INTEGER NOT NULL,
                    last_used_at INTEGER NOT NULL
                 );
                 INSERT INTO memory_entries (id, kind, text, tags_json, confidence, created_at, last_used_at)
                 VALUES ('22222222-2222-2222-2222-222222222222', 'fact', 'deploy Alpha server',
                         '[\"entity:Alpha\"]', 0.9, 1000, 2000);",
            )
            .expect("legacy db");
        }
        let store = MemoryStore::open(&path).expect("open migrates");
        let (tag, weight): (String, f64) = store
            .conn
            .query_row(
                "SELECT entity_tag, weight FROM memory_entity_links WHERE entry_id = ?1",
                params!["22222222-2222-2222-2222-222222222222"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("entity link backfilled for legacy row");
        assert_eq!(tag, "entity:alpha");
        assert!(
            (weight - 1.0).abs() < 1e-9,
            "primary entity weight: {weight}"
        );
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, SCHEMA_VERSION);
        // And the boost actually fires through recall now.
        let q = RecallQuery::at("deploy Alpha server", 3000);
        let hits = store.recall_scored(&q, 5).expect("recall");
        let hit = hits
            .iter()
            .find(|h| h.entry.id.to_string() == "22222222-2222-2222-2222-222222222222")
            .expect("legacy row recalled");
        assert!(hit.score.entity > 0.0, "entity boost live: {:?}", hit.score);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Trigger drift (a tampered FOREIGN trigger body on a
    /// current-version DB) is detected at open, recreated verbatim
    /// and the FTS index rebuilt — the tampered body must not survive.
    #[test]
    fn trigger_drift_is_repaired_on_open() {
        let dir = std::env::temp_dir().join(format!("pc10-trigger-drift-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        let id = {
            let store = MemoryStore::open(&path).expect("open");
            let e = entry(MemoryKind::Fact, "alpha original wording", 0.9, NOW);
            store.upsert(&e).expect("upsert");
            e.id.to_string()
        };
        {
            let conn = rusqlite::Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "DROP TRIGGER memory_entries_au;
                 CREATE TRIGGER memory_entries_au AFTER UPDATE ON memory_entries BEGIN
                    INSERT INTO memory_fts(rowid, id, text) VALUES (new.rowid, new.id, 'tampereddrift');
                 END;",
            )
            .expect("tamper trigger");
        }
        let store = MemoryStore::open(&path).expect("reopen repairs drift");
        let mut e = store.get(&id).expect("get").expect("row");
        e.text = "beta replaced wording".to_owned();
        store.upsert(&e).expect("same-id replace after repair");
        assert_eq!(store.recall("beta", 5).expect("beta").len(), 1);
        assert!(store.recall("alpha", 5).expect("alpha gone").is_empty());
        assert!(
            store
                .recall("tampereddrift", 5)
                .expect("tampered")
                .is_empty(),
            "tampered trigger body must be gone"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A dedup-index creation failure surfaces from `open` as an
    /// error naming the index (no panic, no hang) and the migration
    /// transaction rolls back: `user_version` stays 0 and the legacy
    /// row is intact, so the DB is retryable instead of bricked
    /// half-migrated.
    #[test]
    fn dedup_index_failure_errors_with_reason_and_rolls_back() {
        let dir = std::env::temp_dir().join(format!("pc10-unique-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("memory.db");
        {
            let conn = rusqlite::Connection::open(&path).expect("raw open");
            conn.execute_batch(
                "CREATE TABLE memory_entries (
                    id TEXT PRIMARY KEY,
                    kind TEXT NOT NULL,
                    text TEXT NOT NULL,
                    tags_json TEXT NOT NULL DEFAULT '[]',
                    confidence REAL NOT NULL,
                    created_at INTEGER NOT NULL,
                    last_used_at INTEGER NOT NULL
                 );
                 CREATE TABLE idx_memory_dedup (x TEXT);
                 INSERT INTO memory_entries (id, kind, text, tags_json, confidence, created_at, last_used_at)
                 VALUES ('44444444-4444-4444-4444-444444444444', 'fact', 'legacy row', '[]', 0.7, 1000, 2000);",
            )
            .expect("legacy db with name-colliding table");
        }
        match MemoryStore::open(&path) {
            Ok(_) => panic!("index name collision must surface as Err, not silent success"),
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("dedup unique index"),
                    "error must name the reason: {msg}"
                );
            }
        }
        let conn = rusqlite::Connection::open(&path).expect("raw reopen");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, 0, "failed migration rolled back, not half-applied");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_entries", [], |r| r.get(0))
            .expect("legacy row intact");
        assert_eq!(count, 1);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
