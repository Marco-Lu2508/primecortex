//! Stored eval runs: the evidence `skills promote` consumes.
//!
//! A promotion is only as honest as its score source. This module
//! persists one JSON record per eval run (run id, UTC seconds,
//! provider mode, per-scenario scores, mean, content hash) under
//! `<data-dir>/eval-runs/`. `skills promote --run <id>` verifies the
//! record (re-hashing its content) and promotes with the recorded
//! mean — the score never comes from the command line.
//!
//! Promotion evidence must have evaluated the skill being promoted
//! (G2): a record carrying a [`SkillBinding`] names the skill, the
//! SHA-256 of the exact `SKILL.md` bytes evaluated, the A/B arm
//! means (A = no skills, B = only that skill) and the tasks. Only a
//! `live`, bound record whose hash still matches the current
//! `SKILL.md`, with B at/above the promotion threshold and strictly
//! above A, can promote — see [`check_skill_promotion`]. Records
//! without a binding (old shape) still load but never promote.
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

/// SHA-256 hex of `bytes` — the skill-hash helper promotion binding
/// uses for evaluated `SKILL.md` bytes.
#[must_use]
pub fn skill_sha256(bytes: &[u8]) -> String {
    primecortex_core::guardrails::sha256_hex(bytes)
}

/// Evidence binding one eval run to the exact skill it evaluated:
/// which skill, which bytes, A/B results, and over which tasks.
/// Written by the skill bench (`eval bench --skill`, see
/// `crate::skill_bench`); covered by the record content hash.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SkillBinding {
    /// Name of the evaluated skill.
    pub skill_name: String,
    /// SHA-256 hex of the evaluated `SKILL.md` file bytes.
    pub skill_sha256: String,
    /// Arm A mean (no skills injected).
    pub arm_a_mean: f32,
    /// Arm B mean (only this skill injected). The promotion score.
    pub arm_b_mean: f32,
    /// Number of tasks in the A/B (equals `task_ids.len()`).
    pub task_count: usize,
    /// Task ids, in run order.
    pub task_ids: Vec<String>,
}

impl SkillBinding {
    /// Whether the binding fields are internally valid (finite arm
    /// means in 0.0–1.0, non-empty name/hash/task list, count match).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let arm_ok = |v: f32| v.is_finite() && (0.0..=1.0).contains(&v);
        !self.skill_name.is_empty()
            && self.skill_sha256.len() == 64
            && self.skill_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && arm_ok(self.arm_a_mean)
            && arm_ok(self.arm_b_mean)
            && self.task_count > 0
            && self.task_count == self.task_ids.len()
            && self.task_ids.iter().all(|t| !t.is_empty())
    }
}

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
    /// value is informational and the hash covers it). For
    /// skill-bound records this is the arm-B mean.
    pub mean: f32,
    /// Optional skill binding (G2): present only on records written
    /// by the skill bench. `None` (including every pre-G2 record)
    /// loads fine but is refused for promotion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<SkillBinding>,
    /// SHA-256 hex over [`EvalRunRecord::canonical_form`].
    pub hash: String,
}

impl EvalRunRecord {
    /// Canonical bytes the hash covers (run id excluded so the same
    /// evidence re-recorded under a new id keeps its hash). Unbound
    /// records keep the pre-G2 `v1` form byte-for-byte, so old
    /// records still verify; bound records append one `skill=` line
    /// the hash covers too.
    #[must_use]
    pub fn canonical_form(&self) -> String {
        let mut lines = format!("v1|{}|{}\n", self.created_at, self.provider_mode);
        for (name, score) in &self.scores {
            lines.push_str(&format!("{name}={:.6}\n", score));
        }
        lines.push_str(&format!("mean={:.6}\n", self.mean));
        if let Some(binding) = &self.skill {
            lines.push_str(&format!(
                "skill={}|sha={}|a={:.6}|b={:.6}|n={}|tasks={}\n",
                binding.skill_name,
                binding.skill_sha256,
                binding.arm_a_mean,
                binding.arm_b_mean,
                binding.task_count,
                binding.task_ids.join(",")
            ));
        }
        lines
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
            && self.skill.as_ref().is_none_or(SkillBinding::is_valid)
    }
}

/// Whether `record` may promote `skill_name` whose current
/// `SKILL.md` bytes hash to `current_skill_sha256` (G2 evidence
/// rule). On success returns the promotion score (arm B mean).
/// Every refusal names its reason:
///
/// - a `contract` run (fake/echo provider — harness mechanics
///   only, never skill quality), or any non-`live` provider mode;
/// - a run without a skill binding (it evaluated no specific skill);
/// - a run bound to another skill;
/// - a run whose recorded skill hash differs from the current
///   `SKILL.md` bytes ("skill changed since the eval run");
/// - arm B below the lifecycle promotion threshold, or not
///   strictly above arm A.
pub fn check_skill_promotion(
    record: &EvalRunRecord,
    skill_name: &str,
    current_skill_sha256: &str,
) -> Result<f32, String> {
    if record.provider_mode == "contract" {
        return Err(format!(
            "promotion refused: eval run {:?} is a contract run (fake/echo provider); \
             contract runs measure harness mechanics only, not skill quality — \
             record a live skill bench run (primecortex eval bench --skill {skill_name})",
            record.run_id
        ));
    }
    if record.provider_mode != "live" {
        return Err(format!(
            "promotion refused: eval run {:?} is not a live run (provider_mode={:?}); \
             only live skill-bound runs promote",
            record.run_id, record.provider_mode
        ));
    }
    let Some(binding) = &record.skill else {
        return Err(format!(
            "promotion refused: eval run {:?} has no skill binding (it did not evaluate \
             a specific skill); record a live skill bench run \
             (primecortex eval bench --skill {skill_name})",
            record.run_id
        ));
    };
    if binding.skill_name != skill_name {
        return Err(format!(
            "promotion refused: eval run {:?} is bound to another skill {:?}, not {:?}",
            record.run_id, binding.skill_name, skill_name
        ));
    }
    if binding.skill_sha256 != current_skill_sha256 {
        return Err(format!(
            "promotion refused: skill changed since the eval run (recorded skill sha256 {} \
             != current SKILL.md sha256 {}); re-run the skill bench for the current bytes",
            binding.skill_sha256, current_skill_sha256
        ));
    }
    if binding.arm_b_mean < primecortex_skills::PROMOTION_THRESHOLD {
        return Err(format!(
            "promotion refused: arm B mean {:.3} is below the promotion threshold {:.2} \
             (arm A {:.3} over {} task(s))",
            binding.arm_b_mean,
            primecortex_skills::PROMOTION_THRESHOLD,
            binding.arm_a_mean,
            binding.task_count
        ));
    }
    if binding.arm_b_mean.partial_cmp(&binding.arm_a_mean) != Some(std::cmp::Ordering::Greater) {
        return Err(format!(
            "promotion refused: arm B mean {:.3} is not strictly above arm A mean {:.3} \
             ({} task(s)); the skill showed no measured win",
            binding.arm_b_mean, binding.arm_a_mean, binding.task_count
        ));
    }
    Ok(binding.arm_b_mean)
}

/// Directory holding eval-run records under a data dir.
#[must_use]
pub fn eval_runs_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(EVAL_RUNS_DIR_NAME)
}

/// Record one finished (unbound) run and return its record (hash
/// stamped). `run_id` must be a plain slug (no separators / `..`).
/// Unbound records load forever but never promote a skill (G2) —
/// use [`record_skill_eval_run`] for promotion evidence.
pub fn record_eval_run(
    data_dir: &Path,
    run_id: &str,
    created_at: i64,
    provider_mode: &str,
    scores: BTreeMap<String, f32>,
) -> Result<EvalRunRecord, String> {
    record_run_internal(data_dir, run_id, created_at, provider_mode, scores, None)
}

/// Record one finished skill-bench run bound to the exact skill
/// bytes it evaluated. `scores` are the per-task arm-B scores and
/// must cover exactly `binding.task_ids`; the record mean is their
/// mean and `binding.arm_b_mean` is the promotion score (the bench
/// producer sets both from the same arm; each is hash-covered
/// separately).
pub fn record_skill_eval_run(
    data_dir: &Path,
    run_id: &str,
    created_at: i64,
    provider_mode: &str,
    scores: BTreeMap<String, f32>,
    binding: SkillBinding,
) -> Result<EvalRunRecord, String> {
    if !binding.is_valid() {
        return Err(format!(
            "invalid skill binding for run {run_id:?}: skill={:?} sha256 len={} \
             arm_a={} arm_b={} task_count={} task_ids={}",
            binding.skill_name,
            binding.skill_sha256.len(),
            binding.arm_a_mean,
            binding.arm_b_mean,
            binding.task_count,
            binding.task_ids.len()
        ));
    }
    if scores.len() != binding.task_count
        || binding.task_ids.iter().any(|t| !scores.contains_key(t))
    {
        return Err(format!(
            "skill-bench scores for run {run_id:?} must cover exactly the bound task ids {:?}",
            binding.task_ids
        ));
    }
    record_run_internal(
        data_dir,
        run_id,
        created_at,
        provider_mode,
        scores,
        Some(binding),
    )
}

fn record_run_internal(
    data_dir: &Path,
    run_id: &str,
    created_at: i64,
    provider_mode: &str,
    scores: BTreeMap<String, f32>,
    skill: Option<SkillBinding>,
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
        skill,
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

    fn test_binding(arm_a: f32, arm_b: f32) -> SkillBinding {
        SkillBinding {
            skill_name: "fix-flaky-tests".to_owned(),
            skill_sha256: skill_sha256(b"---\nname: fix-flaky-tests\n---\nbody\n"),
            arm_a_mean: arm_a,
            arm_b_mean: arm_b,
            task_count: 2,
            task_ids: vec!["t1".to_owned(), "t2".to_owned()],
        }
    }

    #[test]
    fn bound_record_round_trip_covers_binding_in_hash() {
        let dir = tmpdir("bound");
        let binding = test_binding(0.4, 0.9);
        let sha = binding.skill_sha256.clone();
        let scores = BTreeMap::from([("t1".to_owned(), 1.0_f32), ("t2".to_owned(), 0.8)]);
        let _rec = record_skill_eval_run(&dir, "bound-1", 1_700_000_000, "live", scores, binding)
            .expect("record bound");
        let loaded = load_eval_run(&dir, "bound-1").expect("load bound");
        assert_eq!(loaded.skill.as_ref().expect("binding").skill_sha256, sha);
        assert_eq!(
            check_skill_promotion(&loaded, "fix-flaky-tests", &sha).expect("eligible"),
            0.9_f32
        );
        // Tamper with the binding only: hash must catch it.
        let path = eval_runs_dir(&dir).join("bound-1.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        value["skill"]["arm_b_mean"] = serde_json::json!(0.1);
        value["skill"]["arm_a_mean"] = serde_json::json!(0.0);
        std::fs::write(&path, value.to_string()).expect("tamper");
        assert!(
            load_eval_run(&dir, "bound-1").is_err(),
            "tampered binding rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_unbound_record_still_loads_but_never_promotes() {
        let dir = tmpdir("oldrecord");
        let scores = BTreeMap::from([("text-turn".to_owned(), 0.9_f32)]);
        record_eval_run(&dir, "old-1", 1_700_000_000, "live", scores).expect("record old");
        // Simulate a pre-G2 file: no `skill` key at all.
        let path = eval_runs_dir(&dir).join("old-1.json");
        let text = std::fs::read_to_string(&path).expect("read old");
        assert!(
            !text.contains("\"skill\""),
            "old shape has no binding: {text}"
        );
        let loaded = load_eval_run(&dir, "old-1").expect("old record loads");
        assert!(loaded.skill.is_none());
        let err = check_skill_promotion(&loaded, "fix-flaky-tests", &skill_sha256(b"x"))
            .expect_err("unbound refused");
        assert!(err.contains("no skill binding"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn promotion_eligibility_refusals_name_their_reason() {
        let dir = tmpdir("eligibility");
        let binding = test_binding(0.4, 0.9);
        let sha = binding.skill_sha256.clone();
        let scores = || BTreeMap::from([("t1".to_owned(), 1.0_f32), ("t2".to_owned(), 0.8)]);
        // Contract run (even bound + matching): refused as contract.
        let contract = record_skill_eval_run(&dir, "c-1", 1, "contract", scores(), binding.clone())
            .expect("record contract");
        let err = check_skill_promotion(&contract, "fix-flaky-tests", &sha).expect_err("contract");
        assert!(err.contains("contract"), "{err}");
        // Bound to another skill.
        let live = record_skill_eval_run(&dir, "l-1", 1, "live", scores(), binding.clone())
            .expect("record live");
        let err = check_skill_promotion(&live, "other-skill", &sha).expect_err("other skill");
        assert!(err.contains("another skill"), "{err}");
        // Skill changed since the eval run.
        let err = check_skill_promotion(&live, "fix-flaky-tests", &skill_sha256(b"edited"))
            .expect_err("changed");
        assert!(err.contains("skill changed since the eval run"), "{err}");
        // Arm B not strictly above A.
        let mut flat = binding.clone();
        flat.arm_a_mean = 0.9;
        let flat_rec =
            record_skill_eval_run(&dir, "l-2", 1, "live", scores(), flat).expect("record flat");
        let err = check_skill_promotion(&flat_rec, "fix-flaky-tests", &sha).expect_err("flat A/B");
        assert!(err.contains("not strictly above"), "{err}");
        // Arm B below threshold.
        let mut low = binding;
        low.arm_b_mean = 0.5;
        low.arm_a_mean = 0.1;
        let low_scores = BTreeMap::from([("t1".to_owned(), 0.5_f32), ("t2".to_owned(), 0.5)]);
        let low_rec =
            record_skill_eval_run(&dir, "l-3", 1, "live", low_scores, low).expect("record low");
        let err = check_skill_promotion(&low_rec, "fix-flaky-tests", &sha).expect_err("low B");
        assert!(err.contains("below the promotion threshold"), "{err}");
        // Binding scores must cover exactly the bound tasks.
        assert!(
            record_skill_eval_run(
                &dir,
                "l-4",
                1,
                "live",
                BTreeMap::from([("t1".to_owned(), 0.9_f32)]),
                test_binding(0.4, 0.9),
            )
            .is_err()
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
