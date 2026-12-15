//! Torture (b): power-cut via `IoHook`. For each fault kind
//! (write/sync/rename) and N = 1..=K, the hook fails the Nth armed
//! call (partial write of half the frame data on write faults, per
//! the trait doc). A fresh `Db` without the hook must reopen to
//! exactly the prefix of caller-acked commits: never a partial
//! transaction, never a later tx without earlier ones.

use std::io::{Seek, SeekFrom, Write as _};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use primecortex_db::{Db, Durability, IoHook, Options};
use serde_json::json;

use crate::BenchResult;
use crate::torture::{POWER_K, fresh};
use crate::workload::TORTURE_SEED;

const KIND_WRITE: u64 = 0;
const KIND_SYNC: u64 = 1;
const KIND_RENAME: u64 = 2;

/// Counting fault hook: fails exactly the Nth armed call of one kind.
#[derive(Debug, Default)]
struct FailHook {
    armed: AtomicBool,
    kind: AtomicU64,
    fail_at: AtomicU64,
    writes: AtomicU64,
    syncs: AtomicU64,
    renames: AtomicU64,
}

impl FailHook {
    fn arm(&self, kind: u64, fail_at: u64) {
        self.writes.store(0, Ordering::SeqCst);
        self.syncs.store(0, Ordering::SeqCst);
        self.renames.store(0, Ordering::SeqCst);
        self.kind.store(kind, Ordering::SeqCst);
        self.fail_at.store(fail_at, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }

    fn hit(&self, kind: u64, counter: &AtomicU64) -> bool {
        if !self.armed.load(Ordering::SeqCst) || self.kind.load(Ordering::SeqCst) != kind {
            return false;
        }
        let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
        n == self.fail_at.load(Ordering::SeqCst)
    }
}

impl IoHook for FailHook {
    fn on_write(&self, segment: &Path, offset: u64, data: &[u8]) -> Option<std::io::Result<()>> {
        if self.hit(KIND_WRITE, &self.writes) {
            // Torn write: half the frame lands, then failure.
            let mut file = std::fs::OpenOptions::new().write(true).open(segment).ok()?;
            file.seek(SeekFrom::Start(offset)).ok()?;
            file.write_all(&data[..data.len() / 2]).ok()?;
            return Some(Err(std::io::Error::other("injected partial write")));
        }
        None
    }

    fn on_sync(&self, _segment: &Path) -> std::io::Result<()> {
        if self.hit(KIND_SYNC, &self.syncs) {
            return Err(std::io::Error::other("injected sync failure"));
        }
        Ok(())
    }

    fn on_rename(&self, _from: &Path, _to: &Path) -> std::io::Result<()> {
        if self.hit(KIND_RENAME, &self.renames) {
            return Err(std::io::Error::other("injected rename failure"));
        }
        Ok(())
    }
}

/// Run all systematic fault trials; returns a JSON summary.
pub fn run(base: &std::path::Path) -> BenchResult<serde_json::Value> {
    let mut failures: Vec<serde_json::Value> = Vec::new();
    let mut passed = 0u64;
    let mut total = 0u64;
    for kind in [KIND_WRITE, KIND_SYNC, KIND_RENAME] {
        for n in 1..=POWER_K {
            total += 1;
            let tag = format!("power-k{kind}-n{n}");
            match one_trial(base, &tag, kind, n) {
                Ok(()) => passed += 1,
                Err(msg) => failures.push(json!({
                    "trial": tag,
                    "kind": kind_name(kind),
                    "n": n,
                    "error": msg,
                })),
            }
        }
    }
    Ok(json!({
        "suite": "powercut",
        "trials": total,
        "passed": passed,
        "failures": failures,
        "seed_base": format!("{TORTURE_SEED:#x}"),
        "note": "N=1..=12 per fault kind (write/sync/rename); trials where the fault never triggers (N beyond the call count) still assert the acked-prefix invariant",
    }))
}

fn kind_name(kind: u64) -> &'static str {
    match kind {
        KIND_WRITE => "write",
        KIND_SYNC => "sync",
        _ => "rename",
    }
}

fn value_for(key: &str) -> Vec<u8> {
    format!("val-{key}").into_bytes()
}

fn one_trial(base: &std::path::Path, tag: &str, kind: u64, n: u64) -> Result<(), String> {
    let dir = fresh(base, tag);
    let hook = Arc::new(FailHook::default());
    // Small segments force rotations (rename paths) during the trial.
    let opts = Options::default()
        .durability(Durability::Full)
        .segment_bytes(512)
        .io_hook(hook.clone());
    let db = Db::open(&dir, opts).map_err(|e| format!("open: {e}"))?;
    let base_keys = ["a0", "a1", "a2"];
    for key in base_keys {
        db.put("t", key.as_bytes(), &value_for(key))
            .map_err(|e| format!("base put {key} failed while disarmed: {e}"))?;
    }
    hook.arm(kind, n);
    let trial_keys: Vec<String> = (0..8u64).map(|i| format!("b{i}")).collect();
    let mut acked: Vec<bool> = Vec::new();
    for key in &trial_keys {
        acked.push(db.put("t", key.as_bytes(), &value_for(key)).is_ok());
    }
    hook.disarm();
    drop(db);
    // Fresh Db without the hook: state must equal the acked prefix.
    let db = Db::open(&dir, Options::default().segment_bytes(512))
        .map_err(|e| format!("reopen without hook failed: {e}"))?;
    let mut problems = Vec::new();
    for key in base_keys {
        let got = db.get("t", key.as_bytes()).map_err(|e| e.to_string())?;
        if got.as_deref() != Some(value_for(key).as_slice()) {
            problems.push(format!("base key {key} wrong after reopen"));
        }
    }
    for (key, was_acked) in trial_keys.iter().zip(&acked) {
        let got = db.get("t", key.as_bytes()).map_err(|e| e.to_string())?;
        let present = got.is_some();
        if present != *was_acked {
            problems.push(format!(
                "key {key}: present={present} but acked={was_acked}"
            ));
        }
        if present && got.as_deref() != Some(value_for(key).as_slice()) {
            problems.push(format!("key {key}: torn value after reopen"));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}
