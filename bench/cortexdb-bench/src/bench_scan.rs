//! Matrix row (d): 1k-row prefix scans (split from `bench_read`).

use std::time::Instant;

use primecortex_db::Durability;
use rusqlite::params;
use serde_json::json;

use crate::BenchResult;
use crate::ctx::{Ctx, REPEATS, swap_order};
use crate::metrics::Window;
use crate::prng::{SplitMix64, derive_seed};
use crate::sqlite_side::SqliteVariant;
use crate::workload::{
    BENCH_SEED, KV_TABLE, prefix_successor, scan_key, scan_prefix, scan_session,
};

/// Sessions in the scan dataset.
pub const SCAN_SESSIONS: u64 = 100;
/// Rows per session.
pub const SCAN_ROWS: u64 = 1_000;
/// Timed scans per repeat.
pub const SCAN_TIMED: u64 = 200;

pub fn run(ctx: &mut Ctx) -> BenchResult<()> {
    let size = 200usize;
    let cortex_dir = ctx.fresh_dir("scan-cortex");
    {
        let db = primecortex_db::Db::open(&cortex_dir, crate::cortex::opts(Durability::Normal))?;
        crate::cortex::seed_scans(&db, SCAN_SESSIONS, SCAN_ROWS, size)?;
        drop(db);
    }
    let sqlite_dir = ctx.fresh_dir("scan-sqlite");
    {
        let conn = crate::sqlite_side::open(&sqlite_dir, "NORMAL", SqliteVariant::Default)?;
        crate::sqlite_side::seed_scans(&conn, SCAN_SESSIONS, SCAN_ROWS, size)?;
        drop(conn);
    }
    let db = primecortex_db::Db::open(&cortex_dir, crate::cortex::opts(Durability::Normal))?;
    for s in 0..5u64 {
        let rows = db.scan_prefix(KV_TABLE, &scan_prefix(&scan_session(s)))?;
        if rows.len() as u64 != SCAN_ROWS {
            return Err(crate::err(std::io::Error::other("warmup scan row count")));
        }
    }
    for rep in 0..REPEATS {
        let mut rng = SplitMix64::new(derive_seed(BENCH_SEED, 0x5CA1 + rep as u64));
        let sessions: Vec<u64> = (0..SCAN_TIMED).map(|_| rng.below(SCAN_SESSIONS)).collect();
        let jobs = if swap_order(rep) {
            ["sqlite-tuned", "sqlite-default", "cortexdb"]
        } else {
            ["cortexdb", "sqlite-default", "sqlite-tuned"]
        };
        for job in jobs {
            let row = match job {
                "cortexdb" => cortex_scans(&db, &cortex_dir, rep, &sessions)?,
                "sqlite-default" => {
                    sqlite_scans(&sqlite_dir, rep, &sessions, SqliteVariant::Default)?
                }
                _ => sqlite_scans(&sqlite_dir, rep, &sessions, SqliteVariant::Tuned)?,
            };
            ctx.push(row);
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&cortex_dir);
    let _ = std::fs::remove_dir_all(&sqlite_dir);
    Ok(())
}

fn cortex_scans(
    db: &primecortex_db::Db,
    dir: &std::path::Path,
    rep: u32,
    sessions: &[u64],
) -> BenchResult<crate::metrics::Row> {
    let window = Window::open(dir, "");
    let mut latencies = Vec::with_capacity(sessions.len());
    let mut total_rows = 0usize;
    for &s in sessions {
        let start = Instant::now();
        let rows = db.scan_prefix(KV_TABLE, &scan_prefix(&scan_session(s)))?;
        latencies.push(start.elapsed());
        total_rows += rows.len();
        if rows.len() as u64 != SCAN_ROWS {
            return Err(crate::err(std::io::Error::other("scan row count")));
        }
    }
    Ok(window.finish(
        "prefix_scan_1k",
        "cortexdb",
        "normal",
        200,
        rep,
        sessions.len() as u64,
        Some(&latencies),
        json!({"rows_per_scan": SCAN_ROWS, "total_rows": total_rows}),
    ))
}

fn sqlite_scans(
    dir: &std::path::Path,
    rep: u32,
    sessions: &[u64],
    variant: SqliteVariant,
) -> BenchResult<crate::metrics::Row> {
    let conn = crate::sqlite_side::open(dir, "NORMAL", variant)?;
    let hi_template =
        format!("SELECT v FROM {KV_TABLE} WHERE k >= ?1 AND k < ?2 ORDER BY k LIMIT {SCAN_ROWS}");
    let mut stmt = conn.prepare(&hi_template)?;
    let window = Window::open(dir, "data.sqlite-wal");
    let mut latencies = Vec::with_capacity(sessions.len());
    let mut total_rows = 0usize;
    for &s in sessions {
        let session = scan_session(s);
        let lo = scan_prefix(&session);
        let hi = prefix_successor(&lo)
            .ok_or_else(|| crate::err(std::io::Error::other("prefix successor missing")))?;
        let start = Instant::now();
        let mut rows = stmt.query(params![lo, hi])?;
        let mut count = 0usize;
        while rows.next()?.is_some() {
            count += 1;
        }
        latencies.push(start.elapsed());
        total_rows += count;
        if count as u64 != SCAN_ROWS {
            return Err(crate::err(std::io::Error::other(format!(
                "sqlite scan row count {count}"
            ))));
        }
        let _ = scan_key(&session, 0);
    }
    let row = window.finish(
        "prefix_scan_1k",
        "sqlite",
        &variant.label("NORMAL"),
        200,
        rep,
        sessions.len() as u64,
        Some(&latencies),
        json!({"rows_per_scan": SCAN_ROWS, "total_rows": total_rows}),
    );
    drop(stmt);
    drop(conn);
    Ok(row)
}
