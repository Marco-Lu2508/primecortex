//! SQLite-backed memory store with FTS5 recall.

use primecortex_types::{MemoryEntry, MemoryKind, PrimeCortexError, Result};
use rusqlite::{Connection, params};
use std::path::Path;

/// Local-first memory store.
pub struct MemoryStore {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS memory_entries (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    text TEXT NOT NULL,
    tags_json TEXT NOT NULL DEFAULT '[]',
    confidence REAL NOT NULL,
    created_at INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts
    USING fts5(id UNINDEXED, text, content='memory_entries', content_rowid='rowid');
";

impl MemoryStore {
    /// Open (creating if needed) the store at `path`, or in-memory for `:memory:`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn =
            Connection::open(path).map_err(|e| PrimeCortexError::Storage(format!("open: {e}")))?;
        conn.execute_batch(SCHEMA)
            .map_err(|e| PrimeCortexError::Storage(format!("schema: {e}")))?;
        Ok(Self { conn })
    }

    /// An ephemeral in-memory store (tests, evals).
    pub fn in_memory() -> Result<Self> {
        Self::open(":memory:")
    }

    /// Insert or replace one entry and index it for FTS recall.
    pub fn upsert(&self, entry: &MemoryEntry) -> Result<()> {
        let tags = serde_json::to_string(&entry.tags)?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO memory_entries (id, kind, text, tags_json, confidence, created_at, last_used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    entry.id.to_string(),
                    kind_str(entry.kind),
                    entry.text,
                    tags,
                    f64::from(entry.confidence),
                    entry.created_at,
                    entry.last_used_at
                ],
            )
            .map_err(storage)?;
        self.conn
            .execute(
                "INSERT OR REPLACE INTO memory_fts (rowid, id, text) VALUES ((SELECT rowid FROM memory_entries WHERE id = ?1), ?1, ?2)",
                params![entry.id.to_string(), entry.text],
            )
            .map_err(storage)?;
        Ok(())
    }

    /// Hybrid recall, phase 1: FTS5 full-text match ordered by confidence.
    /// Empty query returns the most recently used entries.
    pub fn recall(&self, query: &str, limit: usize) -> Result<Vec<MemoryEntry>> {
        let limit = i64::try_from(limit.min(100)).unwrap_or(100);
        let mut stmt = if query.trim().is_empty() {
            self.conn
                .prepare(
                    "SELECT id, kind, text, tags_json, confidence, created_at, last_used_at
                     FROM memory_entries ORDER BY last_used_at DESC, confidence DESC LIMIT ?1",
                )
                .map_err(storage)?
        } else {
            self.conn
                .prepare(
                    "SELECT e.id, e.kind, e.text, e.tags_json, e.confidence, e.created_at, e.last_used_at
                     FROM memory_fts f JOIN memory_entries e ON e.id = f.id
                     WHERE memory_fts MATCH ?1
                     ORDER BY e.confidence DESC, e.last_used_at DESC LIMIT ?2",
                )
                .map_err(storage)?
        };
        let rows = if query.trim().is_empty() {
            stmt.query_map(params![limit], map_row).map_err(storage)?
        } else {
            stmt.query_map(params![query.to_owned(), limit], map_row)
                .map_err(storage)?
        };
        let mut out = Vec::new();
        for r in rows {
            let (id, kind, text, tags_json, conf, created, used) = r.map_err(storage)?;
            out.push(MemoryEntry {
                id: id
                    .parse()
                    .map_err(|_| PrimeCortexError::Storage("corrupt memory id".into()))?,
                kind: kind_from_str(&kind),
                text,
                tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                confidence: conf as f32,
                created_at: created,
                last_used_at: used,
            });
        }
        Ok(out)
    }

    /// Reinforce an entry after successful reuse (raises confidence, bumps time).
    pub fn reinforce(&self, id: &str) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn
            .execute(
                "UPDATE memory_entries SET confidence = MIN(1.0, confidence + 0.05), last_used_at = ?1 WHERE id = ?2",
                params![now, id],
            )
            .map_err(storage)?;
        Ok(())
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

type MemoryRow = (String, String, String, String, f64, i64, i64);

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn kind_str(k: MemoryKind) -> &'static str {
    match k {
        MemoryKind::Fact => "fact",
        MemoryKind::Preference => "preference",
        MemoryKind::Lesson => "lesson",
        MemoryKind::Procedure => "procedure",
    }
}

fn kind_from_str(s: &str) -> MemoryKind {
    match s {
        "preference" => MemoryKind::Preference,
        "lesson" => MemoryKind::Lesson,
        "procedure" => MemoryKind::Procedure,
        _ => MemoryKind::Fact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_then_fts_recall() {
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
}
