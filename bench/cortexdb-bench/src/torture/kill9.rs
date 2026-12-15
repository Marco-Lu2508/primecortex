//! Torture (a): kill -9 loop. A writer child appends sequenced
//! transactions (counter + checksummed value); the parent kills it
//! with SIGKILL at seeded pseudo-random times, 50 rounds. Reopen must
//! show no corruption, checksum-valid values, monotonic counters and
//! no partial transaction.

use std::time::Duration;

use primecortex_db::{Db, Error, Options};
use serde_json::json;

use crate::BenchResult;
use crate::prng::{SplitMix64, derive_seed};
use crate::torture::{KILL9_ROUNDS, ROLE_ENV, fresh};
use crate::workload::{TORTURE_SEED, torture_value, torture_value_seq};

/// Run all kill rounds; returns a JSON summary (never bails early).
pub fn run(base: &std::path::Path) -> BenchResult<serde_json::Value> {
    let mut failures: Vec<serde_json::Value> = Vec::new();
    let mut passed = 0u64;
    for round in 0..KILL9_ROUNDS {
        match one_round(base, round) {
            Ok(()) => passed += 1,
            Err(msg) => failures.push(json!({"round": round, "error": msg})),
        }
    }
    Ok(json!({
        "suite": "kill9",
        "rounds": KILL9_ROUNDS,
        "passed": passed,
        "failures": failures,
        "seed_base": format!("{TORTURE_SEED:#x}"),
        "note": "per-round kill delay = SplitMix64(derive_seed(TORTURE_SEED, 1000+round)) in 15..250 ms",
    }))
}

fn one_round(base: &std::path::Path, round: u64) -> Result<(), String> {
    let check = |cond: bool, msg: &str| -> Result<(), String> {
        if cond { Ok(()) } else { Err(msg.to_string()) }
    };
    let dir = fresh(base, &format!("kill9-{round}"));
    let progress = dir.join("progress.txt");
    let mut rng = SplitMix64::new(derive_seed(TORTURE_SEED, 1000 + round));
    let delay_ms = rng.range_u64(15..250);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(exe)
        .env(ROLE_ENV, "kill_writer")
        .env("TORTURE_DIR", &dir)
        .env("TORTURE_PROGRESS", &progress)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    // Ensure the writer got going before the seeded kill time.
    let start = std::time::Instant::now();
    let mut reported = 0u64;
    while start.elapsed() < Duration::from_secs(10) {
        if let Ok(text) = std::fs::read_to_string(&progress) {
            reported = text.trim().parse().unwrap_or(0);
            if reported >= 3 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    check(reported >= 3, "writer never got going")?;
    std::thread::sleep(Duration::from_millis(delay_ms));
    child.kill().map_err(|e| format!("kill: {e}"))?;
    let _ = child.wait();
    for _ in 0..50 {
        if let Ok(text) = std::fs::read_to_string(&progress)
            && let Ok(parsed) = text.trim().parse::<u64>()
        {
            reported = parsed;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let db = Db::open(&dir, Options::default()).map_err(|e| {
        if matches!(e, Error::Corruption { .. }) {
            format!("reopen after kill returned Corruption: {e}")
        } else {
            format!("reopen failed: {e}")
        }
    })?;
    let counter = read_counter(&db, &dir)?;
    check(
        counter == reported || counter == reported + 1,
        &format!(
            "counter {counter} vs reported {reported} (kill may land after commit, before progress write)"
        ),
    )?;
    for i in 1..=counter {
        let value = db
            .get("rows", format!("k{i}").as_bytes())
            .map_err(|e| e.to_string())?;
        check(value.is_some(), &format!("missing row k{i}"))?;
        let value = value.expect("checked present");
        check(
            torture_value_seq(&value) == Some(i) && value == torture_value(i),
            &format!("row k{i} checksum invalid"),
        )?;
    }
    let beyond = db
        .get("rows", format!("k{}", counter + 1).as_bytes())
        .map_err(|e| e.to_string())?;
    check(beyond.is_none(), "partial transaction past the counter")?;
    Ok(())
}

fn read_counter(db: &Db, _dir: &std::path::Path) -> Result<u64, String> {
    let value = db.get("counters", b"n").map_err(|e| e.to_string())?;
    Ok(value
        .and_then(|b| {
            b.get(..8)
                .and_then(|x| x.try_into().ok())
                .map(u64::from_le_bytes)
        })
        .unwrap_or(0))
}
