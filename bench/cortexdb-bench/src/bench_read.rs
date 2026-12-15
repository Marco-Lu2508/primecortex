//! Matrix rows (c) and (d): random point gets (seeded SplitMix64
//! query stream, shared across engines per repeat; p50/p99) and
//! 1k-row prefix scans. Datasets are seeded once per engine
//! (untimed); the timed repeats only read.

use std::time::Instant;

use primecortex_db::Durability;
use serde_json::json;

use crate::BenchResult;
use crate::bench_single::VALUE_SIZES;
use crate::ctx::{Ctx, REPEATS, swap_order};
use crate::metrics::Window;
use crate::prng::{SplitMix64, derive_seed};
use crate::sqlite_side::SqliteVariant;
use crate::workload::{BENCH_SEED, KV_TABLE, point_key, value_bytes};

#[must_use]
pub fn seed_count(size: usize) -> u64 {
    match size {
        20 | 200 => 200_000,
        2048 => 100_000,
        _ => 20_000,
    }
}

#[must_use]
pub fn get_queries(size: usize) -> u64 {
    match size {
        20 | 200 => 50_000,
        2048 => 20_000,
        _ => 5_000,
    }
}

pub const SCAN_SESSIONS: u64 = 100;
pub const SCAN_ROWS: u64 = 1_000;
pub const SCAN_TIMED: u64 = 200;

/// Run rows (c) for all sizes and (d) once at 200 B.
pub fn run(ctx: &mut Ctx) -> BenchResult<()> {
    run_gets(ctx)?;
    crate::bench_scan::run(ctx)
}

/// Row (c) only (profiling subsets via `--only gets`).
pub fn run_gets(ctx: &mut Ctx) -> BenchResult<()> {
    for &size in &VALUE_SIZES {
        run_gets_size(ctx, size)?;
    }
    Ok(())
}

fn query_stream(seed_case: u64, count: u64, n: u64) -> Vec<u64> {
    let mut rng = SplitMix64::new(derive_seed(BENCH_SEED, seed_case));
    (0..count).map(|_| rng.below(n)).collect()
}

fn run_gets_size(ctx: &mut Ctx, size: usize) -> BenchResult<()> {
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
