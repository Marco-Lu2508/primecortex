//! SQLite side of the matrix: WAL mode, `BEGIN IMMEDIATE`, reused
//! prepared statements, FTS5 with `detail=full`. Defaults and tuned
//! (`cache_size=-64000`) variants, per DB-SPEC benchmark rules.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::BenchResult;
use crate::workload::{FTS_TABLE, KV_TABLE};

/// SQLite tuning variant for one timed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteVariant {
    /// `PRAGMA cache_size` left at the build default.
    Default,
    /// `PRAGMA cache_size=-64000` (≈64 MiB page cache).
    Tuned,
}

impl SqliteVariant {
    /// Label used in result rows and the report.
    #[must_use]
    pub fn label(self, sync: &str) -> String {
        match self {
            Self::Default => format!("{sync}-default"),
            Self::Tuned => format!("{sync}-tuned"),
        }
    }

    /// Apply this variant's pragmas to an open connection.
    fn apply(self, conn: &Connection) -> BenchResult<()> {
        if self == Self::Tuned {
            conn.execute_batch("PRAGMA cache_size=-64000;")?;
        }
        Ok(())
    }
}

/// Open (creating if needed) the SQLite db file `dir/data.sqlite` in
/// WAL mode with the given `synchronous` level and tuning variant.
pub fn open(dir: &Path, synchronous: &str, variant: SqliteVariant) -> BenchResult<Connection> {
    std::fs::create_dir_all(dir)?;
    let conn = Connection::open(dir.join("data.sqlite"))?;
    conn.execute_batch(&format!(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous={synchronous};"
    ))?;
    variant.apply(&conn)?;
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {KV_TABLE} (k BLOB PRIMARY KEY, v BLOB NOT NULL);"
    ))?;
    Ok(conn)
}

/// Create the FTS5 virtual table (detail=full) if absent.
pub fn create_fts(conn: &Connection) -> BenchResult<()> {
    conn.execute_batch(&format!(
        "CREATE VIRTUAL TABLE IF NOT EXISTS {FTS_TABLE} USING fts5(k, body, detail=full);"
    ))?;
    Ok(())
}

/// Seed `count` point rows in one transaction (untimed setup).
pub fn seed_points(conn: &Connection, count: u64, size: usize, batch: u64) -> BenchResult<()> {
    let mut done = 0u64;
    while done < count {
        let end = (done + batch).min(count);
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        {
            let mut stmt = conn.prepare(&format!(
                "INSERT OR REPLACE INTO {KV_TABLE} (k, v) VALUES (?1, ?2)"
            ))?;
            for i in done..end {
                stmt.execute(params![
                    crate::workload::point_key(i),
                    crate::workload::value_bytes(i, size)
                ])?;
            }
        }
        conn.execute_batch("COMMIT;")?;
        done = end;
    }
    Ok(())
}

/// Seed prefix-scan rows in one transaction (untimed setup).
pub fn seed_scans(conn: &Connection, sessions: u64, rows_per: u64, size: usize) -> BenchResult<()> {
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    {
        let mut stmt = conn.prepare(&format!(
            "INSERT OR REPLACE INTO {KV_TABLE} (k, v) VALUES (?1, ?2)"
        ))?;
        for s in 0..sessions {
            let session = crate::workload::scan_session(s);
            for seq in 0..rows_per {
                stmt.execute(params![
                    crate::workload::scan_key(&session, seq),
                    crate::workload::value_bytes(s * rows_per + seq, size)
                ])?;
            }
        }
    }
    conn.execute_batch("COMMIT;")?;
    Ok(())
}

/// Seed `docs` FTS documents in one transaction (untimed setup).
pub fn seed_fts(conn: &Connection, docs: u64) -> BenchResult<()> {
    create_fts(conn)?;
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    {
        let mut stmt = conn.prepare(&format!(
            "INSERT INTO {FTS_TABLE} (k, body) VALUES (?1, ?2)"
        ))?;
        for i in 0..docs {
            stmt.execute(params![
                String::from_utf8_lossy(&crate::workload::fts_key(i)).into_owned(),
                crate::workload::fts_doc(i)
            ])?;
        }
    }
    conn.execute_batch("COMMIT;")?;
    Ok(())
}

/// SQLite side of the FTS assertion row: top-10 keys by FTS5 rank.
pub fn fts_top10(conn: &Connection, query: &str) -> BenchResult<Vec<Vec<u8>>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT k FROM {FTS_TABLE} WHERE {FTS_TABLE} MATCH ?1 ORDER BY rank LIMIT 10"
    ))?;
    let rows = stmt.query_map(params![query], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?.into_bytes());
    }
    Ok(out)
}

/// Point lookup via an already-prepared statement (`SELECT v ...`).
pub fn point_get(stmt: &mut rusqlite::Statement<'_>, key: &[u8]) -> BenchResult<Option<Vec<u8>>> {
    let found = stmt
        .query_row(params![key], |row| row.get::<_, Vec<u8>>(0))
        .optional()?;
    Ok(found)
}

/// Persist the WAL into the main db file (checkpoint counted inside
/// the timed window, mirroring CortexDB `flush()`).
pub fn checkpoint(conn: &Connection) -> BenchResult<()> {
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
}
