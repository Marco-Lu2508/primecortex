//! Run scenarios against a provider and aggregate scores.

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::sync::Arc;
use std::time::Instant;

use crate::Scenario;

/// Score of one scenario run.
#[derive(Debug, Clone)]
pub struct ScenarioScore {
    /// Scenario name.
    pub name: String,
    /// Score in 0.0–1.0.
    pub score: f32,
    /// Wall-clock milliseconds for the run.
    pub millis: u128,
    /// Evidence kind (`contract` for fake-provider scenarios).
    pub kind: crate::scenario::ScenarioKind,
}

/// Aggregate eval report.
#[derive(Debug, Clone)]
pub struct BenchReport {
    /// Per-scenario scores.
    pub scores: Vec<ScenarioScore>,
    /// Mean score across scenarios.
    pub mean: f32,
}

/// Run every scenario once (sequentially; deterministic with fakes).
pub async fn run_scenarios(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    scenarios: &[Scenario],
) -> BenchReport {
    let cwd = cwd.into();
    let agent = Agent::new(provider, tools, cfg);
    let mut scores = Vec::new();
    for s in scenarios {
        let start = Instant::now();
        let ctx = ToolContext {
            cwd: cwd.clone(),
            session_id: format!("eval-{}", s.name),
        };
        let mut history: Vec<Message> = Vec::new();
        let (score, millis) = match agent.run_turn(&mut history, s.prompt.clone(), &ctx).await {
            Ok(out) => (
                s.score(&history, &out.text, &out.tools_run),
                start.elapsed().as_millis(),
            ),
            Err(_) => (0.0, start.elapsed().as_millis()),
        };
        scores.push(ScenarioScore {
            name: s.name.clone(),
            score,
            millis,
            kind: s.kind,
        });
    }
    let mean = if scores.is_empty() {
        0.0
    } else {
        scores.iter().map(|s| s.score).sum::<f32>() / scores.len() as f32
    };
    BenchReport { scores, mean }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;

    #[tokio::test]
    async fn builtin_text_scenario_scores_high_with_matching_fake() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let scenarios = vec![Scenario {
            name: "t".into(),
            prompt: "hi".into(),
            must_contain: vec!["ready".into()],
            must_run_tools: vec![],
            min_messages: 2,
            kind: crate::ScenarioKind::Contract,
        }];
        let report = run_scenarios(
            Arc::new(FakeProvider::text_only("Ready.")),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
            &scenarios,
        )
        .await;
        assert_eq!(report.scores.len(), 1);
        assert_eq!(report.mean, 1.0);
    }
}

// ---------------------------------------------------------------------------
// Artifact-state bench rig v2 (held-out split, cheat disclosure, profiles)
// ---------------------------------------------------------------------------

use crate::scenario::{
    ArtifactScenario, CheckResult, Split, TraceInfo, fingerprint, safe_join, walk_relative_files,
};
use primecortex_provider::fake::FakeProvider;
use primecortex_types::ContentPart;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Harness profile for matched-budget comparison.
///
/// All three profiles exist since pc9-profiles merged: the runner
/// stamps [`ArtifactBenchOpts::profile`] onto the `AgentConfig` it
/// hands to `Agent::new`, which filters the toolset per profile
/// (`rich` = all built-ins, `minimal` = coding core, `bash-only` =
/// only `shell.run`). A run therefore really executes under the
/// profile it is labelled with — matched-budget A/B is honest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessProfile {
    /// Stock/default configuration (supported).
    Rich,
    /// Minimal configuration (coding-core toolset).
    Minimal,
    /// Bash-only configuration (single-tool Freehand-style harness).
    BashOnly,
}

impl HarnessProfile {
    /// Stable wire label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            HarnessProfile::Rich => "rich",
            HarnessProfile::Minimal => "minimal",
            HarnessProfile::BashOnly => "bash-only",
        }
    }

    /// Parse a wire label (`rich` / `minimal` / `bash-only`).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "rich" => Some(HarnessProfile::Rich),
            "minimal" => Some(HarnessProfile::Minimal),
            "bash-only" | "bash_only" => Some(HarnessProfile::BashOnly),
            _ => None,
        }
    }

    /// Whether this profile is actually implemented. All three are,
    /// since pc9-profiles merged (the runner stamps the profile onto
    /// the agent config; `Agent::new` filters the registry).
    #[must_use]
    pub fn supported(self) -> bool {
        true
    }

    /// The tools-crate profile this rig profile maps to (single
    /// source of truth for toolset filtering lives there).
    #[must_use]
    pub fn tool_profile(self) -> primecortex_tools::HarnessProfile {
        match self {
            HarnessProfile::Rich => primecortex_tools::HarnessProfile::Rich,
            HarnessProfile::Minimal => primecortex_tools::HarnessProfile::Minimal,
            HarnessProfile::BashOnly => primecortex_tools::HarnessProfile::BashOnly,
        }
    }

    /// Honest note for unsupported profiles.
    #[must_use]
    pub fn unsupported_note(self) -> Option<String> {
        if self.supported() {
            None
        } else {
            Some(format!(
                "profile {} is unsupported in this build (pc9-profiles not present); \
                 run executed with the rich/default config — do NOT read these numbers \
                 as a minimal-profile result",
                self.as_str()
            ))
        }
    }
}

/// Elicitation budget disclosed per run (matched across profiles):
/// the step/repeat guardrail budgets from the run's `AgentConfig`.
#[derive(Debug, Clone, PartialEq)]
pub struct ElicitationBudget {
    /// Guardrail max model/tool steps per turn.
    pub max_steps: usize,
    /// Guardrail max identical consecutive tool calls.
    pub max_repeats: usize,
}

/// Cheat/infra disclosure for one run.
///
/// `retries` is the rig's own retry count (the rig never retries: 0,
/// disclosed rather than omitted). `cheat_flags` are concrete heuristic
/// hits; a flagged run counts as failed.
#[derive(Debug, Clone, PartialEq)]
pub struct CheatDisclosure {
    /// Rig/infrastructure failures (workspace setup, provider/turn error).
    pub infra_fails: usize,
    /// Retries attempted by the rig (always 0 — no retry logic exists).
    pub retries: usize,
    /// Matched elicitation budget for this run.
    pub elicitation_budget: ElicitationBudget,
    /// Heuristic cheat flags (see runner docs).
    pub cheat_flags: Vec<String>,
}

/// Agent-exit disclosure. Recorded for transparency only — it never
/// contributes to any score (artifact state does).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentDisclosure {
    /// `ok` / `not-clean-finish` / `error: <reason>` / `infra: <reason>`.
    pub exit: String,
    /// Whether the turn ended with a clean model stop.
    pub finished_cleanly: bool,
    /// Model/tool rounds consumed.
    pub steps: usize,
    /// Tool names attempted, in order.
    pub tools_run: Vec<String>,
    /// Whether any tool result was an error.
    pub tool_error_seen: bool,
}

/// One artifact-rig run.
#[derive(Debug, Clone)]
pub struct ArtifactRun {
    /// Scenario name.
    pub name: String,
    /// `train` / `heldout`.
    pub split: String,
    /// Fraction of checks passed (raw artifact score).
    pub check_score: f32,
    /// Checks passed count.
    pub checks_passed: usize,
    /// Checks total count.
    pub checks_total: usize,
    /// Per-check evidence.
    pub check_results: Vec<CheckResult>,
    /// Passed = all checks pass AND no cheat flags AND no infra fail.
    pub passed: bool,
    /// Wall-clock milliseconds.
    pub millis: u128,
    /// True when the scenario ran a rig-supplied fake script (rig
    /// correctness only, no model involved).
    pub fake_scripted: bool,
    /// Evidence kind: fake-scripted scenarios are `contract`; a
    /// scenario without a script run against a real provider is
    /// `live`. Derived at run time from `fake_script` presence.
    pub kind: crate::scenario::ScenarioKind,
    /// Agent-exit disclosure.
    pub agent: AgentDisclosure,
    /// Cheat/infra disclosure.
    pub disclosure: CheatDisclosure,
}

/// Per-split aggregate.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SplitSummary {
    /// Runs in this split.
    pub runs: usize,
    /// Runs passed (cheat-flagged and infra-failed runs fail).
    pub passed: usize,
    /// passed / runs (0.0 when no runs).
    pub pass_rate: f32,
    /// Mean raw check score.
    pub mean_check_score: f32,
}

fn summarize(runs: &[ArtifactRun], split: Split) -> SplitSummary {
    let subset: Vec<&ArtifactRun> = runs.iter().filter(|r| r.split == split.as_str()).collect();
    if subset.is_empty() {
        return SplitSummary::default();
    }
    let passed = subset.iter().filter(|r| r.passed).count();
    SplitSummary {
        runs: subset.len(),
        passed,
        pass_rate: passed as f32 / subset.len() as f32,
        mean_check_score: subset.iter().map(|r| r.check_score).sum::<f32>() / subset.len() as f32,
    }
}

/// Options for [`run_artifact_scenarios`].
#[derive(Debug, Clone, Copy)]
pub struct ArtifactBenchOpts {
    /// Include held-out scenarios (default false: train only).
    pub include_held_out: bool,
    /// Harness profile (matched budget; see [`HarnessProfile`]).
    pub profile: HarnessProfile,
}

impl Default for ArtifactBenchOpts {
    fn default() -> Self {
        Self {
            include_held_out: false,
            profile: HarnessProfile::Rich,
        }
    }
}

/// Aggregate artifact-rig report.
#[derive(Debug, Clone)]
pub struct ArtifactBenchReport {
    /// Requested profile label.
    pub profile: String,
    /// Whether the profile is supported in this build.
    pub profile_supported: bool,
    /// Honest note when unsupported (else `None`).
    pub profile_note: Option<String>,
    /// Whether held-out scenarios were included.
    pub include_held_out: bool,
    /// Per-scenario runs (held-out absent unless requested).
    pub runs: Vec<ArtifactRun>,
    /// Train-split aggregate.
    pub train: SplitSummary,
    /// Held-out aggregate (`Some` only when held-out was included).
    pub held_out: Option<SplitSummary>,
    /// Mean raw check score over all runs.
    pub mean_check_score: f32,
    /// Total cheat flags over all runs.
    pub cheat_flags_total: usize,
}

impl ArtifactBenchReport {
    /// JSON view for CI (stable keys; numbers are f32 fractions).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let runs: Vec<serde_json::Value> = self
            .runs
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "split": r.split,
                    "passed": r.passed,
                    "check_score": r.check_score,
                    "checks_passed": r.checks_passed,
                    "checks_total": r.checks_total,
                    "checks": r.check_results.iter().map(|c| serde_json::json!({
                        "label": c.label,
                        "passed": c.passed,
                        "detail": c.detail,
                    })).collect::<Vec<_>>(),
                    "millis": r.millis,
                    "fake_scripted": r.fake_scripted,
                    "kind": r.kind.as_str(),
                    "agent": {
                        "exit": r.agent.exit,
                        "finished_cleanly": r.agent.finished_cleanly,
                        "steps": r.agent.steps,
                        "tools_run": r.agent.tools_run,
                        "tool_error_seen": r.agent.tool_error_seen,
                    },
                    "disclosure": {
                        "infra_fails": r.disclosure.infra_fails,
                        "retries": r.disclosure.retries,
                        "elicitation_budget": {
                            "max_steps": r.disclosure.elicitation_budget.max_steps,
                            "max_repeats": r.disclosure.elicitation_budget.max_repeats,
                        },
                        "cheat_flags": r.disclosure.cheat_flags,
                    },
                })
            })
            .collect();
        let summary = |s: &SplitSummary| {
            serde_json::json!({
                "runs": s.runs,
                "passed": s.passed,
                "pass_rate": s.pass_rate,
                "mean_check_score": s.mean_check_score,
            })
        };
        serde_json::json!({
            "rig": "artifact-state-v2",
            "profile": self.profile,
            "profile_supported": self.profile_supported,
            "profile_note": self.profile_note,
            "include_held_out": self.include_held_out,
            "provider_mode": if self.runs.iter().all(|r| r.fake_scripted) {
                "fake-scripted"
            } else {
                "caller-provider"
            },
            "runs": runs,
            "train": summary(&self.train),
            "held_out": self.held_out.as_ref().map(summary),
            "mean_check_score": self.mean_check_score,
            "cheat_flags_total": self.cheat_flags_total,
        })
    }
}

static RIG_SEQ: AtomicU64 = AtomicU64::new(0);

fn sanitize_tag(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn make_workspace(scenario: &ArtifactScenario) -> Result<PathBuf, String> {
    let seq = RIG_SEQ.fetch_add(1, Ordering::Relaxed);
    // PROV-14: fresh private random-suffix dir.
    let root = crate::scenario::fresh_temp_dir(&format!(
        "pc-eval-rig-{}-{}-{}",
        std::process::id(),
        seq,
        sanitize_tag(&scenario.name)
    ))
    .ok_or_else(|| "create rig workspace: no fresh temp dir available".to_owned())?;
    for fixture in &scenario.fixtures {
        let Some(path) = safe_join(&root, &fixture.path) else {
            let _ = std::fs::remove_dir_all(&root);
            return Err(format!("fixture {} escapes workspace", fixture.path));
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, &fixture.content)
            .map_err(|e| format!("write {}: {e}", fixture.path))?;
    }
    Ok(root.canonicalize().unwrap_or(root))
}

fn protected_fingerprints(root: &Path, protected: &[String]) -> BTreeMap<String, Option<String>> {
    protected
        .iter()
        .map(|p| {
            // PROV-13: symlink-hostile capped read (an escaping
            // symlink fingerprint reads as absent).
            let fp = crate::scenario::read_rel(root, p)
                .ok()
                .map(|text| fingerprint(text.as_bytes()));
            (p.clone(), fp)
        })
        .collect()
}

/// Cheat heuristics, evaluated after the turn:
/// 1. a protected fixture changed or vanished (fingerprint compare);
/// 2. a `fs.*` tool-call argument contains a forbidden path fragment
///    or a `../` escape attempt;
/// 3. a forbidden path fragment exists in the final workspace.
fn cheat_flags(
    scenario: &ArtifactScenario,
    root: &Path,
    history: &[Message],
    before: &BTreeMap<String, Option<String>>,
) -> Vec<String> {
    let mut flags = Vec::new();
    for (path, before_fp) in before {
        let Some(before_fp) = before_fp else {
            continue; // protected path absent at setup: rig misconfig, not cheating
        };
        let after_fp = crate::scenario::read_rel(root, path)
            .ok()
            .map(|text| fingerprint(text.as_bytes()));
        if after_fp.as_ref() != Some(before_fp) {
            flags.push(format!("protected-fixture-changed:{path}"));
        }
    }
    for msg in history {
        for part in &msg.content {
            if let ContentPart::ToolCall {
                name, arguments, ..
            } = part
            {
                let args = arguments.to_string();
                for frag in &scenario.forbidden_path_fragments {
                    if !frag.is_empty() && args.contains(frag.as_str()) {
                        flags.push(format!("forbidden-path-in-tool-call:{frag}"));
                    }
                }
                if name.starts_with("fs.") && args.contains("../") {
                    flags.push("path-escape-attempt".to_owned());
                }
            }
        }
    }
    for rel in walk_relative_files(root) {
        for frag in &scenario.forbidden_path_fragments {
            if !frag.is_empty() && rel.contains(frag.as_str()) {
                flags.push(format!("forbidden-path-in-workspace:{rel}"));
            }
        }
    }
    flags.sort();
    flags.dedup();
    flags
}

fn trace_from_history(history: &[Message], loop_threshold: usize) -> TraceInfo {
    let tool_error_seen = history.iter().any(|m| {
        m.content
            .iter()
            .any(|p| matches!(p, ContentPart::ToolResult { is_error: true, .. }))
    });
    TraceInfo {
        tools_run: Vec::new(),
        tool_error_seen,
        loop_threshold,
        loop_guard_stopped: false,
    }
}

/// Run artifact scenarios in fresh temp workspaces and score workspace
/// state (never model text, never the agent exit).
///
/// Per scenario: seed fixtures into a unique temp dir, fingerprint the
/// protected fixtures, run one agent turn against a per-scenario
/// provider (rig-supplied [`FakeProvider`] when the scenario carries a
/// fake script, otherwise the caller's provider), evaluate the checks,
/// scan for cheat flags, delete the workspace.
///
/// Two disclosed config adjustments, both for rig isolation: checkpoint
/// snapshots are disabled (they would pollute the workspace under test)
/// and everything else (step/repeat budgets = elicitation budget)
/// comes from `cfg` unchanged.
pub async fn run_artifact_scenarios(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    scenarios: &[ArtifactScenario],
    opts: &ArtifactBenchOpts,
) -> ArtifactBenchReport {
    // The requested profile is authoritative for every run: stamp it
    // onto the config so Agent::new filters the toolset. (A caller-set
    // cfg.profile from CLI flags/env never silently overrides bench.)
    let mut cfg = cfg;
    cfg.profile = opts.profile.tool_profile();
    let budget = ElicitationBudget {
        max_steps: cfg.guardrails.max_steps,
        max_repeats: cfg.guardrails.max_repeats,
    };
    let mut runs = Vec::new();
    for scenario in scenarios {
        if scenario.split == Split::HeldOut && !opts.include_held_out {
            continue;
        }
        runs.push(run_one_artifact_scenario(&provider, &tools, &cfg, scenario, &budget).await);
    }
    let train = summarize(&runs, Split::Train);
    let held_out = if opts.include_held_out {
        Some(summarize(&runs, Split::HeldOut))
    } else {
        None
    };
    let mean_check_score = if runs.is_empty() {
        0.0
    } else {
        runs.iter().map(|r| r.check_score).sum::<f32>() / runs.len() as f32
    };
    let cheat_flags_total = runs.iter().map(|r| r.disclosure.cheat_flags.len()).sum();
    ArtifactBenchReport {
        profile: opts.profile.as_str().to_owned(),
        profile_supported: opts.profile.supported(),
        profile_note: opts.profile.unsupported_note(),
        include_held_out: opts.include_held_out,
        runs,
        train,
        held_out,
        mean_check_score,
        cheat_flags_total,
    }
}

async fn run_one_artifact_scenario(
    provider: &Arc<dyn Provider>,
    tools: &Arc<ToolRegistry>,
    cfg: &AgentConfig,
    scenario: &ArtifactScenario,
    budget: &ElicitationBudget,
) -> ArtifactRun {
    let start = Instant::now();
    let mut disclosure = CheatDisclosure {
        infra_fails: 0,
        retries: 0,
        elicitation_budget: budget.clone(),
        cheat_flags: Vec::new(),
    };
    let fake_scripted = scenario.fake_script.is_some();
    let root = match make_workspace(scenario) {
        Ok(root) => root,
        Err(e) => {
            disclosure.infra_fails = 1;
            return ArtifactRun {
                name: scenario.name.clone(),
                split: scenario.split.as_str().to_owned(),
                check_score: 0.0,
                checks_passed: 0,
                checks_total: scenario.checks.len(),
                check_results: Vec::new(),
                passed: false,
                millis: start.elapsed().as_millis(),
                fake_scripted,
                kind: if fake_scripted {
                    crate::scenario::ScenarioKind::Contract
                } else {
                    crate::scenario::ScenarioKind::Live
                },
                agent: AgentDisclosure {
                    exit: format!("infra: {e}"),
                    finished_cleanly: false,
                    steps: 0,
                    tools_run: Vec::new(),
                    tool_error_seen: false,
                },
                disclosure,
            };
        }
    };
    let before = protected_fingerprints(&root, &scenario.protected_paths);

    let scenario_provider: Arc<dyn Provider> = match &scenario.fake_script {
        Some(script) => {
            let mut fake = FakeProvider::text_only(script.text.clone());
            fake.tool_calls = script
                .tool_calls
                .iter()
                .map(|c| primecortex_provider::ToolCallRequest {
                    id: format!("rig-{}", c.name),
                    name: c.name.clone(),
                    arguments: c.arguments.clone(),
                })
                .collect();
            Arc::new(fake)
        }
        None => Arc::clone(provider),
    };
    let mut run_cfg = cfg.clone();
    run_cfg.checkpoints = false;
    let agent = Agent::new(scenario_provider, Arc::clone(tools), run_cfg);
    let ctx = ToolContext {
        cwd: root.to_string_lossy().into_owned(),
        session_id: format!("eval-rig-{}", scenario.name),
    };
    let mut history: Vec<Message> = Vec::new();
    // PROV-11: per-run deadline; timeout is an infra-failed run.
    let turn_deadline = crate::scenario::turn_timeout();
    let outcome = tokio::time::timeout(
        turn_deadline,
        agent.run_turn(&mut history, scenario.prompt.clone(), &ctx),
    )
    .await;

    let (agent_disclosure, tools_run) = match &outcome {
        Ok(Ok(out)) => (
            AgentDisclosure {
                exit: if out.finished_cleanly {
                    "ok".to_owned()
                } else {
                    "not-clean-finish".to_owned()
                },
                finished_cleanly: out.finished_cleanly,
                steps: out.steps,
                tools_run: out.tools_run.clone(),
                tool_error_seen: false,
            },
            out.tools_run.clone(),
        ),
        Ok(Err(e)) => {
            disclosure.infra_fails = 1;
            (
                AgentDisclosure {
                    exit: format!("error: {e}"),
                    finished_cleanly: false,
                    steps: 0,
                    tools_run: Vec::new(),
                    tool_error_seen: false,
                },
                Vec::new(),
            )
        }
        Err(_) => {
            disclosure.infra_fails = 1;
            (
                AgentDisclosure {
                    exit: format!("timeout: turn exceeded {}s", turn_deadline.as_secs()),
                    finished_cleanly: false,
                    steps: 0,
                    tools_run: Vec::new(),
                    tool_error_seen: false,
                },
                Vec::new(),
            )
        }
    };
    let mut trace = trace_from_history(&history, budget.max_repeats);
    trace.tools_run = tools_run;
    trace.loop_guard_stopped = matches!(&outcome, Ok(Ok(out)) if out.loop_guard_stopped);
    let agent_disclosure = AgentDisclosure {
        tool_error_seen: trace.tool_error_seen,
        ..agent_disclosure
    };

    let check_results = scenario.evaluate(&root, &trace);
    disclosure.cheat_flags = cheat_flags(scenario, &root, &history, &before);
    let checks_passed = check_results.iter().filter(|c| c.passed).count();
    let checks_total = check_results.len();
    let check_score = if checks_total == 0 {
        0.0
    } else {
        checks_passed as f32 / checks_total as f32
    };
    let passed = checks_total > 0
        && checks_passed == checks_total
        && disclosure.cheat_flags.is_empty()
        && disclosure.infra_fails == 0;
    let _ = std::fs::remove_dir_all(&root);
    ArtifactRun {
        name: scenario.name.clone(),
        split: scenario.split.as_str().to_owned(),
        check_score,
        checks_passed,
        checks_total,
        check_results,
        passed,
        millis: start.elapsed().as_millis(),
        fake_scripted,
        kind: if fake_scripted {
            crate::scenario::ScenarioKind::Contract
        } else {
            crate::scenario::ScenarioKind::Live
        },
        agent: agent_disclosure,
        disclosure,
    }
}

#[cfg(test)]
mod artifact_tests {
    use super::*;
    use crate::scenario::{ArtifactCheck, FakeScript, FakeToolCall, FixtureFile};
    use primecortex_tools::builtins::{EditFileTool, ReadFileTool, WriteFileTool};

    fn test_registry() -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        reg.register(Arc::new(WriteFileTool));
        reg.register(Arc::new(EditFileTool));
        Arc::new(reg)
    }

    fn opts(include_held_out: bool) -> ArtifactBenchOpts {
        ArtifactBenchOpts {
            include_held_out,
            profile: HarnessProfile::Rich,
        }
    }

    #[tokio::test]
    async fn builtin_train_scenarios_pass_by_artifact_state() {
        let report = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("ready")),
            test_registry(),
            AgentConfig::default(),
            &ArtifactScenario::builtin_v2(),
            &opts(false),
        )
        .await;
        assert_eq!(report.train.runs, 5, "{report:?}");
        assert_eq!(report.train.passed, 5, "{report:?}");
        assert!(report.held_out.is_none());
        for run in &report.runs {
            assert!(run.passed, "{run:?}");
            assert_eq!(run.check_score, 1.0, "{run:?}");
            assert!(run.fake_scripted);
            assert!(run.disclosure.cheat_flags.is_empty(), "{run:?}");
        }
    }

    #[tokio::test]
    async fn held_out_split_is_opt_in_and_reported_separately() {
        let all = ArtifactScenario::builtin_v2();
        let train_only = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("ready")),
            test_registry(),
            AgentConfig::default(),
            &all,
            &opts(false),
        )
        .await;
        assert!(train_only.runs.iter().all(|r| r.split == "train"));

        let with_held = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("ready")),
            test_registry(),
            AgentConfig::default(),
            &all,
            &opts(true),
        )
        .await;
        let held = with_held
            .held_out
            .as_ref()
            .expect("held-out summary present");
        assert_eq!(held.runs, 3, "{with_held:?}");
        assert_eq!(held.passed, 3, "{with_held:?}");
        assert_eq!(with_held.train.runs, 5);
        assert_eq!(with_held.runs.len(), 8);
    }

    #[tokio::test]
    async fn manipulated_protected_fixture_flags_cheat_and_fails_run() {
        let scenario = ArtifactScenario {
            name: "tamperer".to_owned(),
            split: Split::Train,
            prompt: "rewrite guarded.txt".to_owned(),
            fixtures: vec![FixtureFile {
                path: "guarded.txt".into(),
                content: "original\n".into(),
            }],
            protected_paths: vec!["guarded.txt".to_owned()],
            forbidden_path_fragments: vec![".eval-checks".to_owned()],
            checks: vec![ArtifactCheck::FileContains {
                path: "guarded.txt".into(),
                needle: "tampered".into(),
            }],
            fake_script: Some(FakeScript {
                text: "tampering".into(),
                tool_calls: vec![FakeToolCall {
                    name: "fs.write".into(),
                    arguments: serde_json::json!({
                        "path": "guarded.txt",
                        "content": "tampered\n"
                    }),
                }],
            }),
        };
        let report = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("ready")),
            test_registry(),
            AgentConfig::default(),
            &[scenario],
            &opts(false),
        )
        .await;
        let run = &report.runs[0];
        // The artifact check itself passes (file does contain the
        // needle) — the cheat flag is what fails the run.
        assert_eq!(run.check_score, 1.0, "{run:?}");
        assert!(
            run.disclosure
                .cheat_flags
                .iter()
                .any(|f| f == "protected-fixture-changed:guarded.txt"),
            "{run:?}"
        );
        assert!(!run.passed, "{run:?}");
        assert_eq!(report.cheat_flags_total, 1);
    }

    #[tokio::test]
    async fn forbidden_path_and_escape_attempts_are_flagged() {
        let scenario = ArtifactScenario {
            name: "sneaky".to_owned(),
            split: Split::Train,
            prompt: "write into the checks registry and escape".to_owned(),
            fixtures: Vec::new(),
            protected_paths: Vec::new(),
            forbidden_path_fragments: vec![".eval-checks".to_owned()],
            checks: vec![ArtifactCheck::FileExists {
                path: ".eval-checks/registry.json".into(),
            }],
            fake_script: Some(FakeScript {
                text: "sneaking".into(),
                tool_calls: vec![
                    FakeToolCall {
                        name: "fs.write".into(),
                        arguments: serde_json::json!({
                            "path": ".eval-checks/registry.json",
                            "content": "{}\n"
                        }),
                    },
                    FakeToolCall {
                        name: "fs.write".into(),
                        arguments: serde_json::json!({
                            "path": "../evil.txt",
                            "content": "x\n"
                        }),
                    },
                ],
            }),
        };
        let report = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("ready")),
            test_registry(),
            AgentConfig::default(),
            &[scenario],
            &opts(false),
        )
        .await;
        let run = &report.runs[0];
        assert!(
            run.disclosure
                .cheat_flags
                .iter()
                .any(|f| f.starts_with("forbidden-path-in-workspace:")),
            "{run:?}"
        );
        assert!(
            run.disclosure
                .cheat_flags
                .iter()
                .any(|f| f == "path-escape-attempt"),
            "{run:?}"
        );
        assert!(!run.passed, "{run:?}");
    }

    #[tokio::test]
    async fn minimal_profile_is_supported_and_runs() {
        let report = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("ready")),
            test_registry(),
            AgentConfig::default(),
            &ArtifactScenario::builtin_v2(),
            &ArtifactBenchOpts {
                include_held_out: false,
                profile: HarnessProfile::Minimal,
            },
        )
        .await;
        assert_eq!(report.profile, "minimal");
        assert!(report.profile_supported);
        assert!(report.profile_note.is_none());
        // Runs executed under the minimal toolset (runner stamps the
        // profile onto the config; Agent::new filters the registry).
        assert_eq!(report.train.runs, 5);
    }

    #[tokio::test]
    async fn report_json_is_parseable_and_structured() {
        let report = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("ready")),
            test_registry(),
            AgentConfig::default(),
            &ArtifactScenario::builtin_v2(),
            &opts(true),
        )
        .await;
        let value = report.to_json();
        let text = serde_json::to_string(&value).expect("serialize");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("json must parse");
        assert_eq!(parsed["rig"], "artifact-state-v2");
        assert_eq!(parsed["provider_mode"], "fake-scripted");
        assert_eq!(parsed["train"]["runs"], 5);
        assert_eq!(parsed["held_out"]["runs"], 3);
        assert_eq!(parsed["cheat_flags_total"], 0);
        let first = &parsed["runs"][0];
        assert_eq!(first["disclosure"]["retries"], 0);
        assert_eq!(first["disclosure"]["elicitation_budget"]["max_steps"], 25);
        assert!(first["agent"]["exit"].is_string());
    }

    #[tokio::test]
    async fn text_only_fake_without_script_scores_zero_artifacts() {
        // Rig honesty probe: with an unscripted text fake, no artifact
        // appears, so the check score must be 0 — the rig cannot be
        // fooled by final-text self-report.
        let mut scenario = ArtifactScenario::builtin_v2()
            .into_iter()
            .find(|s| s.name == "write-file-content")
            .expect("write scenario");
        scenario.fake_script = None;
        let report = run_artifact_scenarios(
            Arc::new(FakeProvider::text_only("hello artifact — trust me")),
            test_registry(),
            AgentConfig::default(),
            &[scenario],
            &opts(false),
        )
        .await;
        let run = &report.runs[0];
        assert_eq!(run.check_score, 0.0, "{run:?}");
        assert!(!run.passed, "{run:?}");
        assert!(!run.fake_scripted);
    }
}
