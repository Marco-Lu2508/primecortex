//! Matrix row (f): open with 1M keys — snapshot open vs replay open
//! (same shape as `primecortex-db/examples/quickbench.rs`).
//! Absolute target: snapshot open < 300 ms. SQLite has no snapshot
//! analogue and is not timed on this row.

use primecortex_db::{Db, Options};
use serde_json::json;

use crate::BenchResult;
use crate::ctx::{Ctx, REPEATS};
use crate::metrics::Window;
use crate::workload::{KV_TABLE, point_key, value_bytes};

/// Keys in the open-time corpus.
pub const OPEN_KEYS: u64 = 1_000_000;
/// Value size in the open-time corpus (headline size).
pub const OPEN_SIZE: usize = 200;

/// Run the open row.
pub fn run(ctx: &mut Ctx) -> BenchResult<()> {
    let dir = ctx.fresh_dir("open-1m");
    {
        let db = Db::open(&dir, Options::default().auto_compact(false))?;
        crate::cortex::seed_points(&db, OPEN_KEYS, OPEN_SIZE, 5_000)?;
        db.snapshot()?;
    }
    for rep in 0..REPEATS {
        timed_open(ctx, &dir, rep, "snapshot")?;
    }
    // Remove the snapshot file; the next opens replay the whole log.
    remove_snapshots(&dir)?;
    for rep in 0..REPEATS {
        timed_open(ctx, &dir, rep, "replay")?;
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn timed_open(ctx: &mut Ctx, dir: &std::path::Path, rep: u32, variant: &str) -> BenchResult<()> {
    let window = Window::open(dir, "");
    let db = Db::open(dir, Options::default().auto_compact(false))?;
    let row = window.finish(
        "open_1m",
        "cortexdb",
        variant,
        OPEN_SIZE,
        rep,
        1,
        None,
        json!({"keys": OPEN_KEYS}),
    );
    let keys = db.stats()?.keys;
    // +1 is the __tables system row, as in quickbench.
    if keys as u64 != OPEN_KEYS + 1 {
        return Err(crate::err(std::io::Error::other(format!(
            "open_1m key count {keys}, expected {}",
            OPEN_KEYS + 1
        ))));
    }
    // Sanity: a seeded value survives both open paths byte-identical.
    let probe = OPEN_KEYS - 1;
    let got = db.get(KV_TABLE, &point_key(probe))?;
    if got.as_deref() != Some(value_bytes(probe, OPEN_SIZE).as_slice()) {
        return Err(crate::err(std::io::Error::other("open_1m probe mismatch")));
    }
    drop(db);
    ctx.push(row);
    Ok(())
}

fn remove_snapshots(dir: &std::path::Path) -> BenchResult<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.to_string_lossy().ends_with(".idx") {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}
