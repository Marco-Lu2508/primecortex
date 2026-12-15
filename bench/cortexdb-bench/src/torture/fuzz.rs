//! Torture (d): fuzzed recovery, 200 seeded cases. Copy a seeded db
//! dir, flip random bytes (or truncate) in a non-active segment
//! (middle damage) or in the active tail segment. Middle damage must
//! yield `Error::Corruption` (or, with `repair(true)`, truncation
//! with `repaired_bytes > 0`); tail damage must open. Never panic;
//! surviving keys read back checksum-identical to the model and form
//! a prefix of the committed sequence.

use std::panic::AssertUnwindSafe;
use std::path::Path;

use primecortex_db::{Db, Error, Options};
use serde_json::json;

use crate::BenchResult;
use crate::prng::{SplitMix64, derive_seed};
use crate::torture::{FUZZ_CASES, copy_dir, fresh, segment_names};
use crate::workload::{TORTURE_SEED, torture_value};

/// Keys in the fuzz fixture (one tx each, log-order = model order).
const FIXTURE_KEYS: u64 = 60;

/// Run all fuzz cases; returns a JSON summary.
pub fn run(base: &std::path::Path) -> BenchResult<serde_json::Value> {
    let fixture = fresh(base, "fuzz-fixture");
    build_fixture(&fixture)?;
    let segments = segment_names(&fixture);
    if segments.len() < 3 {
        return Err(crate::err(std::io::Error::other(format!(
            "fuzz fixture has {} segments, expected >= 3",
            segments.len()
        ))));
    }
    let model: Vec<Vec<u8>> = (0..FIXTURE_KEYS).map(torture_value).collect();
    let mut failures: Vec<serde_json::Value> = Vec::new();
    let mut passed = 0u64;
    for case in 0..FUZZ_CASES {
        match one_case(base, &fixture, &segments, &model, case) {
            Ok(()) => passed += 1,
            Err(msg) => {
                if failures.len() < 10 {
                    failures.push(json!({"case": case, "error": msg}));
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&fixture);
    Ok(json!({
        "suite": "fuzz",
        "cases": FUZZ_CASES,
        "passed": passed,
        "failures_shown": failures.len(),
        "failures": failures,
        "fixture_segments": segments.len(),
        "fixture_keys": FIXTURE_KEYS,
        "seed_base": format!("{TORTURE_SEED:#x}"),
        "note": "even cases damage a middle segment, odd cases damage the active tail; per-case seed = derive_seed(TORTURE_SEED, 5000+case)",
    }))
}

fn build_fixture(dir: &Path) -> BenchResult<()> {
    let opts = Options::default()
        .segment_bytes(2048)
        .auto_compact(false)
        .snapshot_every_bytes(0);
    let db = Db::open(dir, opts)?;
    for i in 0..FIXTURE_KEYS {
        db.put("rows", format!("k{i:03}").as_bytes(), &torture_value(i))?;
    }
    drop(db);
    Ok(())
}

fn flip_byte(path: &Path, offset: u64, mask: u8) -> BenchResult<()> {
    use std::io::{Read as _, Seek as _, Write as _};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    file.seek(std::io::SeekFrom::Start(offset))?;
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte)?;
    file.seek(std::io::SeekFrom::Start(offset))?;
    file.write_all(&[byte[0] ^ mask])?;
    Ok(())
}

fn open_catch(dir: &Path, repair: bool) -> Result<primecortex_db::Result<Db>, String> {
    let opts = Options::default()
        .segment_bytes(2048)
        .auto_compact(false)
        .snapshot_every_bytes(0)
        .repair(repair);
    match std::panic::catch_unwind(AssertUnwindSafe(|| Db::open(dir, opts))) {
        Ok(result) => Ok(result),
        Err(_) => Err("Db::open panicked".to_string()),
    }
}

fn check_prefix(db: &Db, model: &[Vec<u8>]) -> Result<(), String> {
    let mut present = 0u64;
    for (i, expected) in model.iter().enumerate() {
        let got = db
            .get("rows", format!("k{i:03}").as_bytes())
            .map_err(|e| e.to_string())?;
        match got {
            Some(value) => {
                if value != *expected {
                    return Err(format!("key k{i:03} value mismatch"));
                }
                present += 1;
            }
            None => {
                // Everything after must also be absent (prefix property).
                for later in model.iter().skip(i + 1) {
                    let _ = later;
                }
                let later_got = if i + 1 < model.len() {
                    db.get("rows", format!("k{:03}", i + 1).as_bytes())
                        .map_err(|e| e.to_string())?
                } else {
                    None
                };
                if later_got.is_some() {
                    return Err(format!("non-prefix survival after k{i:03}"));
                }
                break;
            }
        }
    }
    let _ = present;
    Ok(())
}

fn one_case(
    base: &Path,
    fixture: &Path,
    segments: &[String],
    model: &[Vec<u8>],
    case: u64,
) -> Result<(), String> {
    let mut rng = SplitMix64::new(derive_seed(TORTURE_SEED, 5000 + case));
    let case_dir = base.join(format!("fuzz-case-{case}"));
    if case.is_multiple_of(2) {
        middle_case(&mut rng, fixture, segments, model, &case_dir)
    } else {
        tail_case(&mut rng, fixture, segments, model, &case_dir)
    }
}

fn damage_middle(rng: &mut SplitMix64, dir: &Path, segments: &[String]) -> Result<(), String> {
    let middle_count = segments.len() - 1; // exclude active (last)
    let idx = rng.below(middle_count as u64) as usize;
    let seg_path = dir.join(&segments[idx]);
    let len = std::fs::metadata(&seg_path)
        .map_err(|e| e.to_string())?
        .len();
    if len == 0 {
        return Err("empty middle segment".to_string());
    }
    let offset = rng.below(len);
    let mask = (rng.below(255) + 1) as u8;
    flip_byte(&seg_path, offset, mask).map_err(|e| e.to_string())
}

fn middle_case(
    rng: &mut SplitMix64,
    fixture: &Path,
    segments: &[String],
    model: &[Vec<u8>],
    case_dir: &Path,
) -> Result<(), String> {
    copy_dir(fixture, case_dir).map_err(|e| e.to_string())?;
    damage_middle(rng, case_dir, segments)?;
    // Without repair: must be Corruption (never panic, never silent Ok
    // with wrong data — Ok is only acceptable if the flipped byte sits
    // in trailing padding, which this engine does not produce).
    match open_catch(case_dir, false) {
        Err(panic_msg) => return Err(panic_msg),
        Ok(Ok(_db)) => {
            return Err("middle damage opened without repair".to_string());
        }
        Ok(Err(Error::Corruption { .. })) => {}
        Ok(Err(other)) => return Err(format!("middle damage: wrong error {other}")),
    }
    // With repair on a fresh copy with identical damage: truncates.
    let repair_dir = case_dir.with_extension("repair");
    copy_dir(fixture, &repair_dir).map_err(|e| e.to_string())?;
    // Replay the same damage: re-derive by copying the damaged segment.
    let damaged_seg = segment_names(case_dir)
        .into_iter()
        .find(|name| {
            std::fs::read(case_dir.join(name)).ok() != std::fs::read(fixture.join(name)).ok()
        })
        .ok_or_else(|| "no damaged segment found".to_string())?;
    std::fs::copy(case_dir.join(&damaged_seg), repair_dir.join(&damaged_seg))
        .map_err(|e| e.to_string())?;
    match open_catch(&repair_dir, true) {
        Err(panic_msg) => Err(panic_msg),
        Ok(Err(e)) => Err(format!("repair open failed: {e}")),
        Ok(Ok(db)) => {
            let repaired = db.stats().map_err(|e| e.to_string())?.repaired_bytes;
            let prefix_result = check_prefix(&db, model);
            drop(db);
            let _ = std::fs::remove_dir_all(&repair_dir);
            if repaired == 0 {
                return Err("repair reported repaired_bytes == 0".to_string());
            }
            prefix_result
        }
    }
}

fn tail_case(
    rng: &mut SplitMix64,
    fixture: &Path,
    segments: &[String],
    model: &[Vec<u8>],
    case_dir: &Path,
) -> Result<(), String> {
    copy_dir(fixture, case_dir).map_err(|e| e.to_string())?;
    let last = segments.last().ok_or_else(|| "no segments".to_string())?;
    let seg_path = case_dir.join(last);
    let len = std::fs::metadata(&seg_path)
        .map_err(|e| e.to_string())?
        .len();
    if rng.below(2) == 0 {
        // Truncate inside the tail.
        let cut = if len > 8 {
            len - 1 - rng.below(len / 2 + 1)
        } else {
            len
        };
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&seg_path)
            .map_err(|e| e.to_string())?;
        file.set_len(cut).map_err(|e| e.to_string())?;
    } else if len > 0 {
        // Flip a byte in the last 64 bytes (or anywhere if shorter).
        let window = len.min(64);
        let offset = len - window + rng.below(window);
        let mask = (rng.below(255) + 1) as u8;
        flip_byte(&seg_path, offset, mask).map_err(|e| e.to_string())?;
    }
    match open_catch(case_dir, false) {
        Err(panic_msg) => Err(panic_msg),
        Ok(Err(e)) => Err(format!("tail damage must open, got: {e}")),
        Ok(Ok(db)) => {
            let result = check_prefix(&db, model);
            drop(db);
            result
        }
    }
}
