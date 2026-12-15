//! Matrix rows (a) and (b): single-put commits in matched durability
//! pairs and 1M puts in one transaction. `flush()`/WAL checkpoint is
//! counted inside the timed window; one untimed warmup round per
//! engine/durability runs first (OS page cache warm thereafter).

use primecortex_db::{Db, Durability};
use rusqlite::params;
use serde_json::json;

use crate::BenchResult;
use crate::ctx::{Ctx, REPEATS, swap_order};
use crate::metrics::Window;
use crate::sqlite_side::SqliteVariant;
use crate::workload::{KV_TABLE, point_key, value_bytes};

/// Value sizes for rows (a) and (c); 200 B is the headline size.
pub const VALUE_SIZES: [usize; 4] = [20, 200, 2048, 20_480];
/// Puts per timed single-put repeat at `Durability::Full`.
#[must_use]
pub fn full_puts(size: usize) -> u64 {
    match size {
        20_480 => 500,
        _ => 2_000,
    }
}
/// Puts per timed single-put repeat at `Durability::Normal`.
#[must_use]
pub fn normal_puts(size: usize) -> u64 {
    match size {
        20 => 20_000,
        200 => 20_000,
        2048 => 10_000,
        _ => 3_000,
    }
}
/// Puts in the one-transaction bulk row.
pub const BULK_PUTS: u64 = 1_000_000;
/// Value size of the bulk row (headline size).
pub const BULK_SIZE: usize = 200;

enum Pair {
    Cortex,
    SqlDefault,
    SqlTuned,
}

fn order(rep: u32) -> [Pair; 3] {
    if swap_order(rep) {
        [Pair::SqlTuned, Pair::SqlDefault, Pair::Cortex]
    } else {
        [Pair::Cortex, Pair::SqlDefault, Pair::SqlTuned]
    }
}

/// Run rows (a) and (b) for every value size, then the bulk row.
pub fn run(ctx: &mut Ctx) -> BenchResult<()> {
    run_single(ctx)?;
    run_bulk(ctx)
}

/// Rows (a)/(b) only (profiling subsets via `--only single`).
pub fn run_single(ctx: &mut Ctx) -> BenchResult<()> {
    warmup(ctx)?;
    for &size in &VALUE_SIZES {
        run_pair(ctx, size, Durability::Full, "FULL", full_puts(size))?;
        run_pair(ctx, size, Durability::Normal, "NORMAL", normal_puts(size))?;
    }
    Ok(())
}

fn run_pair(
    ctx: &mut Ctx,
    size: usize,
    durability: Durability,
    sync: &str,
    n: u64,
) -> BenchResult<()> {
    for rep in 0..REPEATS {
        for job in order(rep) {
            match job {
                Pair::Cortex => {
                    let row = cortex_single_timed(ctx, size, durability, n, rep)?;
                    ctx.push(row);
                }
                Pair::SqlDefault => {
                    let row = sqlite_single_timed(ctx, size, sync, SqliteVariant::Default, n, rep)?;
                    ctx.push(row);
                }
                Pair::SqlTuned => {
                    let row = sqlite_single_timed(ctx, size, sync, SqliteVariant::Tuned, n, rep)?;
                    ctx.push(row);
                }
            }
        }
    }
    Ok(())
}

fn cortex_single_timed(
    ctx: &Ctx,
    size: usize,
    durability: Durability,
    n: u64,
    rep: u32,
) -> BenchResult<crate::metrics::Row> {
    let dir = ctx.fresh_dir("single-cortex");
    let db = Db::open(&dir, crate::cortex::opts(durability))?;
    let window = Window::open(&dir, "");
    for i in 0..n {
        db.put(KV_TABLE, &point_key(i), &value_bytes(i, size))?;
    }
    if durability == Durability::Normal {
        db.flush()?;
    }
    let row = window.finish(
        "single_put",
        "cortexdb",
        match durability {
            Durability::Full => "full",
            Durability::Normal => "normal",
        },
        size,
        rep,
        n,
        None,
        json!({"flush_in_window": durability == Durability::Normal}),
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(row)
}

fn sqlite_single_timed(
    ctx: &Ctx,
    size: usize,
    sync: &str,
    variant: SqliteVariant,
    n: u64,
    rep: u32,
) -> BenchResult<crate::metrics::Row> {
    let dir = ctx.fresh_dir("single-sqlite");
    let conn = crate::sqlite_side::open(&dir, sync, variant)?;
    let mut stmt = conn.prepare(&format!(
        "INSERT OR REPLACE INTO {KV_TABLE} (k, v) VALUES (?1, ?2)"
    ))?;
    let window = Window::open(&dir, "data.sqlite-wal");
    for i in 0..n {
        conn.execute_batch("BEGIN IMMEDIATE;")?;
        stmt.execute(params![point_key(i), value_bytes(i, size)])?;
        conn.execute_batch("COMMIT;")?;
    }
    if sync == "NORMAL" {
        crate::sqlite_side::checkpoint(&conn)?;
    }
    let row = window.finish(
        "single_put",
        "sqlite",
        &variant.label(sync),
        size,
        rep,
        n,
        None,
        json!({"checkpoint_in_window": sync == "NORMAL"}),
    );
    drop(stmt);
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(row)
}

fn warmup(ctx: &Ctx) -> BenchResult<()> {
    for durability in [Durability::Full, Durability::Normal] {
        let dir = ctx.fresh_dir("warmup-cortex");
        let db = Db::open(&dir, crate::cortex::opts(durability))?;
        for i in 0..200u64 {
            db.put(KV_TABLE, &point_key(i), &value_bytes(i, 200))?;
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
    for sync in ["FULL", "NORMAL"] {
        let dir = ctx.fresh_dir("warmup-sqlite");
        let conn = crate::sqlite_side::open(&dir, sync, SqliteVariant::Default)?;
        let mut stmt = conn.prepare(&format!(
            "INSERT OR REPLACE INTO {KV_TABLE} (k, v) VALUES (?1, ?2)"
        ))?;
        for i in 0..200u64 {
            conn.execute_batch("BEGIN IMMEDIATE;")?;
            stmt.execute(params![point_key(i), value_bytes(i, 200)])?;
            conn.execute_batch("COMMIT;")?;
        }
        drop(stmt);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(())
}

/// Run the one-transaction bulk row only (`--only bulk`).
pub fn run_bulk_only(ctx: &mut Ctx) -> BenchResult<()> {
    warmup(ctx)?;
    run_bulk(ctx)
}

fn run_bulk(ctx: &mut Ctx) -> BenchResult<()> {
    for rep in 0..REPEATS {
        for job in order(rep) {
            let row = match job {
                Pair::Cortex => cortex_bulk(ctx, rep)?,
                Pair::SqlDefault => sqlite_bulk(ctx, SqliteVariant::Default, rep)?,
                Pair::SqlTuned => sqlite_bulk(ctx, SqliteVariant::Tuned, rep)?,
            };
            ctx.push(row);
        }
    }
    Ok(())
}

fn cortex_bulk(ctx: &Ctx, rep: u32) -> BenchResult<crate::metrics::Row> {
    let dir = ctx.fresh_dir("bulk-cortex");
    let db = Db::open(&dir, crate::cortex::opts(Durability::Normal))?;
    let window = Window::open(&dir, "");
    db.write(|tx| {
        for i in 0..BULK_PUTS {
            tx.put(KV_TABLE, &point_key(i), &value_bytes(i, BULK_SIZE))?;
        }
        Ok(())
    })?;
    let row = window.finish(
        "bulk_tx",
        "cortexdb",
        "normal",
        BULK_SIZE,
        rep,
        BULK_PUTS,
        None,
        json!({"puts_per_tx": BULK_PUTS}),
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(row)
}

fn sqlite_bulk(ctx: &Ctx, variant: SqliteVariant, rep: u32) -> BenchResult<crate::metrics::Row> {
    let dir = ctx.fresh_dir("bulk-sqlite");
    let conn = crate::sqlite_side::open(&dir, "NORMAL", variant)?;
    let window = Window::open(&dir, "data.sqlite-wal");
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    {
        let mut stmt = conn.prepare(&format!(
            "INSERT OR REPLACE INTO {KV_TABLE} (k, v) VALUES (?1, ?2)"
        ))?;
        for i in 0..BULK_PUTS {
            stmt.execute(params![point_key(i), value_bytes(i, BULK_SIZE)])?;
        }
    }
    conn.execute_batch("COMMIT;")?;
    crate::sqlite_side::checkpoint(&conn)?;
    let row = window.finish(
        "bulk_tx",
        "sqlite",
        &variant.label("NORMAL"),
        BULK_SIZE,
        rep,
        BULK_PUTS,
        None,
        json!({"puts_per_tx": BULK_PUTS, "checkpoint_in_window": true}),
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(row)
}
