//! Torture (d): fuzzed recovery, 200 seeded cases. Copy a seeded db
//! dir, flip random bytes (or truncate) in a non-active segment
//! (middle damage) or in the active tail segment. Middle damage must
//! never silently yield wrong data: `Error::Corruption` at open
//! (scan path; `repair(true)` truncates, `repaired_bytes > 0`), or on
//! the hint fast-path lazy-CRC `Corruption` at read time with all
//! other keys checksum-identical (tallied in summary categories; see
//! the follow-up bug in `docs/BENCHMARKS.md`). Tail damage must open
//! with a surviving prefix. Never panic.

use std::panic::AssertUnwindSafe;
use std::path::Path;

use primecortex_db::{Db, Error, Options};
use serde_json::json;

use crate::BenchResult;
use crate::prng::{SplitMix64, derive_seed};
use crate::torture::{FUZZ_CASES, copy_dir, fresh, segment_names};
use crate::workload::{TORTURE_SEED, torture_value};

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
    let mut categories: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for case in 0..FUZZ_CASES {
        match one_case(base, &fixture, &segments, &model, case) {
            Ok(category) => {
                passed += 1;
                *categories.entry(category.to_string()).or_insert(0) += 1;
            }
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
        "categories": categories,
        "seed_base": format!("{TORTURE_SEED:#x}"),
        "note": "even cases damage a middle segment, odd cases damage the active tail; per-case seed = derive_seed(TORTURE_SEED, 5000+case). Middle-case oracle: Corruption at open, or lazy-CRC Corruption on reading the damaged frame's keys with no wrong/missing values (categories record which path fired; see follow-up bug in docs/BENCHMARKS.md)",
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
    for (i, expected) in model.iter().enumerate() {
        let got = db
            .get("rows", format!("k{i:03}").as_bytes())
            .map_err(|e| e.to_string())?;
        match got {
            Some(value) if value == *expected => {}
            Some(_) => return Err(format!("key k{i:03} value mismatch")),
            None => {
                let later_got = if i + 1 < model.len() {
                    db.get("rows", format!("k{:03}", i + 1).as_bytes())
                        .map_err(|e| e.to_string())?
                } else {
                    None
                };
                if later_got.is_some() {
                    return Err(format!("non-prefix survival after k{i:03}"));
                }
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Full key sweep outcome: correct count, CRC errors, wrong/missing.
struct Sweep {
    correct: usize,
    crc_errors: usize,
    wrong: Vec<u64>,
}

fn sweep(db: &Db, model: &[Vec<u8>]) -> Result<Sweep, String> {
    let mut out = Sweep {
        correct: 0,
        crc_errors: 0,
        wrong: Vec::new(),
    };
    for (i, expected) in model.iter().enumerate() {
        match db.get("rows", format!("k{i:03}").as_bytes()) {
            Ok(Some(value)) if value == *expected => out.correct += 1,
            Ok(_) => out.wrong.push(i as u64),
            Err(Error::Corruption { .. }) => out.crc_errors += 1,
            Err(e) => return Err(format!("sweep key k{i:03}: unexpected error {e}")),
        }
    }
    Ok(out)
}

fn one_case(
    base: &Path,
    fixture: &Path,
    segments: &[String],
    model: &[Vec<u8>],
    case: u64,
) -> Result<&'static str, String> {
    let mut rng = SplitMix64::new(derive_seed(TORTURE_SEED, 5000 + case));
    let case_dir = base.join(format!("fuzz-case-{case}"));
    if case.is_multiple_of(2) {
        middle_case(&mut rng, fixture, segments, model, &case_dir)
    } else {
        tail_case(&mut rng, fixture, segments, model, &case_dir).map(|()| "tail_open_prefix_ok")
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
) -> Result<&'static str, String> {
    copy_dir(fixture, case_dir).map_err(|e| e.to_string())?;
    damage_middle(rng, case_dir, segments)?;
    // Phase 1 (no repair): Corruption at open (scan path), or open via
    // hint with the damage detected lazily at read time. Silent wrong
    // or missing values are always a failure.
    let category = match open_catch(case_dir, false) {
        Err(panic_msg) => return Err(panic_msg),
        Ok(Err(Error::Corruption { .. })) => "middle_open_corruption",
        Ok(Err(other)) => return Err(format!("middle damage: wrong error {other}")),
        Ok(Ok(db)) => {
            let s = sweep(&db, model)?;
            drop(db);
            if !s.wrong.is_empty() {
                return Err(format!(
                    "middle damage silently wrong/missing keys {:?}",
                    s.wrong
                ));
            }
            if s.crc_errors == 0 {
                return Err("middle damage undetected (open + sweep clean)".to_string());
            }
            "middle_lazy_read_detected"
        }
    };
    // Phase 2 (repair, fresh copy with byte-identical damage): scan
    // path truncates (repaired_bytes > 0, prefix survives); hint path
    // opens lazily (see follow-up bug). Both must never yield wrong data.
    let repair_dir = case_dir.with_extension("repair");
    copy_dir(fixture, &repair_dir).map_err(|e| e.to_string())?;
    let damaged_seg = segment_names(case_dir)
        .into_iter()
        .find(|name| {
            std::fs::read(case_dir.join(name)).ok() != std::fs::read(fixture.join(name)).ok()
        })
        .ok_or_else(|| "no damaged segment found".to_string())?;
    std::fs::copy(case_dir.join(&damaged_seg), repair_dir.join(&damaged_seg))
        .map_err(|e| e.to_string())?;
    let repair_category = match open_catch(&repair_dir, true) {
        Err(panic_msg) => return Err(panic_msg),
        Ok(Err(e)) => return Err(format!("repair open failed: {e}")),
        Ok(Ok(db)) => {
            let repaired = db.stats().map_err(|e| e.to_string())?.repaired_bytes;
            if repaired > 0 {
                let result = check_prefix(&db, model);
                drop(db);
                result.map(|()| "middle_repair_truncated")?
            } else {
                let s = sweep(&db, model)?;
                drop(db);
                if !s.wrong.is_empty() {
                    return Err(format!("repair path wrong/missing keys {:?}", s.wrong));
                }
                if s.crc_errors == 0 {
                    return Err("repair path: damage undetected".to_string());
                }
                "middle_repair_lazy_no_truncate"
            }
        }
    };
    let _ = std::fs::remove_dir_all(&repair_dir);
    let _ = std::fs::remove_dir_all(case_dir);
    Ok(
        if category == "middle_lazy_read_detected"
            || repair_category == "middle_repair_lazy_no_truncate"
        {
            "middle_lazy"
        } else {
            "middle_corruption_open"
        },
    )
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
