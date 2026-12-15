//! Torture suites (WAVE3 T1D item 5): kill -9 loop, `IoHook`
//! power-cut injection, multi-process contention under forced
//! compaction, and fuzzed recovery. Fixed seeds derive from
//! [`crate::workload::TORTURE_SEED`] and are recorded in the report.
//!
//! Children are this binary re-exec'd with `TORTURE_ROLE` set (the
//! pattern in `primecortex-db/tests/multiprocess.rs`).

pub mod contention;
pub mod contention8;
pub mod fuzz;
pub mod kill9;
pub mod powercut;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use primecortex_db::Options;

use crate::BenchResult;
use crate::workload::torture_value;

/// Env var selecting a torture child role.
pub const ROLE_ENV: &str = "TORTURE_ROLE";
/// Rounds in the kill -9 suite.
pub const KILL9_ROUNDS: u64 = 50;
/// Systematic fault positions per kind in the power-cut suite (N = 1..=K).
pub const POWER_K: u64 = 12;
/// Writer children in the torture contention suite.
pub const TORTURE_WRITERS: u64 = 4;
/// Distinct puts per torture writer.
pub const TORTURE_PUTS: u64 = 2_000;
/// Reader children in the torture contention suite.
pub const TORTURE_READERS: u64 = 2;
/// Fuzzed recovery cases.
pub const FUZZ_CASES: u64 = 200;

/// Fresh empty dir `base/<tag>`.
pub fn fresh(base: &Path, tag: &str) -> PathBuf {
    let dir = base.join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Copy every regular file of `src` into `dst` (fresh).
pub fn copy_dir(src: &Path, dst: &Path) -> BenchResult<()> {
    let _ = std::fs::remove_dir_all(dst);
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        if entry.path().is_file() {
            std::fs::copy(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Sorted `seg-*.log` file names in `dir`.
#[must_use]
pub fn segment_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    (name.starts_with("seg-") && name.ends_with(".log")).then_some(name)
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Spawn this binary as a torture child with role env vars set.
pub fn spawn_child(role: &str, envs: &[(&str, &str)]) -> BenchResult<std::process::Child> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.env(ROLE_ENV, role);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .map_err(crate::err)
}

/// Wait for a child, mapping non-success exits to an error with stderr.
pub fn wait_child(child: std::process::Child, what: &str) -> BenchResult<()> {
    let output = child.wait_with_output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(crate::err(std::io::Error::other(format!(
            "{what} child failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ))))
    }
}

/// Child entry point: `Some(result)` when this process is a child.
pub fn child_main() -> Option<BenchResult<()>> {
    let role = std::env::var(ROLE_ENV).ok()?;
    Some(match role.as_str() {
        "kill_writer" => kill_writer_child(),
        "put_writer" => put_writer_child(),
        "inc_writer" => inc_writer_child(),
        "put_reader" => put_reader_child(),
        other => Err(crate::err(std::io::Error::other(format!(
            "unknown torture role {other}"
        )))),
    })
}

fn env_dir() -> BenchResult<PathBuf> {
    Ok(PathBuf::from(std::env::var("TORTURE_DIR")?))
}

fn kill_writer_child() -> BenchResult<()> {
    let dir = env_dir()?;
    let progress = std::env::var("TORTURE_PROGRESS")?;
    let db = primecortex_db::Db::open(&dir, Options::default())?;
    let mut n = 0u64;
    loop {
        n += 1;
        let key = format!("k{n}");
        db.write(|tx| {
            tx.put("counters", b"n", &n.to_le_bytes())?;
            tx.put("rows", key.as_bytes(), &torture_value(n))
        })?;
        let tmp = format!("{progress}.tmp");
        std::fs::write(&tmp, n.to_string())?;
        std::fs::rename(&tmp, &progress)?;
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn put_writer_child() -> BenchResult<()> {
    let dir = env_dir()?;
    let child_id: u64 = std::env::var("TORTURE_CHILD_ID")
        .unwrap_or_else(|_| "0".into())
        .parse()
        .map_err(crate::err)?;
    let iters: u64 = std::env::var("TORTURE_ITERS")
        .unwrap_or_else(|_| TORTURE_PUTS.to_string())
        .parse()
        .map_err(crate::err)?;
    let db = primecortex_db::Db::open(&dir, Options::default())?;
    for i in 0..iters {
        let key = format!("w{child_id}-{i:05}");
        db.put("rows", key.as_bytes(), &torture_value(i))?;
    }
    Ok(())
}

/// Read-modify-write increment child for the 8-process kill suite:
/// counter increment and own sequenced row land in ONE transaction;
/// progress (committed count) is recorded after each ack.
fn inc_writer_child() -> BenchResult<()> {
    let dir = env_dir()?;
    let child_id: u64 = std::env::var("TORTURE_CHILD_ID")
        .unwrap_or_else(|_| "0".into())
        .parse()
        .map_err(crate::err)?;
    let iters: u64 = std::env::var("TORTURE_ITERS")
        .unwrap_or_else(|_| contention8::INC8_ITERS.to_string())
        .parse()
        .map_err(crate::err)?;
    let progress = std::env::var("TORTURE_PROGRESS")?;
    let db = primecortex_db::Db::open(&dir, Options::default())?;
    for seq in 0..iters {
        let key = format!("w{child_id}-{seq:05}");
        db.write(|tx| {
            let cur = tx
                .get("counters", b"n")?
                .and_then(|b| b.get(..8).and_then(|s| s.try_into().ok()))
                .map(u64::from_le_bytes)
                .unwrap_or(0);
            tx.put("counters", b"n", &(cur + 1).to_le_bytes())?;
            tx.put("rows", key.as_bytes(), &torture_value(seq))
        })?;
        let tmp = format!("{progress}.tmp{child_id}");
        std::fs::write(&tmp, (seq + 1).to_string())?;
        std::fs::rename(&tmp, &progress)?;
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn put_reader_child() -> BenchResult<()> {
    let dir = env_dir()?;
    let target: u64 = std::env::var("TORTURE_TARGET")
        .unwrap_or_else(|_| (TORTURE_WRITERS * TORTURE_PUTS).to_string())
        .parse()
        .map_err(crate::err)?;
    let db = primecortex_db::Db::open(&dir, Options::default())?;
    let deadline = Instant::now() + Duration::from_secs(240);
    let mut prev = 0usize;
    loop {
        let rows = db.scan_prefix("rows", b"w")?;
        for (_, value) in &rows {
            if crate::workload::torture_value_seq(value).is_none() {
                return Err(crate::err(std::io::Error::other("reader saw torn value")));
            }
        }
        if rows.len() < prev {
            return Err(crate::err(std::io::Error::other(
                "reader count went backwards",
            )));
        }
        prev = rows.len();
        if prev as u64 >= target {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(crate::err(std::io::Error::other(format!(
                "reader deadline: saw {prev}/{target} rows"
            ))));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn check_prefix(db: &primecortex_db::Db, model: &[Vec<u8>]) -> Result<(), String> {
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
pub(crate) struct Sweep {
    pub(crate) correct: usize,
    pub(crate) crc_errors: usize,
    pub(crate) wrong: Vec<u64>,
}

pub(crate) fn sweep(db: &primecortex_db::Db, model: &[Vec<u8>]) -> Result<Sweep, String> {
    let mut out = Sweep {
        correct: 0,
        crc_errors: 0,
        wrong: Vec::new(),
    };
    for (i, expected) in model.iter().enumerate() {
        match db.get("rows", format!("k{i:03}").as_bytes()) {
            Ok(Some(value)) if value == *expected => out.correct += 1,
            Ok(_) => out.wrong.push(i as u64),
            Err(primecortex_db::Error::Corruption { .. }) => out.crc_errors += 1,
            Err(e) => return Err(format!("sweep key k{i:03}: unexpected error {e}")),
        }
    }
    Ok(out)
}
