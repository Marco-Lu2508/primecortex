//! Shared result schema for the neutral cross-harness bench (T18).
//!
//! One [`BenchRow`] per run, serialized as one JSONL line. The same
//! shape serves the PrimeCortex runner, the manual Hermes arm
//! (see `docs/BENCHMARK-HERMES-ARM.md`) and the learning pilot
//! ([`pilot_record_to_row`]), so rows from different harnesses land
//! in one table without translation.
//!
//! Honesty rules (BENCHMARKS.md): token and cost fields are `None`
//! when the provider/harness reported none — never estimated. Fake
//! rows carry `arm = "fake"` plus the fake provider's nominal usage
//! so they can never be mistaken for live evidence.

use crate::suite::{PilotArm, PilotRecord, PilotReport};
use serde::{Deserialize, Serialize};
use std::process::Command;

/// Current schema version stamped on every row.
pub const SCHEMA_VERSION: u64 = 1;

/// One bench run's result (one JSONL line).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchRow {
    /// Schema version ([`SCHEMA_VERSION`]).
    pub schema_version: u64,
    /// Stable run identifier (`<bank>-<task>-<seed>-<run>` for the
    /// library runner; operator-chosen for manual arms).
    pub run_id: String,
    /// Task-bank name from `bank.toml`.
    pub bank_name: String,
    /// Task-bank `version` from `bank.toml`.
    pub bank_version: u64,
    /// Task id within the bank.
    pub task_id: String,
    /// Task kind: `artifact` | `browser` | `shell` (pilot rows use
    /// `pilot`).
    pub kind: String,
    /// Harness under test: `primecortex` | `hermes` |
    /// `primecortex-pilot`.
    pub harness: String,
    /// Arm: `fake` | `live` | `off` | `placebo` | `frozen` (pilot
    /// `trace`/`oracle` arms keep their own labels).
    pub arm: String,
    /// Model label as reported by the provider/harness. `""` only
    /// when genuinely unknown (hand-built rows).
    pub model: String,
    /// Provider slug as reported by the provider (e.g. `fake`).
    pub provider_slug: String,
    /// Seed label of this run.
    pub seed: u64,
    /// Passed = every check passed (library runner additionally
    /// requires a non-error turn; see `runner`).
    pub passed: bool,
    /// Fraction of checks passed, `[0, 1]`.
    pub score: f64,
    /// Model steps consumed; `None` when no turn ran (e.g. an
    /// unsupported browser row).
    pub steps: Option<u64>,
    /// Provider-reported input tokens; `None` when unreported,
    /// never estimated.
    pub input_tokens: Option<u64>,
    /// Provider-reported output tokens; `None` likewise.
    pub output_tokens: Option<u64>,
    /// Harness wall time of the run, milliseconds.
    pub wall_ms: u64,
    /// Cost in USD when both usage and prices are known; `None`
    /// otherwise (fake rows included).
    pub cost_usd: Option<f64>,
    /// Run start, unix seconds. `0` for pilot-mapped rows (pilot
    /// records carry no start time).
    pub started_at_unix: i64,
    /// Git commit of the checkout that produced the row, or
    /// `"unknown"` outside a checkout.
    pub git_sha: String,
    /// Host platform label (`<os>-<arch>`).
    pub host_cpu: String,
    /// Free-form honesty note (unsupported reason, turn error,
    /// operator annotation on manual arms). `None` on clean rows;
    /// pre-existing row files without the field parse as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Unix seconds now (0 only if the system clock is before the epoch).
#[must_use]
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Short git SHA of the current checkout (`HEAD`), or `"unknown"`.
#[must_use]
pub fn current_git_sha() -> String {
    match Command::new("git").args(["rev-parse", "HEAD"]).output() {
        Ok(out) if out.status.success() => {
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if sha.is_empty() {
                "unknown".to_owned()
            } else {
                sha
            }
        }
        _ => "unknown".to_owned(),
    }
}

/// Host platform label (`<os>-<arch>`, e.g. `linux-x86_64`).
#[must_use]
pub fn host_cpu_label() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Map one learning-pilot record into the shared schema so pilot
/// arms (`off`/`placebo`/`frozen`) render in the same table as the
/// cross-harness bank rows. Model and provider slug both take the
/// report's provider label (the pilot opts carry no separate model
/// field); cost stays `None` (the pilot records no prices here);
/// `started_at_unix` is `0` (records carry no start time).
#[must_use]
pub fn pilot_record_to_row(record: &PilotRecord, report: &PilotReport) -> BenchRow {
    let arm = match record.arm {
        PilotArm::Off => "off",
        PilotArm::Placebo => "placebo",
        PilotArm::Frozen => "frozen",
        PilotArm::Trace => "trace",
        PilotArm::Oracle => "oracle",
    };
    BenchRow {
        schema_version: SCHEMA_VERSION,
        run_id: format!("pilot-{}-{}-{}", record.task, arm, record.seed),
        bank_name: "learning-pilot".to_owned(),
        bank_version: 1,
        task_id: record.task.clone(),
        kind: "pilot".to_owned(),
        harness: "primecortex-pilot".to_owned(),
        arm: arm.to_owned(),
        model: report.provider_label.clone(),
        provider_slug: report.provider_label.clone(),
        seed: record.seed,
        passed: record.passed,
        score: record.score,
        steps: Some(u64::try_from(record.steps).unwrap_or(u64::MAX)),
        input_tokens: record.prompt_tokens,
        output_tokens: record.completion_tokens,
        wall_ms: record.wall_ms,
        cost_usd: None,
        started_at_unix: 0,
        git_sha: current_git_sha(),
        host_cpu: host_cpu_label(),
        note: record.note.clone(),
    }
}
