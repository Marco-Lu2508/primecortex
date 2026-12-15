//! Torture (c2, T1H): 8-process read-modify-write contention with
//! a kill -9 mid-run. Each child increments the shared counter and
//! writes its own sequenced row in the SAME transaction, then
//! records progress to a file after the commit acks. The parent
//! kills one child mid-run, lets the rest finish, reopens, and
//! verifies whole-transaction atomicity under the kill: per-child
//! rows form a prefix, every value checksum-valid, and the final
//! counter equals the total committed rows exactly (the killed
//! child's committed count is its row count, within one of its
//! last progress report).

use std::time::Duration;

use primecortex_db::{Db, Options};
use serde_json::json;

use crate::BenchResult;
use crate::prng::{SplitMix64, derive_seed};
use crate::torture::{fresh, spawn_child, wait_child};
use crate::workload::{TORTURE_SEED, torture_value, torture_value_seq};

/// Writer children in the 8-process kill suite.
pub const INC8_WRITERS: u64 = 8;
/// Increments per child in the 8-process kill suite.
pub const INC8_ITERS: u64 = 600;
/// Index of the child killed mid-run.
pub const INC8_KILLED: u64 = 3;

/// Run the 8-process kill suite; returns a JSON summary.
pub fn run(base: &std::path::Path) -> BenchResult<serde_json::Value> {
    let dir = fresh(base, "contention8");
    let dir_str = dir.to_string_lossy().into_owned();
    // Seed the shared counter; children open their own handles.
    {
        let db = Db::open(&dir, Options::default())?;
        db.put("counters", b"n", &0u64.to_le_bytes())?;
    }
    let mut children = Vec::new();
    for child_id in 0..INC8_WRITERS {
        let progress = dir.join(format!("progress-{child_id}"));
        children.push(spawn_child(
            "inc_writer",
            &[
                ("TORTURE_DIR", &dir_str),
                ("TORTURE_CHILD_ID", &child_id.to_string()),
                ("TORTURE_ITERS", &INC8_ITERS.to_string()),
                ("TORTURE_PROGRESS", &progress.to_string_lossy().into_owned()),
            ],
        )?);
    }
    // Kill one child mid-run at a seeded delay (children sleep 1ms
    // per increment, so 600 increments span well past the window).
    let mut rng = SplitMix64::new(derive_seed(TORTURE_SEED, 0xC1));
    let delay_ms = rng.range_u64(150..700);
    std::thread::sleep(Duration::from_millis(delay_ms));
    let killed_id = INC8_KILLED as usize;
    let kill_result = children[killed_id].kill();
    let mut failures: Vec<String> = Vec::new();
    if let Err(e) = &kill_result {
        failures.push(format!("kill of child {killed_id} failed: {e}"));
    }
    let mut killed_cleanly = false;
    for (idx, child) in children.into_iter().enumerate() {
        if idx == killed_id {
            match child.wait_with_output() {
                Ok(output) => {
                    killed_cleanly = was_killed(&output.status)
                        || (output.status.success() && progress_of(&dir, idx) >= INC8_ITERS);
                    if !killed_cleanly {
                        failures.push(format!(
                            "killed child exit not signalled-9 or clean finish: {}",
                            output.status
                        ));
                    }
                }
                Err(e) => failures.push(format!("waiting killed child failed: {e}")),
            }
        } else if let Err(e) = wait_child(child, "inc writer") {
            failures.push(e.to_string());
        }
    }
    let _ = killed_cleanly;
    failures.extend(verify_final(&dir));
    let _ = std::fs::remove_dir_all(&dir);
    let passed = failures.is_empty();
    Ok(json!({
        "suite": "contention8_kill9",
        "writers": INC8_WRITERS,
        "increments_per_writer": INC8_ITERS,
        "killed_child": INC8_KILLED,
        "kill_delay_ms_seeded": delay_ms,
        "seed_base": format!("{TORTURE_SEED:#x}"),
        "passed": if passed { 1 } else { 0 },
        "trials": 1,
        "failures": failures,
    }))
}

fn was_killed(status: &std::process::ExitStatus) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal() == Some(9)
    }
    #[cfg(not(unix))]
    {
        !status.success()
    }
}

fn progress_of(dir: &std::path::Path, child_id: usize) -> u64 {
    std::fs::read_to_string(dir.join(format!("progress-{child_id}")))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

fn verify_final(dir: &std::path::Path) -> Vec<String> {
    let mut problems = Vec::new();
    let db = match Db::open(dir, Options::default()) {
        Ok(db) => db,
        Err(e) => return vec![format!("final reopen failed: {e}")],
    };
    let rows = match db.scan_prefix("rows", b"w") {
        Ok(rows) => rows,
        Err(e) => return vec![format!("final scan failed: {e}")],
    };
    // Per-child committed row counts, in key order.
    let mut per_child: Vec<Vec<u64>> = vec![Vec::new(); INC8_WRITERS as usize];
    for (key, value) in &rows {
        let text = String::from_utf8_lossy(key).into_owned();
        let Some(rest) = text.strip_prefix('w') else {
            problems.push(format!("foreign key {text}"));
            continue;
        };
        let Some((id_text, seq_text)) = rest.split_once('-') else {
            problems.push(format!("malformed key {text}"));
            continue;
        };
        let (Ok(id), Ok(seq)) = (id_text.parse::<usize>(), seq_text.parse::<u64>()) else {
            problems.push(format!("unparsable key {text}"));
            continue;
        };
        if id >= INC8_WRITERS as usize {
            problems.push(format!("child id out of range in {text}"));
            continue;
        }
        match torture_value_seq(value) {
            Some(found) if found == seq && *value == torture_value(seq) => {
                per_child[id].push(seq);
            }
            _ => problems.push(format!("torn/wrong value at {text}")),
        }
    }
    let mut committed_total: u64 = 0;
    for (id, seqs) in per_child.iter().enumerate() {
        committed_total += seqs.len() as u64;
        // Prefix property: seqs are exactly 0..len in ascending order.
        if seqs.iter().enumerate().any(|(pos, seq)| *seq != pos as u64) {
            problems.push(format!(
                "child {id} rows not a 0..n prefix ({} rows)",
                seqs.len()
            ));
        }
        if id as u64 == INC8_KILLED {
            // Killed child: rows committed within one of its last
            // progress report (kill can land between commit ack and
            // the progress write); a clean finish has all rows.
            let progress = progress_of(dir, id);
            let m = seqs.len() as u64;
            if !(m == progress || m == progress + 1 || (m == INC8_ITERS && progress >= INC8_ITERS))
            {
                problems.push(format!(
                    "killed child rows {m} vs progress {progress} (gap > 1)"
                ));
            }
        } else if seqs.len() as u64 != INC8_ITERS {
            problems.push(format!(
                "surviving child {id} has {} rows, expected {INC8_ITERS}",
                seqs.len()
            ));
        }
    }
    // Whole-transaction oracle: the shared counter counts exactly
    // the committed increment transactions (one row each).
    match db.get("counters", b"n") {
        Ok(Some(bytes)) if bytes.len() >= 8 => {
            let counter = u64::from_le_bytes(bytes[..8].try_into().unwrap_or([0; 8]));
            if counter != committed_total {
                problems.push(format!(
                    "final counter {counter} != committed rows {committed_total}"
                ));
            }
        }
        Ok(other) => problems.push(format!("counter read: {other:?}")),
        Err(e) => problems.push(format!("counter read failed: {e}")),
    }
    problems
}
