//! Contention row: 4 processes × 500 read-modify-write increments on
//! one counter key through this same binary re-exec'd as its own
//! child (`std::env::current_exe()` + env-var role, the pattern in
//! `primecortex-db/tests/multiprocess.rs`). No throughput target;
//! final counter must be exactly 2000 on both engines.

use std::process::Command;

use primecortex_db::Options;
use rusqlite::OptionalExtension;
use serde_json::json;

use crate::BenchResult;
use crate::ctx::{Ctx, REPEATS, swap_order};
use crate::metrics::Window;
use crate::sqlite_side::SqliteVariant;
use crate::workload::KV_TABLE;

/// Little-endian u64 from the first 8 bytes (0 when short).
fn le_u64(bytes: &[u8]) -> u64 {
    bytes
        .get(..8)
        .and_then(|b| b.try_into().ok())
        .map(u64::from_le_bytes)
        .unwrap_or(0)
}

/// Env var selecting the child role in `main` (before arg parsing).
pub const ROLE_ENV: &str = "CDB_BENCH_ROLE";
/// Counter table shared by contention children.
pub const COUNTER_TABLE: &str = "counters";
/// Increments per child process.
pub const ITERS: u64 = 500;
/// Child processes per repeat.
pub const PROCESSES: u64 = 4;

/// Run the contention row (3 interleaved repeats per engine).
pub fn run(ctx: &mut Ctx) -> BenchResult<()> {
    for rep in 0..REPEATS {
        let jobs = if swap_order(rep) {
            ["sqlite-tuned", "sqlite-default", "cortexdb"]
        } else {
            ["cortexdb", "sqlite-default", "sqlite-tuned"]
        };
        for job in jobs {
            let row = match job {
                "cortexdb" => timed(ctx, Engine::Cortex, SqliteVariant::Default, rep)?,
                "sqlite-default" => timed(ctx, Engine::Sqlite, SqliteVariant::Default, rep)?,
                _ => timed(ctx, Engine::Sqlite, SqliteVariant::Tuned, rep)?,
            };
            ctx.push(row);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Engine {
    Cortex,
    Sqlite,
}

fn timed(
    ctx: &Ctx,
    engine: Engine,
    variant: SqliteVariant,
    rep: u32,
) -> BenchResult<crate::metrics::Row> {
    let dir = ctx.fresh_dir(match engine {
        Engine::Cortex => "contention-cortex",
        Engine::Sqlite => "contention-sqlite",
    });
    seed_counter(engine, &dir, variant)?;
    let window = Window::open(&dir, "data.sqlite-wal");
    let exe = std::env::current_exe()?;
    let mut children = Vec::new();
    for _ in 0..PROCESSES {
        let mut cmd = Command::new(&exe);
        cmd.env(ROLE_ENV, "inc")
            .env("CDB_BENCH_ENGINE", engine.label())
            .env("CDB_BENCH_DIR", &dir)
            .env("CDB_BENCH_ITERS", ITERS.to_string())
            .env("CDB_BENCH_VARIANT", variant.label_str());
        children.push(cmd.spawn()?);
    }
    for child in children {
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(crate::err(std::io::Error::other(format!(
                "contention child failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ))));
        }
    }
    let final_value = read_counter(engine, &dir, variant)?;
    let expected = PROCESSES * ITERS;
    if final_value != expected {
        return Err(crate::err(std::io::Error::other(format!(
            "contention final counter {final_value}, expected {expected}"
        ))));
    }
    let (engine_label, variant_label) = match engine {
        Engine::Cortex => ("cortexdb", "normal".to_string()),
        Engine::Sqlite => ("sqlite", variant.label("NORMAL")),
    };
    let row = window.finish(
        "contention", engine_label, &variant_label, 8, rep, expected, None,
        json!({"processes": PROCESSES, "increments_per_process": ITERS, "final_counter": final_value}),
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(row)
}

impl Engine {
    fn label(self) -> &'static str {
        match self {
            Self::Cortex => "cortexdb",
            Self::Sqlite => "sqlite",
        }
    }
}

impl SqliteVariant {
    fn label_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Tuned => "tuned",
        }
    }

    fn from_str(s: &str) -> Self {
        if s == "tuned" {
            Self::Tuned
        } else {
            Self::Default
        }
    }
}

fn seed_counter(engine: Engine, dir: &std::path::Path, variant: SqliteVariant) -> BenchResult<()> {
    match engine {
        Engine::Cortex => {
            let db = primecortex_db::Db::open(dir, Options::default())?;
            db.put(COUNTER_TABLE, b"n", &0u64.to_le_bytes())?;
            Ok(())
        }
        Engine::Sqlite => {
            let conn = crate::sqlite_side::open(dir, "NORMAL", variant)?;
            conn.execute_batch(&format!(
                "CREATE TABLE IF NOT EXISTS {COUNTER_TABLE} (k BLOB PRIMARY KEY, v BLOB NOT NULL);"
            ))?;
            conn.execute("DELETE FROM counters", [])?;
            conn.execute(
                "INSERT INTO counters (k, v) VALUES (?1, ?2)",
                rusqlite::params![b"n".as_slice(), 0u64.to_le_bytes().as_slice()],
            )?;
            Ok(())
        }
    }
}

fn read_counter(engine: Engine, dir: &std::path::Path, variant: SqliteVariant) -> BenchResult<u64> {
    match engine {
        Engine::Cortex => {
            let db = primecortex_db::Db::open(dir, Options::default())?;
            let value = db
                .get(COUNTER_TABLE, b"n")?
                .ok_or_else(|| crate::err(std::io::Error::other("counter missing")))?;
            Ok(u64::from_le_bytes(
                value[..8].try_into().map_err(crate::err)?,
            ))
        }
        Engine::Sqlite => {
            let conn = crate::sqlite_side::open(dir, "NORMAL", variant)?;
            let value: Option<Vec<u8>> = conn
                .query_row(
                    "SELECT v FROM counters WHERE k = ?1",
                    rusqlite::params![b"n".as_slice()],
                    |r| r.get(0),
                )
                .optional()?;
            let value =
                value.ok_or_else(|| crate::err(std::io::Error::other("counter missing")))?;
            Ok(u64::from_le_bytes(
                value[..8].try_into().map_err(crate::err)?,
            ))
        }
    }
}

/// Child entry point: returns `Some` exit result when this process is
/// a contention child, `None` for the parent binary.
pub fn child_main() -> Option<BenchResult<()>> {
    match std::env::var(ROLE_ENV) {
        Ok(role) if role == "inc" => Some(child_inc()),
        _ => None,
    }
}

fn child_inc() -> BenchResult<()> {
    let dir = std::env::var("CDB_BENCH_DIR")?;
    let iters: u64 = std::env::var("CDB_BENCH_ITERS")
        .unwrap_or_else(|_| ITERS.to_string())
        .parse()
        .map_err(crate::err)?;
    match std::env::var("CDB_BENCH_ENGINE").as_deref() {
        Ok("cortexdb") => {
            let db = primecortex_db::Db::open(&dir, Options::default())?;
            for _ in 0..iters {
                db.write(|tx| {
                    let cur = tx
                        .get(COUNTER_TABLE, b"n")?
                        .map(|b| le_u64(&b))
                        .unwrap_or(0);
                    tx.put(COUNTER_TABLE, b"n", &(cur + 1).to_le_bytes())
                })?;
            }
            Ok(())
        }
        Ok("sqlite") => {
            let variant = SqliteVariant::from_str(
                std::env::var("CDB_BENCH_VARIANT")
                    .as_deref()
                    .unwrap_or("default"),
            );
            let conn = crate::sqlite_side::open(std::path::Path::new(&dir), "NORMAL", variant)?;
            conn.execute_batch("PRAGMA busy_timeout=30000;")?;
            for _ in 0..iters {
                conn.execute_batch("BEGIN IMMEDIATE;")?;
                let cur: Vec<u8> = conn.query_row(
                    "SELECT v FROM counters WHERE k = ?1",
                    rusqlite::params![b"n".as_slice()],
                    |r| r.get(0),
                )?;
                let next = u64::from_le_bytes(cur[..8].try_into().map_err(crate::err)?) + 1;
                conn.execute(
                    "UPDATE counters SET v = ?1 WHERE k = ?2",
                    rusqlite::params![next.to_le_bytes().as_slice(), b"n".as_slice()],
                )?;
                conn.execute_batch("COMMIT;")?;
            }
            Ok(())
        }
        other => Err(crate::err(std::io::Error::other(format!(
            "unknown CDB_BENCH_ENGINE {other:?}"
        )))),
    }
}

/// Suppress unused warning for the shared KV table constant re-export.
#[must_use]
pub fn counter_table() -> &'static str {
    let _ = KV_TABLE;
    COUNTER_TABLE
}
