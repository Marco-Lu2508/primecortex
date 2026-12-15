//! `bench score` core (T30 item 4): run exactly the runner's
//! check code against an EXISTING post-run workspace, so the
//! manual (Hermes) arm and the PrimeCortex arm are scored by
//! identical code instead of manual judgement.
//!
//! Scoring happens on a temp COPY of the given workspace:
//! pristine-restore dirs (code-task tests/`ci/`) are copied over
//! the copy before `command_exit0` checks run, and the given
//! workspace is never mutated. The per-seed confirmation-code
//! placeholder in check needles is substituted for the caller's
//! `--seed` (the same derivation the fixture server issued).
//! `__BENCH_URL__` substitution is a run-time concern (prompts),
//! not a scoring one — there is no server at scoring time.
//!
//! `tool_used` checks match against the caller-supplied executed
//! tool names after [`map_tool_names`] translation.

use super::bank::HarnessBank;
use super::support::{evaluate_checks, restore_pristine, substitute_seed_code};
use crate::scenario::TraceInfo;
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// One scored check (mirrors the rig `CheckResult` shape).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScoredCheck {
    /// Check label (`file_contains:path:text`, …).
    pub label: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Human-readable evidence (count, missing path, exit code).
    pub detail: String,
}

/// Full scoring report for one workspace.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ScoreReport {
    /// Bank task id that was scored.
    pub task_id: String,
    /// Task kind (`artifact|browser|shell|code`).
    pub kind: String,
    /// Seed used for `__BENCH_CODE__` substitution.
    pub seed: u64,
    /// Passed = every check passed.
    pub passed: bool,
    /// Fraction of checks passed, `[0, 1]`.
    pub score: f64,
    /// Per-check results in bank order.
    pub checks: Vec<ScoredCheck>,
    /// Executed tool names after Hermes→bench mapping.
    pub tools_mapped: Vec<String>,
    /// Scoring note (temp-copy/pristine/seed facts).
    pub note: String,
}

/// Translate executed tool names into bench vocabulary.
///
/// Documented mapping table (Hermes names → bench names):
///
/// | input | mapped |
/// | --- | --- |
/// | `browser_exec`, any `browser_*` | `browser.open` |
/// | `terminal` | `shell.run` |
/// | `read_file` | `fs.read` |
/// | `write_file` | `fs.write` |
/// | `patch` | `fs.edit` |
/// | anything containing `.` (already namespaced, e.g. `fs.read`, `shell.run`) | unchanged |
/// | anything else | unchanged |
///
/// Only the `tool_used` prefix matters for scoring, so
/// `browser_*` collapses to one representative `browser.` name.
#[must_use]
pub fn map_tool_names(raw: &[String]) -> Vec<String> {
    raw.iter()
        .map(|name| {
            let n = name.trim();
            if n == "browser_exec" || n.starts_with("browser_") {
                "browser.open".to_owned()
            } else if n == "terminal" {
                "shell.run".to_owned()
            } else if n == "read_file" {
                "fs.read".to_owned()
            } else if n == "write_file" {
                "fs.write".to_owned()
            } else if n == "patch" {
                "fs.edit".to_owned()
            } else {
                n.to_owned()
            }
        })
        .collect()
}

static SCORE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Score `workspace` (a post-run tree) against bank task
/// `task_id` at `seed`, with executed tool names `tools_raw`
/// (Hermes vocabulary OK — see [`map_tool_names`]).
///
/// # Errors
/// Unknown task id, workspace missing/not a directory, or the
/// temp copy cannot be made.
pub fn score_workspace(
    bank: &HarnessBank,
    task_id: &str,
    workspace: &Path,
    seed: u64,
    tools_raw: &[String],
) -> Result<ScoreReport, String> {
    let task = bank
        .tasks
        .iter()
        .find(|t| t.id == task_id)
        .ok_or_else(|| format!("bench score: no task {task_id:?} in bank"))?;
    if !workspace.is_dir() {
        return Err(format!(
            "bench score: workspace {} does not exist or is not a directory",
            workspace.display()
        ));
    }
    let seq = SCORE_SEQ.fetch_add(1, Ordering::Relaxed);
    // PROV-14: fresh private random-suffix scoring copy (no
    // pre-clean of a predictable path).
    let copy_root = crate::scenario::fresh_temp_dir(&format!(
        "pc-bench-score-{}-{seq}-{task_id}",
        std::process::id()
    ))
    .ok_or_else(|| "bench score: could not create temp scoring dir".to_owned())?;
    super::support::copy_workspace_tree(workspace, &copy_root).ok_or_else(|| {
        format!(
            "bench score: could not copy workspace {} to temp scoring dir",
            workspace.display()
        )
    })?;
    // Pristine tests/harness scripts overwrite the COPY (never
    // the caller's workspace), then the seed-code substitution
    // makes placeholder needles concrete for this seed.
    restore_pristine(task, &copy_root);
    let checks = substitute_seed_code(&task.checks, seed);
    let tools_mapped = map_tool_names(tools_raw);
    let trace = TraceInfo {
        tools_run: tools_mapped.clone(),
        // No trace input at scoring time: error/loop trace checks
        // honestly fail instead of being inferred from artifacts.
        tool_error_seen: false,
        loop_threshold: primecortex_core::AgentConfig::default()
            .guardrails
            .max_repeats,
        loop_guard_stopped: false,
    };
    let results = evaluate_checks(&checks, &copy_root, &trace);
    let _ = std::fs::remove_dir_all(&copy_root);
    let passed_count = results.iter().filter(|r| r.passed).count();
    let total = results.len();
    let score = if total == 0 {
        0.0
    } else {
        passed_count as f64 / total as f64
    };
    let pristine_note = if task.pristine.is_empty() {
        "pristine_restored=none".to_owned()
    } else {
        let dirs: Vec<&str> = task.pristine.iter().map(|d| d.rel.as_str()).collect();
        format!("pristine_restored={}", dirs.join(","))
    };
    Ok(ScoreReport {
        task_id: task.id.clone(),
        kind: task.kind.as_str().to_owned(),
        seed,
        passed: total > 0 && passed_count == total,
        score,
        checks: results
            .into_iter()
            .map(|r| ScoredCheck {
                label: r.label,
                passed: r.passed,
                detail: r.detail,
            })
            .collect(),
        tools_mapped: tools_mapped.clone(),
        note: format!(
            "scored in temp copy (workspace unmutated); seed={seed}; \
             tools_mapped={}; {pristine_note}; \
             trace checks score false (no trace input)",
            if tools_mapped.is_empty() {
                "none".to_owned()
            } else {
                tools_mapped.join(",")
            }
        ),
    })
}

/// Human-readable rendering of a [`ScoreReport`] for the CLI.
#[must_use]
pub fn format_score_human(report: &ScoreReport) -> String {
    let mut out = format!(
        "task={} kind={} seed={} passed={} score={:.3}\n",
        report.task_id, report.kind, report.seed, report.passed, report.score
    );
    for check in &report.checks {
        out.push_str(&format!(
            "{} {} ({})\n",
            if check.passed { "PASS" } else { "FAIL" },
            check.label,
            check.detail
        ));
    }
    out.push_str(&format!("note={}\n", report.note));
    out
}
