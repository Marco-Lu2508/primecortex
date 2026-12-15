//! Stored eval runs: the evidence `skills promote` consumes.
//!
//! A promotion is only as honest as its score source. This module
//! persists one JSON record per eval run (run id, UTC seconds,
//! provider mode, per-scenario scores, mean, content hash) under
//! `<data-dir>/eval-runs/`. `skills promote --run <id>` verifies the
//! record (re-hashing its content) and promotes with the recorded
//! mean — the score never comes from the command line.
//!
//! Hash: SHA-256 over a canonical JSON form (sorted scenario names,
//! fixed-point score rendering) so a hand-edited score changes the
//! hash and is rejected. The hash is NOT a signature: anyone with
//! write access to the data dir can forge a whole record; the gate
//! blocks casual self-issued scores, not a hostile local user.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Subdirectory of the data dir holding eval-run records.
pub const EVAL_RUNS_DIR_NAME: &str = "eval-runs";

/// One recorded eval run (the promotion evidence record).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EvalRunRecord {
    /// Stable run id (`eval-<utc>-<seq>` or caller-supplied slug).
    pub run_id: String,
    /// UTC seconds when the run finished.
    pub created_at: i64,
    /// `fake-scripted` / `caller-provider` / `contract` / `live`.
    pub provider_mode: String,
    /// Per-scenario scores by name (0.0–1.0).
    pub scores: BTreeMap<String, f32>,
    /// Mean score across `scores` (recomputed on load; the stored
    /// value is informational and the hash covers it).
    pub mean: f32,
    /// SHA-256 hex over [`EvalRunRecord::canonical_form`].
    pub hash: String,
}

impl EvalRunRecord {
    /// Canonical bytes the hash covers (run id excluded so the same
    /// evidence re-recorded under a new id keeps its hash).
    #[must_use]
    pub fn canonical_form(&self) -> String {
        let mut lines = format!("v1|{}|{}\n", self.created_at, self.provider_mode);
        for (name, score) in &self.scores {
            lines.push_str(&format!("{name}={:.6}\n", score));
        }
        format!("{lines}mean={:.6}\n", self.mean)
    }

    /// SHA-256 hex of [`Self::canonical_form`].
    #[must_use]
    pub fn content_hash(&self) -> String {
        primecortex_core::guardrails::sha256_hex(self.canonical_form().as_bytes())
    }

    /// Whether the stored hash matches the recomputed content hash.
    #[must_use]
    pub fn verify(&self) -> bool {
        self.hash == self.content_hash()
            && self
                .scores
                .values()
                .all(|s| s.is_finite() && (0.0..=1.0).contains(s))
    }
}

/// Directory holding eval-run records under a data dir.
#[must_use]
pub fn eval_runs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(EVAL_RUNS_DIR_NAME)
}

/// Record one finished run and return its record (hash stamped).
/// `run_id` must be a plain slug (no separators / `..`).
pub fn record_eval_run(
    data_dir: &Path,
    run_id: &str,
    created_at: i64,
    provider_mode: &str,
    scores: BTreeMap<String, f32>,
) -> Result<EvalRunRecord, String> {
    if run_id.is_empty()
        || run_id.contains(['/', '\\', '\0'])
        || run_id.contains("..")
        || run_id.chars().any(|c| c.is_control())
    {
        return Err(format!("invalid eval run id {run_id:?}"));
    }
    if scores.is_empty() {
        return Err("eval run has no scenario scores".to_owned());
    }
    for (name, score) in &scores {
        if !score.is_finite() || !(0.0..=1.0).contains(score) {
            return Err(format!("eval score for {name} out of range: {score}"));
        }
    }
    let mean = scores.values().sum::<f32>() / scores.len() as f32;
    let mut record = EvalRunRecord {
        run_id: run_id.to_owned(),
        created_at,
        provider_mode: provider_mode.to_owned(),
        scores,
        mean,
        hash: String::new(),
    };
    record.hash = record.content_hash();
    let dir = eval_runs_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let path = dir.join(format!("{run_id}.json"));
    let text = serde_json::to_string_pretty(&record)
        .map_err(|e| format!("serialize eval run {run_id}: {e}"))?;
    std::fs::write(&path, format!("{text}\n"))
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(record)
}

/// Load and verify one recorded run by id. `Err` covers missing,
/// unparsable and hash-mismatched records (all fail promotion).
pub fn load_eval_run(data_dir: &Path, run_id: &str) -> Result<EvalRunRecord, String> {
    if run_id.is_empty()
        || run_id.contains(['/', '\\', '\0'])
        || run_id.contains("..")
        || run_id.chars().any(|c| c.is_control())
    {
        return Err(format!("invalid eval run id {run_id:?}"));
    }
    let path = eval_runs_dir(data_dir).join(format!("{run_id}.json"));
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("eval run {run_id:?} not found ({}): {e}", path.display()))?;
    let record: EvalRunRecord =
        serde_json::from_str(&text).map_err(|e| format!("eval run {run_id:?} unparsable: {e}"))?;
    if record.run_id != run_id {
        return Err(format!(
            "eval run {run_id:?} record id mismatch ({:?})",
            record.run_id
        ));
    }
    if !record.verify() {
        return Err(format!(
            "eval run {run_id:?} failed integrity check (hash mismatch or score out of range)"
        ));
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pcx2-learn-evalruns-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn record_load_round_trip_and_tamper_detected() {
        let dir = tmpdir("roundtrip");
        let scores = BTreeMap::from([("s1".to_owned(), 0.9_f32), ("s2".to_owned(), 0.8)]);
        let rec =
            record_eval_run(&dir, "run-1", 1_700_000_000, "fake-scripted", scores).expect("record");
        assert!((rec.mean - 0.85).abs() < 1e-6);
        let loaded = load_eval_run(&dir, "run-1").expect("load");
        assert_eq!(loaded.hash, rec.hash);
        // Tamper: rewrite the score without updating the hash.
        let path = eval_runs_dir(&dir).join("run-1.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        value["scores"]["s1"] = serde_json::json!(0.1);
        value["mean"] = serde_json::json!(0.45);
        std::fs::write(&path, value.to_string()).expect("tamper");
        assert!(
            load_eval_run(&dir, "run-1").is_err(),
            "tampered run rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_ids_and_missing_runs_rejected() {
        let dir = tmpdir("badids");
        assert!(load_eval_run(&dir, "../escape").is_err());
        assert!(load_eval_run(&dir, "missing").is_err());
        assert!(record_eval_run(&dir, "a/b", 0, "x", BTreeMap::from([("s".into(), 0.5)])).is_err());
        assert!(record_eval_run(&dir, "ok", 0, "x", BTreeMap::new()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
