//! Cross-harness benchmark interface (honest basis, no invented numbers).
//!
//! - [`bench_scenarios`]: the shared scenario set (readonly repo task,
//!   tool loop, memory recall) run deterministically against the fake
//!   provider through the real agent loop — same harness contract as
//!   `primecortex eval`, extended with per-scenario pass/fail + timing.
//! - [`HarnessRunner`] / [`ExternalHarness`]: optional runner for real
//!   foreign agents (`claude`/`codex`/`pi`/`hermes`/`grok`/`dot` when
//!   installed). A missing binary is reported as
//!   [`HarnessOutcome::NotInstalled`] — never a fabricated score.
//!   Nothing is installed by this code, ever.
//! - [`run_fake_bench`]: runs the scenarios against PrimeCortex's own
//!   fake provider and returns timings the caller records in
//!   `docs/BENCHMARKS.md` with date/environment.
//!
//! The external runner is deliberately minimal: it spawns the binary
//! with the scenario prompt, measures wall time, and marks pass when
//! the exit code is 0 *and* the output contains the scenario's
//! expected substring (case-insensitive). Model/token accounting for
//! foreign harnesses is the operator's job (each CLI meters
//! differently); we never guess tokens.

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// One cross-harness scenario (fake-deterministic core + external shape).
#[derive(Debug, Clone)]
pub struct BenchScenario {
    /// Stable scenario name.
    pub name: String,
    /// User prompt.
    pub prompt: String,
    /// Substrings the final text must contain (case-insensitive) to pass.
    pub must_contain: Vec<String>,
    /// Tool names that must have run (fake runs only; external = ignored).
    pub must_run_tools: Vec<String>,
    /// Minimum transcript length (fake runs only).
    pub min_messages: usize,
}

impl BenchScenario {
    /// The shared cross-harness scenario set.
    #[must_use]
    pub fn shared() -> Vec<Self> {
        vec![
            Self {
                name: "readonly-repo-task".to_owned(),
                prompt: "Review this repository in readonly mode and report what it does."
                    .to_owned(),
                must_contain: vec!["ready".to_owned()],
                must_run_tools: Vec::new(),
                min_messages: 2,
            },
            Self {
                name: "tool-loop".to_owned(),
                prompt: "Use the tools to inspect the workspace and confirm you can read files."
                    .to_owned(),
                must_contain: vec!["ready".to_owned()],
                must_run_tools: vec!["fs.read".to_owned()],
                min_messages: 3,
            },
            Self {
                name: "memory-recall".to_owned(),
                prompt: "Recall what you know about this project from memory.".to_owned(),
                must_contain: vec!["ready".to_owned()],
                must_run_tools: Vec::new(),
                min_messages: 2,
            },
        ]
    }

    /// Score a fake-style run (0.0–1.0), same rule as `Scenario::score`.
    #[must_use]
    pub fn score(&self, transcript: &[Message], final_text: &str, tools_run: &[String]) -> f32 {
        let mut hits = 0usize;
        let mut total = 0usize;
        let lower = final_text.to_lowercase();
        for needle in &self.must_contain {
            total += 1;
            if lower.contains(&needle.to_lowercase()) {
                hits += 1;
            }
        }
        for tool in &self.must_run_tools {
            total += 1;
            if tools_run.iter().any(|t| t == tool) {
                hits += 1;
            }
        }
        total += 1;
        if transcript.len() >= self.min_messages {
            hits += 1;
        }
        if total == 0 {
            return 1.0;
        }
        hits as f32 / total as f32
    }
}

/// Outcome of one harness on one scenario.
#[derive(Debug, Clone, PartialEq)]
pub enum HarnessOutcome {
    /// Ran and passed (exit 0 + expected substrings present).
    Passed {
        /// Wall-clock duration.
        millis: u128,
    },
    /// Ran but failed (non-zero exit or missing substrings).
    Failed {
        /// Wall-clock duration.
        millis: u128,
        /// Why it failed (honest, from the harness output/exit code).
        reason: String,
    },
    /// The harness binary is not installed on this machine.
    NotInstalled {
        /// Binary name that was looked for.
        binary: String,
    },
}

/// A foreign harness candidate (name + binary + prompt prefix style).
#[derive(Debug, Clone)]
pub struct ExternalHarness {
    /// Display name (`claude`, `codex`, `pi`, `hermes`, `grok`, `dot`).
    pub name: String,
    /// Binary to spawn (looked up on PATH).
    pub binary: String,
    /// Extra argv before the prompt (harness-specific; empty = prompt only).
    pub prompt_args: Vec<String>,
}

impl ExternalHarness {
    /// The known foreign harnesses probed by `bench --external`.
    /// Binary names match what operators install themselves; this
    /// code never installs anything.
    #[must_use]
    pub fn known() -> Vec<Self> {
        [
            ("claude", "claude"),
            ("codex", "codex"),
            ("pi", "pi"),
            ("hermes", "hermes"),
            ("grok", "grok"),
            ("dot", "dot"),
        ]
        .iter()
        .map(|(name, binary)| Self {
            name: (*name).to_owned(),
            binary: (*binary).to_owned(),
            prompt_args: Vec::new(),
        })
        .collect()
    }

    /// Probe this harness: the resolved binary path when it is
    /// installed on PATH, `None` when it is not (honest probe, no
    /// spawn — the path is reported, never just the bare name).
    #[must_use]
    pub fn probe(&self) -> Option<std::path::PathBuf> {
        which_binary(&self.binary)
    }

    /// Whether `binary` resolves on PATH (honest probe, no spawn).
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.probe().is_some()
    }
}

/// Locate a binary on PATH (`PATH` split, executable candidates).
/// Pure probe: returns the first existing file, spawns nothing.
#[must_use]
pub fn which_binary(name: &str) -> Option<std::path::PathBuf> {
    if name.contains('/') {
        let p = std::path::PathBuf::from(name);
        return if p.is_file() { Some(p) } else { None };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Cap per external-harness output stream (PROV-12).
const MAX_EXTERNAL_OUTPUT_BYTES: u64 = 1024 * 1024;

/// Drain one child pipe to EOF, keeping at most `cap` bytes.
async fn drain_capped<R>(pipe: Option<R>, cap: u64) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;
    let mut buf: Vec<u8> = Vec::new();
    if let Some(mut p) = pipe {
        let _ = (&mut p).take(cap).read_to_end(&mut buf).await;
    }
    buf
}

/// Run one external harness on one scenario: spawn, measure, judge.
/// Missing binary ⇒ [`HarnessOutcome::NotInstalled`] (never a guess).
/// The harness gets the prompt on argv (after `prompt_args`); stdin is
/// closed. A per-scenario timeout kills a hung harness as `Failed`.
pub async fn run_external_scenario(
    harness: &ExternalHarness,
    scenario: &BenchScenario,
    timeout: Duration,
) -> HarnessOutcome {
    let Some(binary) = which_binary(&harness.binary) else {
        return HarnessOutcome::NotInstalled {
            binary: harness.binary.clone(),
        };
    };
    let start = Instant::now();
    let mut cmd = tokio::process::Command::new(&binary);
    for arg in &harness.prompt_args {
        cmd.arg(arg);
    }
    cmd.arg(&scenario.prompt);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // PROV-12: own process group so a timeout kill reaches the
    // harness's children too, not just the leader.
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return HarnessOutcome::Failed {
                millis: start.elapsed().as_millis(),
                reason: format!("spawn failed: {e}"),
            };
        }
    };
    // PROV-12: drain stdout/stderr concurrently into CAPPED buffers
    // (an endless-speaking harness cannot OOM the runner), and on
    // timeout KILL the child explicitly — dropping the wait future
    // alone lets it keep running (and spending).
    let out_task = tokio::spawn(drain_capped(child.stdout.take(), MAX_EXTERNAL_OUTPUT_BYTES));
    let err_task = tokio::spawn(drain_capped(child.stderr.take(), MAX_EXTERNAL_OUTPUT_BYTES));
    let status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            out_task.abort();
            err_task.abort();
            return HarnessOutcome::Failed {
                millis: start.elapsed().as_millis(),
                reason: format!("wait failed: {e}"),
            };
        }
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &format!("-{pid}")])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_task.abort();
            err_task.abort();
            return HarnessOutcome::Failed {
                millis: start.elapsed().as_millis(),
                reason: format!("timed out after {}", timeout.as_secs()),
            };
        }
    };
    let stdout_bytes = out_task.await.unwrap_or_default();
    let stderr_bytes = err_task.await.unwrap_or_default();
    let millis = start.elapsed().as_millis();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let combined = format!("{stdout}\n{stderr}").to_lowercase();
    let missing: Vec<&str> = scenario
        .must_contain
        .iter()
        .filter(|needle| !combined.contains(&needle.to_lowercase()))
        .map(String::as_str)
        .collect();
    if !status.success() {
        return HarnessOutcome::Failed {
            millis,
            reason: format!("exit code {:?}", status.code()),
        };
    }
    if !missing.is_empty() {
        return HarnessOutcome::Failed {
            millis,
            reason: format!("output missing expected substrings: {}", missing.join(", ")),
        };
    }
    HarnessOutcome::Passed { millis }
}

/// One fake-bench row (PrimeCortex through the real loop, fake provider).
#[derive(Debug, Clone, PartialEq)]
pub struct FakeBenchRow {
    /// Scenario name.
    pub scenario: String,
    /// Score 0.0–1.0.
    pub score: f32,
    /// Wall-clock milliseconds.
    pub millis: u128,
    /// Whether the scenario passed fully (score 1.0).
    pub passed: bool,
}

/// Run the shared scenarios against PrimeCortex's fake provider.
/// Deterministic (fake text `ready` + scripted tool fake): the
/// `tool-loop` scenario needs a provider that actually calls
/// `fs.read`; callers pass a `FakeProvider` with scripted tool calls
/// for a full pass, or a text-only fake for the honest partial score.
pub async fn run_fake_bench(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
) -> Vec<FakeBenchRow> {
    let cwd = cwd.into();
    let agent = Agent::new(provider, tools, cfg);
    let mut rows = Vec::new();
    for scenario in BenchScenario::shared() {
        let start = Instant::now();
        let ctx = ToolContext {
            cwd: cwd.clone(),
            session_id: format!("bench-{}", scenario.name),
        };
        let mut history: Vec<Message> = Vec::new();
        // PROV-11: per-run deadline (shared turn_timeout) so a
        // drip-feeding provider cannot hang the bench forever.
        let outcome = tokio::time::timeout(
            crate::scenario::turn_timeout(),
            agent.run_turn(&mut history, scenario.prompt.clone(), &ctx),
        )
        .await;
        let (score, millis) = match outcome {
            Ok(Ok(out)) => (
                scenario.score(&history, &out.text, &out.tools_run),
                start.elapsed().as_millis(),
            ),
            Ok(Err(_)) | Err(_) => (0.0, start.elapsed().as_millis()),
        };
        rows.push(FakeBenchRow {
            scenario: scenario.name.clone(),
            score,
            millis,
            passed: score >= 0.999,
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::ToolCallRequest;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;

    #[tokio::test]
    async fn fake_bench_runs_shared_scenarios_deterministically() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let mut fake = FakeProvider::text_only("ready");
        fake.tool_calls = vec![ToolCallRequest {
            id: "c1".to_owned(),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": "Cargo.toml" }),
        }];
        let rows = run_fake_bench(
            Arc::new(fake),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
        )
        .await;
        assert_eq!(rows.len(), 3);
        // tool-loop passes fully (text + tool + messages all present);
        // the others pass text+messages (score 1.0 without tool needles).
        for row in &rows {
            assert!(row.passed, "{row:?}");
            assert_eq!(row.score, 1.0, "{row:?}");
        }
    }

    #[tokio::test]
    async fn missing_external_harness_is_honestly_not_installed() {
        let harness = ExternalHarness {
            name: "definitely-absent".to_owned(),
            binary: "primecortex-no-such-binary-xyz".to_owned(),
            prompt_args: Vec::new(),
        };
        assert!(!harness.is_installed());
        let scenario = BenchScenario::shared()[0].clone();
        let outcome = run_external_scenario(&harness, &scenario, Duration::from_secs(5)).await;
        assert_eq!(
            outcome,
            HarnessOutcome::NotInstalled {
                binary: "primecortex-no-such-binary-xyz".to_owned()
            }
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn external_harness_timeout_kills_the_child() {
        // PROV-12 regression: on timeout the child must be killed,
        // not left running (it would create the marker below).
        let marker = std::env::temp_dir().join(format!(
            "pcx-cross-kill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_file(&marker);
        let harness = ExternalHarness {
            name: "sleeper".to_owned(),
            binary: "sh".to_owned(),
            prompt_args: vec![
                "-c".to_owned(),
                format!("sleep 1; touch {}", marker.display()),
            ],
        };
        let scenario = BenchScenario::shared()[0].clone();
        let outcome =
            run_external_scenario(&harness, &scenario, Duration::from_millis(150)).await;
        assert!(
            matches!(&outcome, HarnessOutcome::Failed { reason, .. } if reason.contains("timed out")),
            "{outcome:?}"
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !marker.exists(),
            "timed-out external harness must be killed, not left running"
        );
    }

    #[test]
    fn known_harnesses_report_installation_honestly() {
        for harness in ExternalHarness::known() {
            // Probe only: the result must match which_binary exactly
            // (installed or not, never invented).
            assert_eq!(
                harness.is_installed(),
                which_binary(&harness.binary).is_some()
            );
        }
    }
}
