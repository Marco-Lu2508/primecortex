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
/// Build-time SHA wins (see `git_sha_and_source`); the cwd lookup
/// is only the fallback when the build had no git.
#[must_use]
pub fn current_git_sha() -> String {
    git_sha_and_source().0
}

/// The build-time git SHA stamped by `build.rs`, if the build ran
/// inside a checkout with git available.
#[must_use]
pub fn build_git_sha() -> Option<&'static str> {
    option_env!("PC_BUILD_GIT_SHA").filter(|s| !s.is_empty())
}

/// Resolve the row `git_sha` + its source label: the build-time
/// stamp when present (`"build"`), else cwd `HEAD`
/// (`"cwd-head"`), else `"unknown"` (`"unknown"`). Pure seam over
/// the two lookups so the fallback order is unit-tested.
fn resolve_git_sha(build: Option<&str>, cwd_head: Option<String>) -> (String, &'static str) {
    if let Some(sha) = build.filter(|s| !s.is_empty()) {
        return (sha.to_owned(), "build");
    }
    match cwd_head.filter(|s| !s.trim().is_empty()) {
        Some(sha) => (sha.trim().to_owned(), "cwd-head"),
        None => ("unknown".to_owned(), "unknown"),
    }
}

/// `(git_sha, source)` for bench rows: build-time first, cwd
/// `HEAD` only as fallback, and the source label (`build` |
/// `cwd-head` | `unknown`) so a row note can say which produced
/// its SHA (T28 bench honesty).
#[must_use]
pub fn git_sha_and_source() -> (String, &'static str) {
    resolve_git_sha(build_git_sha(), cwd_head_sha())
}

fn cwd_head_sha() -> Option<String> {
    match Command::new("git").args(["rev-parse", "HEAD"]).output() {
        Ok(out) if out.status.success() => {
            let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            (!sha.is_empty()).then_some(sha)
        }
        _ => None,
    }
}

/// Bounded executed-tool sequence for a row note (T28 bench
/// honesty): `tools=tool_search,browser.open,fs.write`, at most
/// 20 names, then `+N` for the remainder; `tools=none` when the
/// turn executed nothing. Step gaps in a trace explain
/// themselves against this list.
#[must_use]
pub fn format_tools_note(tools_run: &[String]) -> String {
    const MAX_SHOWN: usize = 20;
    if tools_run.is_empty() {
        return "tools=none".to_owned();
    }
    let shown = &tools_run[..tools_run.len().min(MAX_SHOWN)];
    let extra = tools_run.len() - shown.len();
    if extra > 0 {
        format!("tools={}+{extra}", shown.join(","))
    } else {
        format!("tools={}", shown.join(","))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_sha_resolution_prefers_build_then_cwd_then_unknown() {
        assert_eq!(
            resolve_git_sha(Some("buildsha"), Some("cwdsha".to_owned())),
            ("buildsha".to_owned(), "build")
        );
        assert_eq!(
            resolve_git_sha(None, Some("cwdsha".to_owned())),
            ("cwdsha".to_owned(), "cwd-head")
        );
        assert_eq!(
            resolve_git_sha(Some(""), Some("  ".to_owned())),
            ("unknown".to_owned(), "unknown")
        );
        assert_eq!(
            resolve_git_sha(None, None),
            ("unknown".to_owned(), "unknown")
        );
    }

    #[test]
    fn tools_note_is_bounded_at_twenty_names() {
        assert_eq!(format_tools_note(&[]), "tools=none");
        assert_eq!(
            format_tools_note(&["tool_search".to_owned(), "browser.open".to_owned()]),
            "tools=tool_search,browser.open"
        );
        let many: Vec<String> = (0..23).map(|i| format!("t{i}")).collect();
        let note = format_tools_note(&many);
        let shown: Vec<&str> = note
            .strip_prefix("tools=")
            .expect("prefix")
            .split(',')
            .collect();
        assert_eq!(shown.len(), 20, "at most 20 names shown: {note}");
        assert!(note.ends_with("+3"), "remainder counted: {note}");
        assert!(note.contains("t19+3"), "boundary name then +N: {note}");
    }
}
