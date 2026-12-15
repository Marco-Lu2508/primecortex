//! Matrix row (e): FTS top-10 over 100k docs. Before timing, both
//! engines must return 10 docs all containing the probe term; the
//! top-10 overlap is reported (BM25 scores differ legitimately).

use std::collections::HashSet;
use std::time::Instant;

use primecortex_db::Durability;
use serde_json::json;

use crate::BenchResult;
use crate::ctx::{Ctx, REPEATS, swap_order};
use crate::metrics::Window;
use crate::sqlite_side::SqliteVariant;
use crate::workload::{FTS_TABLE, FTS_TERM, fts_doc, fts_key, fts_key_index, fts_query};

/// Documents in the FTS corpus.
pub const FTS_DOCS: u64 = 100_000;
/// Timed queries per repeat.
pub const FTS_QUERIES: u64 = 300;

fn assert_top10_contain_term(keys: &[Vec<u8>], engine: &str) -> BenchResult<()> {
    if keys.len() != 10 {
        return Err(crate::err(std::io::Error::other(format!(
            "{engine} FTS returned {} hits, expected 10",
            keys.len()
        ))));
    }
    for key in keys {
        let idx = fts_key_index(key)
            .ok_or_else(|| crate::err(std::io::Error::other("unparsable FTS key")))?;
        let _ = idx;
        if !fts_doc(idx).contains(FTS_TERM) {
            return Err(crate::err(std::io::Error::other(format!(
                "{engine} FTS hit doc{idx} lacks term {FTS_TERM}"
            ))));
        }
    }
    Ok(())
}

/// Run the FTS row.
pub fn run(ctx: &mut Ctx) -> BenchResult<()> {
    let cortex_dir = ctx.fresh_dir("fts-cortex");
    let db = crate::cortex::open_with_fts(&cortex_dir, Durability::Normal)?;
    crate::cortex::seed_fts(&db, FTS_DOCS)?;
    let sqlite_dir = ctx.fresh_dir("fts-sqlite");
    let conn = crate::sqlite_side::open(&sqlite_dir, "NORMAL", SqliteVariant::Default)?;
    crate::sqlite_side::seed_fts(&conn, FTS_DOCS)?;

    // Pre-timing assertion + overlap on the headline query.
    let probe = fts_query(0);
    let cortex_hits = crate::cortex::fts_top10(&db, &probe)?;
    let sqlite_hits = crate::sqlite_side::fts_top10(&conn, &probe)?;
    assert_top10_contain_term(&cortex_hits, "cortexdb")?;
    assert_top10_contain_term(&sqlite_hits, "sqlite")?;
    let overlap = cortex_hits
        .iter()
        .filter(|k| sqlite_hits.contains(k))
        .count();
    println!(
        "fts assertion: both engines returned 10 hits containing '{FTS_TERM}'; top-10 overlap = {overlap}/10"
    );
    let _ = fts_key(0);
    let _ = FTS_TABLE;

    // Untimed warmup queries.
    for q in 0..10u64 {
        let _ = crate::cortex::fts_top10(&db, &fts_query(q))?;
        let _ = crate::sqlite_side::fts_top10(&conn, &fts_query(q))?;
    }

    for rep in 0..REPEATS {
        let jobs = if swap_order(rep) {
            ["sqlite-tuned", "sqlite-default", "cortexdb"]
        } else {
            ["cortexdb", "sqlite-default", "sqlite-tuned"]
        };
        for job in jobs {
            let row = match job {
                "cortexdb" => cortex_timed(&db, &cortex_dir, rep, overlap)?,
                "sqlite-default" => {
                    sqlite_timed(&sqlite_dir, rep, overlap, SqliteVariant::Default)?
                }
                _ => sqlite_timed(&sqlite_dir, rep, overlap, SqliteVariant::Tuned)?,
            };
            ctx.push(row);
        }
    }
    drop(db);
    drop(conn);
    let _ = std::fs::remove_dir_all(&cortex_dir);
    let _ = std::fs::remove_dir_all(&sqlite_dir);
    Ok(())
}

fn cortex_timed(
    db: &primecortex_db::Db,
    dir: &std::path::Path,
    rep: u32,
    overlap: usize,
) -> BenchResult<crate::metrics::Row> {
    let window = Window::open(dir, "");
    let mut latencies = Vec::with_capacity(FTS_QUERIES as usize);
    let mut hits = 0usize;
    for q in 0..FTS_QUERIES {
        let start = Instant::now();
        let top = crate::cortex::fts_top10(db, &fts_query(q))?;
        latencies.push(start.elapsed());
        hits += top.len();
    }
    Ok(window.finish(
        "fts_top10", "cortexdb", "normal", 0, rep, FTS_QUERIES,
        Some(&latencies),
        json!({"docs": FTS_DOCS, "hits": hits, "top10_overlap_vs_sqlite": overlap, "probe_term": FTS_TERM}),
    ))
}

fn sqlite_timed(
    dir: &std::path::Path,
    rep: u32,
    overlap: usize,
    variant: SqliteVariant,
) -> BenchResult<crate::metrics::Row> {
    let conn = crate::sqlite_side::open(dir, "NORMAL", variant)?;
    let mut stmt = conn.prepare(&format!(
        "SELECT k FROM {} WHERE {} MATCH ?1 ORDER BY rank LIMIT 10",
        FTS_TABLE, FTS_TABLE
    ))?;
    let window = Window::open(dir, "data.sqlite-wal");
    let mut latencies = Vec::with_capacity(FTS_QUERIES as usize);
    let mut hits = 0usize;
    for q in 0..FTS_QUERIES {
        let start = Instant::now();
        let mut rows = stmt.query(rusqlite::params![fts_query(q)])?;
        let mut count = 0usize;
        while rows.next()?.is_some() {
            count += 1;
        }
        latencies.push(start.elapsed());
        hits += count;
    }
    let row = window.finish(
        "fts_top10", "sqlite", &variant.label("NORMAL"), 0, rep, FTS_QUERIES,
        Some(&latencies),
        json!({"docs": FTS_DOCS, "hits": hits, "top10_overlap_vs_cortexdb": overlap, "probe_term": FTS_TERM}),
    );
    drop(stmt);
    drop(conn);
    Ok(row)
}

/// Overlap helper kept for self-check reuse.
#[must_use]
pub fn overlap_of(a: &[Vec<u8>], b: &[Vec<u8>]) -> usize {
    let set: HashSet<&Vec<u8>> = b.iter().collect();
    a.iter().filter(|k| set.contains(k)).count()
}
