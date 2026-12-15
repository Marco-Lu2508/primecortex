//! Torture (c): multi-process contention. 4 writer children × 2000
//! distinct puts + 2 reader children scanning prefixes while the
//! parent forces `db.compact()` mid-run. Zero lost keys; readers
//! must never see corruption or torn values (enforced in the child).

use std::time::Duration;

use primecortex_db::{Db, Options};
use serde_json::json;

use crate::BenchResult;
use crate::prng::{SplitMix64, derive_seed};
use crate::torture::{
    TORTURE_PUTS, TORTURE_READERS, TORTURE_WRITERS, fresh, spawn_child, wait_child,
};
use crate::workload::{TORTURE_SEED, torture_value, torture_value_seq};

/// Run the contention torture; returns a JSON summary.
pub fn run(base: &std::path::Path) -> BenchResult<serde_json::Value> {
    let dir = fresh(base, "contention");
    let dir_str = dir.to_string_lossy().into_owned();
    // Parent handle: creates the db and later forces compaction.
    let parent_db = Db::open(&dir, Options::default())?;
    let mut writers = Vec::new();
    for child_id in 0..TORTURE_WRITERS {
        writers.push(spawn_child(
            "put_writer",
            &[
                ("TORTURE_DIR", &dir_str),
                ("TORTURE_CHILD_ID", &child_id.to_string()),
                ("TORTURE_ITERS", &TORTURE_PUTS.to_string()),
            ],
        )?);
    }
    let target = TORTURE_WRITERS * TORTURE_PUTS;
    let mut readers = Vec::new();
    for _ in 0..TORTURE_READERS {
        readers.push(spawn_child(
            "put_reader",
            &[
                ("TORTURE_DIR", &dir_str),
                ("TORTURE_TARGET", &target.to_string()),
            ],
        )?);
    }
    // Force compaction mid-run at a seeded delay.
    let mut rng = SplitMix64::new(derive_seed(TORTURE_SEED, 0xC0));
    let delay_ms = rng.range_u64(150..700);
    std::thread::sleep(Duration::from_millis(delay_ms));
    let compact_result = parent_db.compact().map_err(|e| e.to_string());
    drop(parent_db);
    let mut failures: Vec<String> = Vec::new();
    if let Err(msg) = compact_result {
        failures.push(format!("parent compact failed: {msg}"));
    }
    for child in writers {
        if let Err(e) = wait_child(child, "writer") {
            failures.push(e.to_string());
        }
    }
    for child in readers {
        if let Err(e) = wait_child(child, "reader") {
            failures.push(e.to_string());
        }
    }
    // Final authority: reopen and count every key.
    let problems = verify_final(&dir, target);
    failures.extend(problems);
    let _ = std::fs::remove_dir_all(&dir);
    let passed = failures.is_empty();
    Ok(json!({
        "suite": "contention",
        "writers": TORTURE_WRITERS,
        "puts_per_writer": TORTURE_PUTS,
        "readers": TORTURE_READERS,
        "expected_keys": target,
        "compact_delay_ms_seeded": delay_ms,
        "passed": if passed { 1 } else { 0 },
        "trials": 1,
        "failures": failures,
        "seed_base": format!("{TORTURE_SEED:#x}"),
    }))
}

fn verify_final(dir: &std::path::Path, target: u64) -> Vec<String> {
    let mut problems = Vec::new();
    let db = match Db::open(dir, Options::default()) {
        Ok(db) => db,
        Err(e) => return vec![format!("final reopen failed: {e}")],
    };
    let rows = match db.scan_prefix("rows", b"w") {
        Ok(rows) => rows,
        Err(e) => return vec![format!("final scan failed: {e}")],
    };
    if rows.len() as u64 != target {
        problems.push(format!("final key count {} != {target}", rows.len()));
    }
    for (key, value) in &rows {
        let text = String::from_utf8_lossy(key).into_owned();
        let Some(seq) = torture_value_seq(value) else {
            problems.push(format!("torn value at {text}"));
            continue;
        };
        if *value != torture_value(seq) {
            problems.push(format!("value mismatch at {text}"));
        }
        // Key shape w<child>-<seq:05>: the embedded seq must match.
        if let Some((_, tail)) = text.split_once('-')
            && tail.parse::<u64>().ok() != Some(seq)
        {
            problems.push(format!("key/value seq mismatch at {text}"));
        }
    }
    for child_id in 0..TORTURE_WRITERS {
        for probe in [0u64, TORTURE_PUTS - 1] {
            let key = format!("w{child_id}-{probe:05}");
            match db.get("rows", key.as_bytes()) {
                Ok(Some(v)) if v == torture_value(probe) => {}
                Ok(other) => problems.push(format!("probe {key}: {other:?}")),
                Err(e) => problems.push(format!("probe {key}: {e}")),
            }
        }
    }
    problems
}
