//! Matrix rows (c) and (d): random point gets (seeded SplitMix64
//! query stream, shared across engines per repeat; p50/p99) and
//! 1k-row prefix scans. Datasets are seeded once per engine
//! (untimed); the timed repeats only read.

use std::time::Instant;

use primecortex_db::Durability;
use rusqlite::params;
use serde_json::json;

use crate::BenchResult;
use crate::bench_single::VALUE_SIZES;
use crate::ctx::{Ctx, REPEATS, swap_order};
use crate::metrics::Window;
use crate::prng::{SplitMix64, derive_seed};
use crate::sqlite_side::SqliteVariant;
use crate::workload::{
    BENCH_SEED, KV_TABLE, point_key, prefix_successor, scan_key, scan_prefix, scan_session,
    value_bytes,
};

/// Seeded point rows per value size.
#[must_use]
pub fn seed_count(size: usize) -> u64 {
    match size {
        20 | 200 => 200_000,
        2048 => 100_000,
        _ => 20_000,
    }
}

/// Timed point gets per repeat.
#[must_use]
pub fn get_queries(size: usize) -> u64 {
    match size {
        20 | 200 => 50_000,
        2048 => 20_000,
        _ => 5_000,
    }
}

/// Prefix-scan dataset shape.
pub const SCAN_SESSIONS: u64 = 100;
/// Rows per session in the scan dataset.
pub const SCAN_ROWS: u64 = 1_000;
/// Timed prefix scans per repeat.
pub const SCAN_TIMED: u64 = 200;

/// Run rows (c) for all sizes and (d) once at 200 B.
pub fn run(ctx: &mut Ctx) -> BenchResult<()> {
    for &size in &VALUE_SIZES {
        run_gets(ctx, size)?;
    }
    run_scans(ctx)
}

fn query_stream(seed_case: u64, count: u64, n: u64) -> Vec<u64> {
    let mut rng = SplitMix64::new(derive_seed(BENCH_SEED, seed_case));
    (0..count).map(|_| rng.below(n)).collect()
}

fn run_gets(ctx: &mut Ctx, size: usize) -> BenchResult<()> {
    let n = seed_count(size);
    let queries = get_queries(size);
    let cortex_dir = ctx.fresh_dir("gets-cortex");
    {
        let db = primecortex_db::Db::open(&cortex_dir, crate::cortex::opts(Durability::Normal))?;
        crate::cortex::seed_points(&db, n, size, 5_000)?;
        drop(db);
    }
    let sqlite_dir = ctx.fresh_dir("gets-sqlite");
    {
        let conn = crate::sqlite_side::open(&sqlite_dir, "NORMAL", SqliteVariant::Default)?;
        crate::sqlite_side::seed_points(&conn, n, size, 5_000)?;
        drop(conn);
    }
    let db = primecortex_db::Db::open(&cortex_dir, crate::cortex::opts(Durability::Normal))?;
    // Untimed warmup round (page cache + in-memory caches as opened).
    for i in 0..500u64 {
        let _ = db.get(KV_TABLE, &point_key(i % n))?;
    }
    for rep in 0..REPEATS {
        let stream = query_stream(size as u64 * 1_000 + rep as u64, queries, n);
        let jobs = if swap_order(rep) {
            ["sqlite-tuned", "sqlite-default", "cortexdb"]
        } else {
            ["cortexdb", "sqlite-default", "sqlite-tuned"]
        };
        for job in jobs {
            let row = match job {
                "cortexdb" => cortex_gets(ctx, &db, &cortex_dir, size, rep, &stream)?,
                "sqlite-default" => {
                    sqlite_gets(ctx, &sqlite_dir, size, rep, &stream, SqliteVariant::Default)?
                }
                _ => sqlite_gets(ctx, &sqlite_dir, size, rep, &stream, SqliteVariant::Tuned)?,
            };
            ctx.push(row);
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&cortex_dir);
    let _ = std::fs::remove_dir_all(&sqlite_dir);
    Ok(())
}

fn cortex_gets(
    _ctx: &Ctx,
    db: &primecortex_db::Db,
    dir: &std::path::Path,
    size: usize,
    rep: u32,
    stream: &[u64],
) -> BenchResult<crate::metrics::Row> {
    let window = Window::open(dir, "");
    let mut latencies = Vec::with_capacity(stream.len());
    let mut bytes = 0usize;
    for &idx in stream {
        let start = Instant::now();
        let value = db.get(KV_TABLE, &point_key(idx))?;
        latencies.push(start.elapsed());
        bytes += value.map(|v| v.len()).unwrap_or(0);
    }
    // Spot-check correctness outside the timed window.
    for &idx in stream.iter().take(64) {
        let got = db.get(KV_TABLE, &point_key(idx))?;
        if got.as_deref() != Some(value_bytes(idx, size).as_slice()) {
            return Err(crate::err(std::io::Error::other(format!(
                "cortex get mismatch at {idx}"
            ))));
        }
    }
    Ok(window.finish(
        "point_get",
        "cortexdb",
        "normal",
        size,
        rep,
        stream.len() as u64,
        Some(&latencies),
        json!({"bytes_read": bytes, "seeded_keys": seed_count(size)}),
    ))
}

fn sqlite_gets(
    _ctx: &Ctx,
    dir: &std::path::Path,
    size: usize,
    rep: u32,
    stream: &[u64],
    variant: SqliteVariant,
) -> BenchResult<crate::metrics::Row> {
    let conn = crate::sqlite_side::open(dir, "NORMAL", variant)?;
    let mut stmt = conn.prepare(&format!("SELECT v FROM {KV_TABLE} WHERE k = ?1"))?;
    // Untimed warmup on this handle too.
    for i in 0..500u64 {
        let _ = crate::sqlite_side::point_get(&mut stmt, &point_key(i))?;
    }
    let window = Window::open(dir, "data.sqlite-wal");
    let mut latencies = Vec::with_capacity(stream.len());
    let mut bytes = 0usize;
    for &idx in stream {
        let start = Instant::now();
        let value = crate::sqlite_side::point_get(&mut stmt, &point_key(idx))?;
        latencies.push(start.elapsed());
        bytes += value.map(|v| v.len()).unwrap_or(0);
    }
    for &idx in stream.iter().take(64) {
        let got = crate::sqlite_side::point_get(&mut stmt, &point_key(idx))?;
        if got.as_deref() != Some(value_bytes(idx, size).as_slice()) {
            return Err(crate::err(std::io::Error::other(format!(
                "sqlite get mismatch at {idx}"
            ))));
        }
    }
    let row = window.finish(
        "point_get",
        "sqlite",
        &variant.label("NORMAL"),
        size,
        rep,
        stream.len() as u64,
        Some(&latencies),
        json!({"bytes_read": bytes, "seeded_keys": seed_count(size)}),
    );
    drop(stmt);
    drop(conn);
    Ok(row)
}

fn run_scans(ctx: &mut Ctx) -> BenchResult<()> {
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
