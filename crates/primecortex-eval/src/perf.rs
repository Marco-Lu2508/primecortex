//! Performance measurements (Blueprint §2.8): cold start and latency.
//!
//! Honesty rules for this module:
//! - [`measure_cold_start`] times *binary start until the REPL banner is
//!   printed* (`primecortex` with no args reads stdin to EOF, so the test
//!   feeds an empty stdin and times process start → exit). It returns
//!   `None` when the binary is unavailable instead of inventing a number.
//! - [`measure_latency`] and [`measure_token_scenario`] run the offline
//!   fake provider through the real agent loop, so they measure harness
//!   overhead only — never model quality or provider TTFT. Live-model
//!   numbers belong in `docs/BENCHMARKS.md` as opt-in measurements.
//! - Nothing here asserts budgets as test failures: budgets in
//!   `docs/BENCHMARKS.md` are targets with a 10% regression gate once a
//!   baseline exists; CI today only checks the measurements are sane
//!   (finite, non-negative, scenario completes).

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many cold-start runs the median is taken over (when requested).
pub const COLD_START_RUNS: usize = 5;

/// Locate the built `primecortex` binary next to the test harness
/// binary (`<target>/debug/deps/<test>` → `<target>/debug/primecortex`).
/// Returns `None` when it was not built (unit-test-only runs).
#[must_use]
pub fn primecortex_binary() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?;
    for name in ["primecortex", "primecortex.exe"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Measure one cold start: spawn the binary with empty stdin (REPL sees
/// EOF and exits after printing its banner) and time start → exit.
/// `None` when the binary is missing or the spawn failed.
pub async fn measure_cold_start(binary: &std::path::Path) -> Option<Duration> {
    let start = Instant::now();
    let mut child = tokio::process::Command::new(binary)
        .args(["repl"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Close stdin immediately: the REPL reads EOF, prints, exits.
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt as _;
        let _ = stdin.shutdown().await;
    }
    let status = child.wait().await.ok()?;
    if !status.success() {
        return None;
    }
    Some(start.elapsed())
}

/// Median of `runs` cold starts (each run individually skippable on
/// failure). `None` if every run failed or the binary is missing.
pub async fn measure_cold_start_median(binary: &std::path::Path, runs: usize) -> Option<Duration> {
    let mut samples = Vec::new();
    for _ in 0..runs.max(1) {
        if let Some(d) = measure_cold_start(binary).await {
            samples.push(d);
        }
    }
    median_duration(&mut samples)
}

/// Median of a sample set (sorts in place). `None` for an empty set.
#[must_use]
pub fn median_duration(samples: &mut [Duration]) -> Option<Duration> {
    if samples.is_empty() {
        return None;
    }
    samples.sort();
    Some(samples[samples.len() / 2])
}

/// Latency of one fake-provider turn through the real loop (harness
/// overhead: stream drain + tool dispatch + history bookkeeping).
pub async fn measure_latency(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    prompt: &str,
) -> Duration {
    let agent = Agent::new(provider, tools, cfg);
    let ctx = ToolContext {
        cwd: cwd.into(),
        session_id: "bench-latency".to_owned(),
    };
    let mut history: Vec<Message> = Vec::new();
    let start = Instant::now();
    let _ = agent.run_turn(&mut history, prompt.to_owned(), &ctx).await;
    start.elapsed()
}

/// Wall-clock + token usage of one scenario run (fake provider).
#[derive(Debug, Clone, PartialEq)]
pub struct TokenScenario {
    /// Wall-clock time of the turn.
    pub millis: u128,
    /// Prompt tokens reported by the provider (fake: nominal).
    pub prompt_tokens: u64,
    /// Completion tokens reported by the provider (fake: nominal).
    pub completion_tokens: u64,
    /// Whether the turn finished cleanly.
    pub finished_cleanly: bool,
}

/// Run one prompt and report latency + usage from the turn outcome.
pub async fn measure_token_scenario(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    prompt: &str,
) -> TokenScenario {
    let agent = Agent::new(provider, tools, cfg);
    let ctx = ToolContext {
        cwd: cwd.into(),
        session_id: "bench-token".to_owned(),
    };
    let mut history: Vec<Message> = Vec::new();
    let start = Instant::now();
    match agent.run_turn(&mut history, prompt.to_owned(), &ctx).await {
        Ok(out) => TokenScenario {
            millis: start.elapsed().as_millis(),
            prompt_tokens: out.usage.prompt_tokens,
            completion_tokens: out.usage.completion_tokens,
            finished_cleanly: out.finished_cleanly,
        },
        Err(_) => TokenScenario {
            millis: start.elapsed().as_millis(),
            prompt_tokens: 0,
            completion_tokens: 0,
            finished_cleanly: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;

    fn registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(ReadFileTool));
        Arc::new(r)
    }

    #[test]
    fn median_of_samples() {
        let mut v = vec![
            Duration::from_millis(30),
            Duration::from_millis(10),
            Duration::from_millis(20),
        ];
        assert_eq!(median_duration(&mut v), Some(Duration::from_millis(20)));
        assert_eq!(median_duration(&mut []), None);
    }

    #[tokio::test]
    async fn latency_measures_fake_turn_quickly() {
        let d = measure_latency(
            Arc::new(FakeProvider::text_only("ready")),
            registry(),
            AgentConfig::default(),
            "/tmp",
            "ping",
        )
        .await;
        // Generous bound: this pins "the harness is not secretly slow",
        // not a budget. Budgets live in docs/BENCHMARKS.md.
        assert!(d < Duration::from_secs(5), "fake turn took {d:?}");
    }

    #[tokio::test]
    async fn token_scenario_reports_fake_usage() {
        let s = measure_token_scenario(
            Arc::new(FakeProvider::text_only("ready")),
            registry(),
            AgentConfig::default(),
            "/tmp",
            "ping",
        )
        .await;
        assert!(s.finished_cleanly);
        assert_eq!(s.prompt_tokens, 1);
        assert_eq!(s.completion_tokens, 1);
    }

    #[tokio::test]
    async fn cold_start_with_real_binary_when_available() {
        // The primecortex binary is built by `cargo test --workspace`
        // (cli crate). When present, measure for real; when absent
        // (single-crate test runs), assert the honest None path instead
        // of inventing a number.
        match primecortex_binary() {
            Some(bin) => {
                let d = measure_cold_start(&bin).await.expect("cold start measured");
                assert!(d < Duration::from_secs(30), "cold start {d:?}");
                if let Some(median) = measure_cold_start_median(&bin, COLD_START_RUNS).await {
                    assert!(median < Duration::from_secs(30), "median {median:?}");
                }
            }
            None => {
                assert!(
                    measure_cold_start(std::path::Path::new("/nonexistent/pc-bin"))
                        .await
                        .is_none()
                );
            }
        }
    }
}
