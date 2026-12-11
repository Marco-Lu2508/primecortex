//! Reproducible eval suite runner (Opus masterplan Phase 1.1, light).
//!
//! A [`SuiteTask`] is `(id, prompt, worktree seed, scorer name)`; the
//! scorer name resolves against the *existing* scenario sets
//! (`artifact:<name>` → [`ArtifactScenario::builtin_v2`],
//! `text:<name>` → [`Scenario::builtin`]) and scoring reuses those
//! checks unchanged — this module adds no new judging of its own.
//!
//! Execution is over a caller-supplied provider factory. The rig is
//! designed for the deterministic fake provider (see
//! [`fake_suite_provider`]); the runner itself constructs no provider
//! and makes no network calls, and the report carries the caller's
//! `provider_label` so a report can never silently claim to be
//! fake-rig output when it was not. Wiring a CLI command that only
//! ever builds the fake factory is a follow-up (see
//! `docs/BENCHMARKS.md`).
//!
//! Each `(task, seed)` runs one agent turn in a fresh temp workspace
//! seeded from the task's [`WorktreeSeed`], with a
//! [`crate::trace::TraceRecorder`] attached so every run also yields
//! Phase-1.2 trace records. The same seed + same factory behaviour
//! reproduces the same scores and the same confidence intervals:
//! the report JSON contains no wall-times, timestamps or temp paths
//! (trace latencies are the only run-varying numbers, inside the
//! per-observation `traces`).
//!
//! Statistics (per task, over its per-seed scores in `[0, 1]`):
//! - `pass_rate` = fraction of seeds whose run passed outright
//!   (all scorer checks passed), `mean_score` = mean check fraction.
//! - 95% CI on `mean_score` via percentile bootstrap: `B` resamples
//!   (default 1000, floor 200) with replacement from the per-seed
//!   scores, re-meaned, 2.5%/97.5% percentiles with linear
//!   interpolation. Resampling uses a local SplitMix64 PRNG seeded
//!   from `SuiteOpts::bootstrap_seed` (xored with the task index),
//!   so identical inputs give identical CIs — no `rand` dependency.
//! - `seed_stddev_pp` = population standard deviation of the
//!   per-seed scores, in percentage points. With a deterministic
//!   fake this is honestly 0; it only becomes informative once a
//!   seed-varying provider (live model, later follow-up) feeds the
//!   factory.
//! - Degenerate cases stay honest instead of dividing by zero: an
//!   empty suite (or a task with no seeds) reports 0 tasks / 0.0
//!   rates with CI `[0, 0]`; a single observation reports CI
//!   `[x, x]` (no variance estimable from n=1).

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::{Provider, fake::FakeProvider};
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{ContentPart, Message};
use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use crate::scenario::{
    ArtifactScenario, FixtureFile, Scenario, Split as ScenarioSplit, TraceInfo, safe_join,
};
use crate::trace::{TraceRecorder, TurnTraceRecord};

/// How a task's fresh workspace is seeded before its turn.
#[derive(Debug, Clone, PartialEq)]
pub enum WorktreeSeed {
    /// Empty workspace.
    Empty,
    /// Fixture files written into the workspace before the turn
    /// (the same files the artifact bench seeds for a scenario).
    Fixtures(Vec<FixtureFile>),
}

impl WorktreeSeed {
    /// Stable wire label (`empty` / `fixtures`).
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            WorktreeSeed::Empty => "empty",
            WorktreeSeed::Fixtures(_) => "fixtures",
        }
    }
}

/// One suite task: prompt + workspace seed + scorer name.
#[derive(Debug, Clone)]
pub struct SuiteTask {
    /// Stable task id (also the report key).
    pub id: String,
    /// User prompt handed to the agent for its single turn.
    pub prompt: String,
    /// Workspace seeding for every seed run of this task.
    pub seed: WorktreeSeed,
    /// Scorer name: `artifact:<scenario>` reuses that
    /// [`ArtifactScenario`]'s checks; `text:<scenario>` reuses that
    /// [`Scenario`]'s score. Unknown names score 0 with an explicit
    /// `unknown_scorer:` note — never a silent pass.
    pub scorer: String,
}

impl SuiteTask {
    /// Build a task from an existing artifact scenario: same prompt
    /// and fixtures, scorer `artifact:<scenario name>`.
    #[must_use]
    pub fn from_artifact_scenario(scenario: &ArtifactScenario) -> Self {
        let seed = if scenario.fixtures.is_empty() {
            WorktreeSeed::Empty
        } else {
            WorktreeSeed::Fixtures(scenario.fixtures.clone())
        };
        Self {
            id: scenario.name.clone(),
            prompt: scenario.prompt.clone(),
            seed,
            scorer: format!("artifact:{}", scenario.name),
        }
    }

    /// Build a task from an existing text scenario (empty seed,
    /// scorer `text:<scenario name>`).
    #[must_use]
    pub fn from_text_scenario(scenario: &Scenario) -> Self {
        Self {
            id: scenario.name.clone(),
            prompt: scenario.prompt.clone(),
            seed: WorktreeSeed::Empty,
            scorer: format!("text:{}", scenario.name),
        }
    }

    /// The built-in light suite: the 5 train artifact scenarios plus
    /// the built-in text scenario. Held-out artifact scenarios are
    /// deliberately excluded (train-only default, rig v2 convention);
    /// construct those tasks explicitly via
    /// [`SuiteTask::from_artifact_scenario`] when wanted.
    #[must_use]
    pub fn builtin_suite() -> Vec<Self> {
        let mut tasks: Vec<Self> = ArtifactScenario::builtin_v2()
            .iter()
            .filter(|s| s.split == ScenarioSplit::Train)
            .map(Self::from_artifact_scenario)
            .collect();
        tasks.extend(Scenario::builtin().iter().map(Self::from_text_scenario));
        tasks
    }
}

/// Options for [`run_suite`].
#[derive(Debug, Clone)]
pub struct SuiteOpts {
    /// Seed labels run per task, in order. May be empty (honest
    /// zero-observation report). The factory receives the seed; the
    /// deterministic fake ignores it.
    pub seeds: Vec<u64>,
    /// Bootstrap resamples per CI. Floored at 200 internally.
    pub bootstrap_resamples: usize,
    /// Bootstrap PRNG seed (task CIs xor in their task index).
    pub bootstrap_seed: u64,
    /// Honest provider label stamped into the report (`fake` for the
    /// fake rig; the runner cannot verify what the factory built).
    pub provider_label: String,
}

impl Default for SuiteOpts {
    fn default() -> Self {
        Self {
            seeds: vec![1, 2, 3],
            bootstrap_resamples: 1000,
            bootstrap_seed: 42,
            provider_label: "fake".to_owned(),
        }
    }
}

impl SuiteOpts {
    /// Effective bootstrap resamples (documented floor of 200).
    #[must_use]
    pub fn effective_resamples(&self) -> usize {
        self.bootstrap_resamples.max(200)
    }
}

/// Outcome of one `(task, seed)` run.
#[derive(Debug, Clone)]
pub struct SeedObservation {
    /// Seed label from [`SuiteOpts::seeds`].
    pub seed: u64,
    /// Scorer output in `[0, 1]` (check fraction / scenario score;
    /// 0 on infra failure or unknown scorer).
    pub score: f64,
    /// Passed = scorer passed outright (all checks) with no infra
    /// failure.
    pub passed: bool,
    /// Phase-1.2 trace records for this run's turn (possibly empty
    /// when the turn never dispatched a model step).
    pub traces: Vec<TurnTraceRecord>,
    /// Infra/scorer disclosure for this run (`None` on a clean run).
    pub note: Option<String>,
}

/// Per-task aggregate over seeds.
#[derive(Debug, Clone)]
pub struct TaskReport {
    /// Task id.
    pub id: String,
    /// Scorer name as configured.
    pub scorer: String,
    /// Workspace seed kind label.
    pub seed_kind: String,
    /// One observation per configured seed (in seed order).
    pub observations: Vec<SeedObservation>,
    /// Seeds passed outright.
    pub passed_count: usize,
    /// `passed_count / seeds` (0.0 when no seeds).
    pub pass_rate: f64,
    /// Mean per-seed score (0.0 when no seeds).
    pub mean_score: f64,
    /// Bootstrap 95% CI lower bound on `mean_score`.
    pub ci95_low: f64,
    /// Bootstrap 95% CI upper bound on `mean_score`.
    pub ci95_high: f64,
    /// Population SD of per-seed scores × 100 (percentage points).
    pub seed_stddev_pp: f64,
    /// Deduped, sorted per-seed notes (infra failures, unknown
    /// scorer). Empty when every run was clean.
    pub notes: Vec<String>,
}

/// Whole-suite report. Serializes via [`SuiteReport::to_json`].
#[derive(Debug, Clone)]
pub struct SuiteReport {
    /// Provider label from opts (honesty stamp, see module docs).
    pub provider_label: String,
    /// Seed labels that were run.
    pub seeds: Vec<u64>,
    /// Effective bootstrap resamples used.
    pub bootstrap_resamples: usize,
    /// Bootstrap PRNG seed used.
    pub bootstrap_seed: u64,
    /// Per-task reports in task order.
    pub tasks: Vec<TaskReport>,
    /// `tasks.len()` (0 for an empty suite).
    pub task_count: usize,
    /// Total `(task, seed)` observations.
    pub observation_count: usize,
    /// Passed fraction over all observations (0.0 when none).
    pub overall_pass_rate: f64,
    /// Mean score over all observations (0.0 when none).
    pub overall_mean_score: f64,
    /// Bootstrap 95% CI lower bound on `overall_mean_score`.
    pub overall_ci95_low: f64,
    /// Bootstrap 95% CI upper bound on `overall_mean_score`.
    pub overall_ci95_high: f64,
}

impl SuiteReport {
    /// JSON view for CI (stable keys; no wall-times or temp paths —
    /// see module docs for what varies between identical runs).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let tasks: Vec<serde_json::Value> = self
            .tasks
            .iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id,
                    "scorer": t.scorer,
                    "seed_kind": t.seed_kind,
                    "seeds": t.observations.len(),
                    "passed_count": t.passed_count,
                    "pass_rate": t.pass_rate,
                    "mean_score": t.mean_score,
                    "ci95": [t.ci95_low, t.ci95_high],
                    "seed_stddev_pp": t.seed_stddev_pp,
                    "notes": t.notes,
                    "observations": t.observations.iter().map(|o| {
                        serde_json::json!({
                            "seed": o.seed,
                            "score": o.score,
                            "passed": o.passed,
                            "note": o.note,
                            "traces": o.traces.iter().map(|tr| {
                                serde_json::to_value(tr).unwrap_or(serde_json::Value::Null)
                            }).collect::<Vec<_>>(),
                        })
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        serde_json::json!({
            "rig": "suite-light-v1",
            "provider_mode": self.provider_label,
            "seeds": self.seeds,
            "bootstrap": {
                "resamples": self.bootstrap_resamples,
                "seed": self.bootstrap_seed,
            },
            "task_count": self.task_count,
            "observation_count": self.observation_count,
            "overall": {
                "pass_rate": self.overall_pass_rate,
                "mean_score": self.overall_mean_score,
                "ci95": [self.overall_ci95_low, self.overall_ci95_high],
            },
            "tasks": tasks,
        })
    }

    /// Compact JSON string of [`SuiteReport::to_json`].
    #[must_use]
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&self.to_json()).expect("report json is plain data")
    }
}

/// SplitMix64 PRNG (local, deterministic; avoids a `rand` dependency
/// for the bootstrap — see module docs).
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % u64::try_from(n).unwrap_or(1)) as usize
    }
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = q * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        return sorted[lo];
    }
    let frac = pos - lo as f64;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

/// Percentile-bootstrap 95% CI on the mean of `observations`.
///
/// `resamples` is floored at 200. Deterministic for a given
/// `(observations, resamples, seed)` triple. Empty input → `[0, 0]`;
/// a single observation → `[x, x]` (both honest degenerate cases,
/// documented in the module docs).
#[must_use]
pub fn bootstrap_ci(observations: &[f64], resamples: usize, seed: u64) -> (f64, f64) {
    if observations.is_empty() {
        return (0.0, 0.0);
    }
    if observations.len() == 1 {
        let x = observations[0];
        return (x, x);
    }
    let n = observations.len();
    let mut rng = SplitMix64(seed);
    let mut means = Vec::with_capacity(resamples.max(200));
    for _ in 0..resamples.max(200) {
        let mut sum = 0.0f64;
        for _ in 0..n {
            sum += observations[rng.below(n)];
        }
        means.push(sum / n as f64);
    }
    means.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    (percentile(&means, 0.025), percentile(&means, 0.975))
}

fn mean_score(scores: &[f64]) -> f64 {
    if scores.is_empty() {
        0.0
    } else {
        scores.iter().sum::<f64>() / scores.len() as f64
    }
}

/// Population standard deviation in percentage points (0 for n < 2
/// distinct values; 0.0 for an empty slice).
fn stddev_pp(scores: &[f64]) -> f64 {
    if scores.is_empty() {
        return 0.0;
    }
    let mean = mean_score(scores);
    let var = scores.iter().map(|s| (s - mean) * (s - mean)).sum::<f64>() / scores.len() as f64;
    var.sqrt() * 100.0
}

/// Scorer resolved once per task against the built-in scenario sets.
enum ResolvedScorer {
    Artifact(ArtifactScenario),
    Text(Scenario),
    Unknown,
}

fn resolve_scorer(name: &str) -> ResolvedScorer {
    if let Some(want) = name.strip_prefix("artifact:")
        && let Some(s) = ArtifactScenario::builtin_v2()
            .into_iter()
            .find(|s| s.name == want)
    {
        return ResolvedScorer::Artifact(s);
    }
    if let Some(want) = name.strip_prefix("text:")
        && let Some(s) = Scenario::builtin().into_iter().find(|s| s.name == want)
    {
        return ResolvedScorer::Text(s);
    }
    ResolvedScorer::Unknown
}

/// Deterministic fake provider factory for [`run_suite`]: the
/// artifact scenario's scripted fake when the scorer resolves to a
/// scripted scenario, else a text fake answering `ready`. The seed
/// is deliberately ignored — the fake rig is seed-invariant, so
/// pass rates are 0/1 and CIs degenerate; seed-varying factories
/// (tests, future live runs) are the caller's to supply.
#[must_use]
pub fn fake_suite_provider(task: &SuiteTask, _seed: u64) -> Arc<dyn Provider> {
    if let ResolvedScorer::Artifact(scenario) = resolve_scorer(&task.scorer)
        && let Some(script) = &scenario.fake_script
    {
        let mut fake = FakeProvider::text_only(script.text.clone());
        fake.tool_calls = script
            .tool_calls
            .iter()
            .map(|c| primecortex_provider::ToolCallRequest {
                id: format!("suite-{}", c.name),
                name: c.name.clone(),
                arguments: c.arguments.clone(),
            })
            .collect();
        return Arc::new(fake);
    }
    Arc::new(FakeProvider::text_only("ready"))
}

static SUITE_SEQ: AtomicU64 = AtomicU64::new(0);

fn sanitize_tag(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn make_suite_workspace(task: &SuiteTask, seed: u64) -> Result<PathBuf, String> {
    let seq = SUITE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "pc-eval-suite-{}-{seq}-{}-{seed}",
        std::process::id(),
        sanitize_tag(&task.id)
    ));
    std::fs::create_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;
    if let WorktreeSeed::Fixtures(fixtures) = &task.seed {
        for fixture in fixtures {
            let Some(path) = safe_join(&root, &fixture.path) else {
                let _ = std::fs::remove_dir_all(&root);
                return Err(format!("fixture {} escapes workspace", fixture.path));
            };
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::write(&path, &fixture.content) {
                let _ = std::fs::remove_dir_all(&root);
                return Err(format!("write {}: {e}", fixture.path));
            }
        }
    }
    Ok(root.canonicalize().unwrap_or(root))
}

fn trace_info_from(
    history: &[Message],
    tools_run: &[String],
    loop_guard_stopped: bool,
    loop_threshold: usize,
) -> TraceInfo {
    let tool_error_seen = history.iter().any(|m| {
        m.content
            .iter()
            .any(|p| matches!(p, ContentPart::ToolResult { is_error: true, .. }))
    });
    TraceInfo {
        tools_run: tools_run.to_vec(),
        tool_error_seen,
        loop_threshold,
        loop_guard_stopped,
    }
}

async fn run_one_seed<F>(
    task: &SuiteTask,
    resolved: &ResolvedScorer,
    seed: u64,
    tools: &Arc<ToolRegistry>,
    cfg: &AgentConfig,
    make_provider: &F,
) -> SeedObservation
where
    F: Fn(&SuiteTask, u64) -> Arc<dyn Provider>,
{
    if matches!(resolved, ResolvedScorer::Unknown) {
        return SeedObservation {
            seed,
            score: 0.0,
            passed: false,
            traces: Vec::new(),
            note: Some(format!("unknown_scorer:{}", task.scorer)),
        };
    }
    let root = match make_suite_workspace(task, seed) {
        Ok(root) => root,
        Err(e) => {
            return SeedObservation {
                seed,
                score: 0.0,
                passed: false,
                traces: Vec::new(),
                note: Some(format!("infra: {e}")),
            };
        }
    };
    let provider = make_provider(task, seed);
    let session_id = format!("suite-{}-seed{seed}", sanitize_tag(&task.id));
    let recorder = Arc::new(TraceRecorder::new(
        session_id.clone(),
        0,
        provider.default_model().to_owned(),
    ));
    // Checkpoint snapshots disabled inside rig workspaces (same rig
    // isolation as the artifact bench: they would pollute the state
    // under test).
    let mut run_cfg = cfg.clone();
    run_cfg.checkpoints = false;
    let agent = Agent::new(provider, Arc::clone(tools), run_cfg).with_observer(recorder.clone());
    let ctx = ToolContext {
        cwd: root.to_string_lossy().into_owned(),
        session_id,
    };
    let mut history: Vec<Message> = Vec::new();
    let outcome = agent
        .run_turn(&mut history, task.prompt.clone(), &ctx)
        .await;
    let traces = recorder.finish();

    let (score, passed, note) = match (&outcome, resolved) {
        (Ok(out), ResolvedScorer::Artifact(scenario)) => {
            let trace = trace_info_from(
                &history,
                &out.tools_run,
                out.loop_guard_stopped,
                cfg.guardrails.max_repeats,
            );
            let results = scenario.evaluate(&root, &trace);
            let total = results.len();
            let hits = results.iter().filter(|r| r.passed).count();
            let score = if total == 0 {
                0.0
            } else {
                hits as f64 / total as f64
            };
            (score, total > 0 && hits == total, None)
        }
        (Ok(out), ResolvedScorer::Text(scenario)) => {
            let score = f64::from(scenario.score(&history, &out.text, &out.tools_run));
            (score, score >= 1.0, None)
        }
        (Err(e), _) => (0.0, false, Some(format!("turn error: {e}"))),
        (Ok(_), ResolvedScorer::Unknown) => unreachable!("unknown scorer handled above"),
    };
    let _ = std::fs::remove_dir_all(&root);
    SeedObservation {
        seed,
        score,
        passed,
        traces,
        note,
    }
}

/// Run a suite: every task × every seed, one fresh workspace and one
/// traced turn per run, then aggregate pass rates, mean scores,
/// bootstrap CIs and seed variance (see module docs).
///
/// `make_provider` is called once per `(task, seed)`; supply
/// [`fake_suite_provider`] for the fake rig. This function itself
/// performs no network access and constructs no live provider.
pub async fn run_suite<F>(
    tasks: &[SuiteTask],
    opts: &SuiteOpts,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    make_provider: F,
) -> SuiteReport
where
    F: Fn(&SuiteTask, u64) -> Arc<dyn Provider>,
{
    let resamples = opts.effective_resamples();
    let mut task_reports = Vec::with_capacity(tasks.len());
    let mut all_scores: Vec<f64> = Vec::new();
    let mut all_passed = 0usize;
    for (index, task) in tasks.iter().enumerate() {
        let resolved = resolve_scorer(&task.scorer);
        let mut observations = Vec::with_capacity(opts.seeds.len());
        for seed in &opts.seeds {
            observations
                .push(run_one_seed(task, &resolved, *seed, &tools, &cfg, &make_provider).await);
        }
        let scores: Vec<f64> = observations.iter().map(|o| o.score).collect();
        let passed_count = observations.iter().filter(|o| o.passed).count();
        all_scores.extend(scores.iter().copied());
        all_passed += passed_count;
        let (ci_low, ci_high) =
            bootstrap_ci(&scores, resamples, opts.bootstrap_seed ^ (index as u64));
        let mut notes: Vec<String> = observations.iter().filter_map(|o| o.note.clone()).collect();
        notes.sort();
        notes.dedup();
        task_reports.push(TaskReport {
            id: task.id.clone(),
            scorer: task.scorer.clone(),
            seed_kind: task.seed.as_str().to_owned(),
            observations,
            passed_count,
            pass_rate: if scores.is_empty() {
                0.0
            } else {
                passed_count as f64 / scores.len() as f64
            },
            mean_score: mean_score(&scores),
            ci95_low: ci_low,
            ci95_high: ci_high,
            seed_stddev_pp: stddev_pp(&scores),
            notes,
        });
    }
    let observation_count = all_scores.len();
    let (overall_low, overall_high) = bootstrap_ci(&all_scores, resamples, opts.bootstrap_seed);
    SuiteReport {
        provider_label: opts.provider_label.clone(),
        seeds: opts.seeds.clone(),
        bootstrap_resamples: resamples,
        bootstrap_seed: opts.bootstrap_seed,
        task_count: task_reports.len(),
        observation_count,
        overall_pass_rate: if observation_count == 0 {
            0.0
        } else {
            all_passed as f64 / observation_count as f64
        },
        overall_mean_score: mean_score(&all_scores),
        overall_ci95_low: overall_low,
        overall_ci95_high: overall_high,
        tasks: task_reports,
    }
}
