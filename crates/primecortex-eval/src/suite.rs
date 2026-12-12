//! Reproducible eval suite runner (Opus masterplan Phase 1.1, light).
//!
//! A [`SuiteTask`] is `(id, prompt, worktree seed, scorer name)`; the
//! scorer name resolves against the *existing* scenario sets
//! (`artifact:<name>` → [`ArtifactScenario::builtin_v2`],
//! `text:<name>` → [`Scenario::builtin`],
//! `taskbank:<instance>` / `taskbank:<family>:<instance>` →
//! [`crate::taskbank::builtin_taskbank`] with its family scorer,
//! G2 of `docs/PROOF-DESIGN.md`) and scoring reuses those
//! checks unchanged — this module adds no new judging of its own.
//!
//! The paired proof pilot ([`run_pilot_paired`]) reuses the same
//! resolver/scoring per run, additionally randomizing arm order per
//! `(task, seed)`, giving every `(arm, task, seed)` a fresh data
//! directory (lesson store + session/injection-log store) and a
//! fresh workspace, and aggregating paired arm-vs-off deltas with
//! the same bootstrap plus the §7 leading indicator. It also
//! constructs no provider: the factory is the caller's (fake in
//! tests; a live factory is a follow-up CLI flag, not this module).
//!
//! Screening ([`screen_tasks`], Opus R4 Phase 1 Q2/Q5) reuses the
//! pilot runner unchanged per task: the `off` arm runs with the
//! lesson store disabled, the oracle arm runs as pilot `frozen`
//! with the family's hand-written correct convention
//! ([`crate::taskbank::oracle_lesson`]) seeded read-only into a
//! fresh store — the same injection pipeline as any learned
//! lesson, no shortcut past the scorer. Screening runs must be
//! re-evaluated on fresh seeds for measurement (selection on the
//! same seeds biases toward regression to the mean).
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

use primecortex_core::{Agent, AgentConfig, SessionStore};
use primecortex_memory::MemoryStore;
use primecortex_memory::lessons::{Lesson, LessonStoreMode};
use primecortex_provider::{Provider, Usage, fake::FakeProvider};
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{ContentPart, Message};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Instant;

use crate::scenario::{
    ArtifactScenario, FixtureFile, Scenario, Split as ScenarioSplit, TraceInfo, safe_join,
};
use crate::taskbank::{TaskBankTask, oracle_lesson, score_task, taskbank_task_for_scorer};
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
    /// [`Scenario`]'s score; `taskbank:<instance>` or
    /// `taskbank:<family>:<instance>` runs the task-bank family
    /// scorer (see `crate::taskbank::taskbank_task_for_scorer`).
    /// Unknown names score 0 with an explicit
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
    TaskBank(TaskBankTask),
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
    // G2: `taskbank:<instance>` / `taskbank:<family>:<instance>`
    // against the built-in task bank. Unknown ids (or a family
    // mismatch) fall through to the honest unknown-scorer zero.
    if let Some(task) = taskbank_task_for_scorer(name) {
        return ResolvedScorer::TaskBank(task);
    }
    ResolvedScorer::Unknown
}

/// `(score, passed, note)` for one finished turn, shared by
/// [`run_one_seed`] and the pilot runner so both resolve/score
/// identically. `turn_error` short-circuits to the honest zero;
/// a taskbank verdict always carries its reason as the note (the
/// mild counted-language evidence is the point of the scorer),
/// artifact/text verdicts stay note-free on a clean turn.
#[allow(clippy::too_many_arguments)]
fn score_turn(
    resolved: &ResolvedScorer,
    root: &std::path::Path,
    history: &[Message],
    text: &str,
    tools_run: &[String],
    loop_guard_stopped: bool,
    loop_threshold: usize,
    turn_error: Option<String>,
) -> (f64, bool, Option<String>) {
    if let Some(e) = turn_error {
        return (0.0, false, Some(format!("turn error: {e}")));
    }
    match resolved {
        ResolvedScorer::Artifact(scenario) => {
            let trace = trace_info_from(history, tools_run, loop_guard_stopped, loop_threshold);
            let results = scenario.evaluate(root, &trace);
            let total = results.len();
            let hits = results.iter().filter(|r| r.passed).count();
            let score = if total == 0 {
                0.0
            } else {
                hits as f64 / total as f64
            };
            (score, total > 0 && hits == total, None)
        }
        ResolvedScorer::Text(scenario) => {
            let score = f64::from(scenario.score(history, text, tools_run));
            (score, score >= 1.0, None)
        }
        ResolvedScorer::TaskBank(task) => {
            let verdict = score_task(task, root);
            (
                f64::from(verdict.passed),
                verdict.passed,
                Some(format!("taskbank: {}", verdict.reason)),
            )
        }
        ResolvedScorer::Unknown => unreachable!("unknown scorer handled by caller"),
    }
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

    let (score, passed, note) = match &outcome {
        Ok(out) => score_turn(
            resolved,
            &root,
            &history,
            &out.text,
            &out.tools_run,
            out.loop_guard_stopped,
            cfg.guardrails.max_repeats,
            None,
        ),
        Err(e) => score_turn(
            resolved,
            &root,
            &history,
            "",
            &[],
            false,
            cfg.guardrails.max_repeats,
            Some(e.to_string()),
        ),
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

// ---------------------------------------------------------------------------
// Paired pilot runner (G2 follow-through, PROOF-DESIGN §1/§2/§4/§7).
// Library only: the provider factory is the caller's, so tests run
// fake/local and no live call can originate here.
// ---------------------------------------------------------------------------

/// One arm of the paired pilot (§2 of `docs/PROOF-DESIGN.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PilotArm {
    /// Lesson store disabled (empty-store baseline).
    Off,
    /// Frozen foreign lessons, length-matched in intent. Since
    /// pc24 the supplied lessons are seeded as **forced**
    /// ([`token_matched_placebo_lessons`]: count/text matched to
    /// the frozen pool, `force = true`), so they really inject —
    /// the scope gate and probation gate no longer filter them
    /// out (budget, stale-scope check and trigger filter still do;
    /// see `primecortex_memory::lessons` module docs "Force").
    /// Honest placeholder when the caller supplies no foreign
    /// lessons: byte-identical to `off` (mode `Off`, empty store)
    /// but logged as its own arm;
    /// [`PilotReport::placebo_placeholder`] says so. The store API
    /// has no "foreign family" selector (lessons carry
    /// scope/trigger, no family), so foreign content must arrive
    /// pre-selected in [`PilotOpts::placebo_lessons`].
    Placebo,
    /// Store written only from the injected train-phase lessons
    /// ([`PilotOpts::frozen_lessons`]), then read-only frozen.
    Frozen,
}

impl PilotArm {
    /// All three pilot arms, in canonical (pre-shuffle) order.
    #[must_use]
    pub fn all() -> [Self; 3] {
        [Self::Off, Self::Placebo, Self::Frozen]
    }

    /// Stable wire label (`off` / `placebo` / `frozen`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Placebo => "placebo",
            Self::Frozen => "frozen",
        }
    }

    /// Parse a wire label.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Self::all().into_iter().find(|a| a.as_str() == s)
    }

    /// Lesson-store mode this arm runs with, given whether foreign
    /// lessons were supplied for the placebo arm. `Frozen` is always
    /// read-only; `Placebo` is read-only only with supplied lessons
    /// (otherwise the documented byte-identical-off placeholder).
    #[must_use]
    pub fn lesson_store_mode(self, placebo_lessons_supplied: bool) -> LessonStoreMode {
        match self {
            Self::Off => LessonStoreMode::Off,
            Self::Frozen => LessonStoreMode::ReadOnly,
            Self::Placebo => {
                if placebo_lessons_supplied {
                    LessonStoreMode::ReadOnly
                } else {
                    LessonStoreMode::Off
                }
            }
        }
    }
}

/// Options for [`run_pilot_paired`].
#[derive(Debug, Clone)]
pub struct PilotOpts {
    /// Arms to run per `(task, seed)` (deduplicated, first-seen
    /// order kept before the per-pair shuffle). Empty = no runs.
    pub arms: Vec<PilotArm>,
    /// Seed labels run per task, in order. May be empty (honest
    /// zero-record report).
    pub seeds: Vec<u64>,
    /// Master seed for the per-`(task, seed)` arm-order shuffle
    /// (see [`pilot_arm_order`]); recorded in the report so the
    /// execution order is reproducible offline.
    pub order_seed: u64,
    /// Bootstrap resamples per paired-delta CI. Floored at 200.
    pub bootstrap_resamples: usize,
    /// Bootstrap PRNG seed (deltas xor in their arm discriminant).
    pub bootstrap_seed: u64,
    /// Honest provider label stamped into the report (`fake` for a
    /// fake factory; the runner cannot verify what it built).
    pub provider_label: String,
    /// Train-phase lessons written into each frozen run's fresh
    /// store before its turn (mode read-only; upserts that the
    /// store refuses — e.g. unverified provenance — are recorded
    /// in the run's note, never silently dropped). Empty = frozen
    /// runs against an empty (but still read-only) store.
    pub frozen_lessons: Vec<Lesson>,
    /// Foreign-family lessons for the placebo arm, pre-selected by
    /// the caller (see [`PilotArm::Placebo`]). Empty = placeholder
    /// placebo, byte-identical to `off` and flagged as such.
    /// Supplied lessons are cloned through
    /// [`token_matched_placebo_lessons`] at seeding time (count and
    /// text length matched to [`Self::frozen_lessons`], `force`
    /// set) — the caller's copies are never mutated.
    pub placebo_lessons: Vec<Lesson>,
}

impl Default for PilotOpts {
    fn default() -> Self {
        Self {
            arms: PilotArm::all().to_vec(),
            seeds: vec![1, 2, 3],
            order_seed: 42,
            bootstrap_resamples: 1000,
            bootstrap_seed: 42,
            provider_label: "fake".to_owned(),
            frozen_lessons: Vec::new(),
            placebo_lessons: Vec::new(),
        }
    }
}

impl PilotOpts {
    /// Effective bootstrap resamples (documented floor of 200).
    #[must_use]
    pub fn effective_resamples(&self) -> usize {
        self.bootstrap_resamples.max(200)
    }

    /// Whether the placebo arm is the byte-identical-off placeholder
    /// (no foreign lessons supplied and the arm was requested).
    #[must_use]
    pub fn placebo_is_placeholder(&self) -> bool {
        self.arms.contains(&PilotArm::Placebo) && self.placebo_lessons.is_empty()
    }
}

/// Build the forced, token-matched placebo set (pc24, Opus R4 Q4:
/// "force-inject foreign lessons, bypassing the scope gate, with a
/// token count matched to frozen").
///
/// Documented heuristic — order-of-magnitude matching, not exact
/// per-task equality:
///
/// - every returned lesson is a clone with `force = true` (the
///   caller's lessons are never mutated);
/// - **count:** at most as many lessons as the frozen pool
///   (`min(placebo.len(), frozen.len())`); a smaller placebo pool
///   stays smaller (lessons are never invented);
/// - **length:** total frozen text chars divided by that count is
///   the per-lesson cap; each selected placebo text longer than
///   the cap is truncated (on a char boundary) to the cap. Texts
///   at or below the cap keep their raw text — no filler padding,
///   so a short placebo pool can undershoot the frozen total;
/// - the frozen reference is the **pooled** frozen set handed to
///   the pilot (all selected families), not a per-task
///   scope-eligible subset — the runner has no per-task lesson
///   split, so "matched" means same order of magnitude overall;
/// - with no frozen lessons (or a zero-char frozen pool) the raw
///   placebo texts pass through unchanged (still forced).
///
/// Matching is by characters, not tokenizer tokens — the store's
/// own budgets are char-based, so this is the unit that binds.
#[must_use]
pub fn token_matched_placebo_lessons(placebo: &[Lesson], frozen: &[Lesson]) -> Vec<Lesson> {
    let mut out: Vec<Lesson> = placebo
        .iter()
        .cloned()
        .map(|mut l| {
            l.force = true;
            l
        })
        .collect();
    if frozen.is_empty() || out.is_empty() {
        return out;
    }
    let frozen_chars: usize = frozen.iter().map(|l| l.text.chars().count()).sum();
    let target_count = out.len().min(frozen.len());
    if target_count == 0 || frozen_chars == 0 {
        return out;
    }
    let per_lesson_cap = (frozen_chars / target_count).max(1);
    out.truncate(target_count);
    for lesson in &mut out {
        if lesson.text.chars().count() > per_lesson_cap {
            lesson.text = lesson.text.chars().take(per_lesson_cap).collect();
        }
    }
    out
}

/// One `(arm, task, seed)` pilot run, in execution order.
#[derive(Debug, Clone)]
pub struct PilotRecord {
    /// Task id.
    pub task: String,
    /// Arm that ran.
    pub arm: PilotArm,
    /// Seed label.
    pub seed: u64,
    /// Scorer passed outright.
    pub passed: bool,
    /// Scorer output in `[0, 1]` (0 on infra/unknown-scorer).
    pub score: f64,
    /// Model steps in the turn trace (0 when no turn ran).
    pub steps: usize,
    /// Summed provider-reported prompt tokens, primarily from the
    /// turn outcome's usage accounting (trace sums only on the
    /// Err-path fallback); `None` when the provider reported none
    /// on any step (never estimated).
    pub prompt_tokens: Option<u64>,
    /// Summed provider-reported completion tokens; `None` likewise.
    pub completion_tokens: Option<u64>,
    /// Provider-reported cache tokens (outcome cache read + creation
    /// when reported; trace cache-read sums only on the Err-path
    /// fallback); `None` when no step reported cache usage (honest
    /// absent, not 0).
    pub cache_tokens: Option<u64>,
    /// Harness wall time of the agent turn, milliseconds.
    pub wall_ms: u64,
    /// Turn config hash from the trace; `""` with an explanatory
    /// note when no trace record carried one.
    pub config_hash: String,
    /// Distinct lesson ids considered at injection time for this
    /// session (injection-log rows `kind = lesson`, included or
    /// excluded — shadow/stale/budget drops included, §7 facts).
    pub eligible_lessons: usize,
    /// Subset of `eligible_lessons` actually injected
    /// (`included = true` rows: eligible, non-stale, in-budget).
    pub included_lessons: usize,
    /// Global execution sequence number (0-based, report order).
    pub order_index: usize,
    /// Randomized arm order used for this `(task, seed)` pair.
    pub arm_order: Vec<PilotArm>,
    /// Disclosure for this run (`None` on a clean artifact/text run;
    /// taskbank verdict reasons, placeholder/config-hash/seed notes
    /// and infra failures appear here).
    pub note: Option<String>,
}

/// Paired arm-vs-off delta over complete `(task, seed)` pairs
/// (both arms ran the same pair), with the suite bootstrap CI.
#[derive(Debug, Clone)]
pub struct PairedDelta {
    /// Treatment arm (`frozen` / `placebo`).
    pub arm: PilotArm,
    /// Baseline arm (always `off` here).
    pub baseline: PilotArm,
    /// Complete pairs contributing.
    pub pairs: usize,
    /// Mean of per-pair `passed(arm) − passed(off)` in `[-1, 1]`.
    pub mean_delta: f64,
    /// Bootstrap 95% CI lower bound on `mean_delta`.
    pub ci95_low: f64,
    /// Bootstrap 95% CI upper bound on `mean_delta`.
    pub ci95_high: f64,
    /// Pairs where the two arms disagreed (discordant pairs).
    pub discordant_pairs: usize,
    /// Pass rate of `arm` over the contributing pairs.
    pub arm_pass_rate: f64,
    /// Pass rate of `off` over the contributing pairs.
    pub baseline_pass_rate: f64,
}

/// §7 leading indicator for one arm: share of the arm's sessions
/// with ≥1 lesson eligible + included + non-stale at injection
/// time (injection-log facts: an `included = true` lesson row).
#[derive(Debug, Clone)]
pub struct LeadingIndicator {
    /// Arm measured.
    pub arm: PilotArm,
    /// Sessions (records) of this arm.
    pub sessions: usize,
    /// Sessions with `included_lessons ≥ 1`.
    pub with_included: usize,
    /// `with_included / sessions` (0.0 when sessions is 0 — such
    /// arms are omitted from the report list instead).
    pub share: f64,
}

/// Whole-pilot report. Serializes via [`PilotReport::to_json`].
#[derive(Debug, Clone)]
pub struct PilotReport {
    /// Provider label from opts (honesty stamp).
    pub provider_label: String,
    /// Arms run (deduplicated), pre-shuffle.
    pub arms: Vec<PilotArm>,
    /// Seed labels run.
    pub seeds: Vec<u64>,
    /// Arm-order shuffle master seed used.
    pub order_seed: u64,
    /// Effective bootstrap resamples used.
    pub bootstrap_resamples: usize,
    /// Bootstrap PRNG seed used.
    pub bootstrap_seed: u64,
    /// One record per run, in execution (shuffled) order.
    pub records: Vec<PilotRecord>,
    /// Paired deltas vs `off`, one per non-off arm that ran with it
    /// (arm order preserved).
    pub deltas: Vec<PairedDelta>,
    /// Leading indicator per arm that produced ≥1 record.
    pub leading_indicators: Vec<LeadingIndicator>,
    /// True when placebo ran as the byte-identical-off placeholder
    /// (no foreign lessons supplied; see [`PilotArm::Placebo`]).
    pub placebo_placeholder: bool,
    /// Report-level disclosures (skipped deltas, placeholder).
    pub notes: Vec<String>,
}

impl PilotReport {
    /// Records of one arm, in execution order.
    #[must_use]
    pub fn records_for_arm(&self, arm: PilotArm) -> Vec<&PilotRecord> {
        self.records.iter().filter(|r| r.arm == arm).collect()
    }

    /// Paired delta for one treatment arm vs `off`, if computed.
    #[must_use]
    pub fn delta_for(&self, arm: PilotArm) -> Option<&PairedDelta> {
        self.deltas.iter().find(|d| d.arm == arm)
    }

    /// Leading indicator for one arm, if it produced records.
    #[must_use]
    pub fn leading_indicator_for(&self, arm: PilotArm) -> Option<&LeadingIndicator> {
        self.leading_indicators.iter().find(|l| l.arm == arm)
    }

    /// JSON view (stable keys; records carry wall times by design —
    /// a pilot report is a run artifact, not a reproducibility rig).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let arm_json = |a: &PilotArm| a.as_str();
        let force_eligible: usize = self
            .records
            .iter()
            .filter(|r| r.arm == PilotArm::Placebo)
            .map(|r| r.eligible_lessons)
            .sum();
        let force_included: usize = self
            .records
            .iter()
            .filter(|r| r.arm == PilotArm::Placebo)
            .map(|r| r.included_lessons)
            .sum();
        serde_json::json!({
            "rig": "pilot-paired-v1",
            "provider_mode": self.provider_label,
            "arms": self.arms.iter().map(arm_json).collect::<Vec<_>>(),
            "seeds": self.seeds,
            "order_seed": self.order_seed,
            "bootstrap": {
                "resamples": self.bootstrap_resamples,
                "seed": self.bootstrap_seed,
            },
            "placebo_placeholder": self.placebo_placeholder,
            "force_placebo": {
                "placeholder": self.placebo_placeholder,
                "eligible_lessons": force_eligible,
                "included_lessons": force_included,
            },
            "notes": self.notes,
            "records": self.records.iter().map(|r| {
                serde_json::json!({
                    "task": r.task,
                    "arm": r.arm.as_str(),
                    "seed": r.seed,
                    "passed": r.passed,
                    "score": r.score,
                    "steps": r.steps,
                    "tokens": {
                        "prompt": r.prompt_tokens,
                        "completion": r.completion_tokens,
                        "cache": r.cache_tokens,
                    },
                    "wall_ms": r.wall_ms,
                    "config_hash": r.config_hash,
                    "eligible_lessons": r.eligible_lessons,
                    "included_lessons": r.included_lessons,
                    "order_index": r.order_index,
                    "arm_order": r.arm_order.iter().map(arm_json).collect::<Vec<_>>(),
                    "note": r.note,
                })
            }).collect::<Vec<_>>(),
            "deltas": self.deltas.iter().map(|d| {
                serde_json::json!({
                    "arm": d.arm.as_str(),
                    "baseline": d.baseline.as_str(),
                    "pairs": d.pairs,
                    "mean_delta": d.mean_delta,
                    "ci95": [d.ci95_low, d.ci95_high],
                    "discordant_pairs": d.discordant_pairs,
                    "arm_pass_rate": d.arm_pass_rate,
                    "baseline_pass_rate": d.baseline_pass_rate,
                })
            }).collect::<Vec<_>>(),
            "leading_indicators": self.leading_indicators.iter().map(|l| {
                serde_json::json!({
                    "arm": l.arm.as_str(),
                    "sessions": l.sessions,
                    "with_included": l.with_included,
                    "share": l.share,
                })
            }).collect::<Vec<_>>(),
        })
    }
}

/// FNV-1a 64 (same local construction as the task bank; no `rand`).
fn fnv1a64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Randomized-but-reproducible arm order for one `(task, seed)`
/// pair: Fisher–Yates over a SplitMix64 stream seeded from
/// `(order_seed, task id, seed)`. Same inputs → same order, in any
/// process; the order is a permutation of `arms` (duplicates in
/// `arms` are preserved here — [`run_pilot_paired`] deduplicates
/// before calling).
#[must_use]
pub fn pilot_arm_order(
    arms: &[PilotArm],
    task_id: &str,
    seed: u64,
    order_seed: u64,
) -> Vec<PilotArm> {
    let mut order: Vec<PilotArm> = arms.to_vec();
    if order.len() < 2 {
        return order;
    }
    let mut rng =
        SplitMix64(order_seed ^ fnv1a64(task_id) ^ seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    for i in (1..order.len()).rev() {
        let j = rng.below(i + 1);
        order.swap(i, j);
    }
    order
}

fn dedupe_arms(arms: &[PilotArm]) -> Vec<PilotArm> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for arm in arms {
        if seen.insert(*arm) {
            out.push(*arm);
        }
    }
    out
}

static PILOT_SEQ: AtomicU64 = AtomicU64::new(0);

fn sum_token(traces: &[TurnTraceRecord], pick: fn(&TurnTraceRecord) -> Option<u64>) -> Option<u64> {
    let mut any = false;
    let mut total = 0u64;
    for trace in traces {
        if let Some(v) = pick(trace) {
            any = true;
            total = total.saturating_add(v);
        }
    }
    any.then_some(total)
}

/// Distinct lesson ids from this session's injection log:
/// `(eligible, included)` = all `kind = lesson` ids / those with
/// an `included = true` row. Errors degrade to `(0, 0)` plus the
/// caller's note — counts are never fabricated from the store.
fn injection_lesson_counts(store: &SessionStore, session_id: &str) -> (usize, usize) {
    let Ok(rows) = store.turn_injections(session_id) else {
        return (0, 0);
    };
    let mut eligible: BTreeSet<&str> = BTreeSet::new();
    let mut included: BTreeSet<&str> = BTreeSet::new();
    for row in rows.iter().filter(|r| r.kind == "lesson") {
        eligible.insert(row.item_id.as_str());
        if row.included {
            included.insert(row.item_id.as_str());
        }
    }
    (eligible.len(), included.len())
}

/// Seed `lessons` into a fresh store; per-lesson refusals become
/// notes (the run continues against whatever actually landed).
fn seed_lessons(
    store: &std::sync::Mutex<MemoryStore>,
    lessons: &[Lesson],
    arm_label: &str,
    notes: &mut Vec<String>,
) {
    let Ok(guard) = store.lock() else {
        notes.push(format!(
            "{arm_label} lesson seed skipped: store lock poisoned"
        ));
        return;
    };
    for lesson in lessons {
        if let Err(e) = guard.upsert_lesson(lesson) {
            notes.push(format!("{arm_label} lesson seed refused: {e}"));
        }
    }
}

/// One pilot run: fresh data dir + fresh workspace, arm-scoped
/// store mode/content, one traced turn, bank/artifact/text scoring
/// via [`score_turn`], token counts primarily from the turn
/// outcome's usage accounting (trace sums only as the Err-path
/// fallback), counts lifted from traces + injection log.
/// The data dir and workspace are removed afterwards (records are
/// the durable artifact); a setup failure is a noted zero record,
/// never a panic or a silent skip.
#[allow(clippy::too_many_arguments)]
async fn run_pilot_one<F>(
    task: &SuiteTask,
    arm: PilotArm,
    seed: u64,
    opts: &PilotOpts,
    tools: &Arc<ToolRegistry>,
    cfg: &AgentConfig,
    make_provider: &F,
    order_index: usize,
    arm_order: Vec<PilotArm>,
) -> PilotRecord
where
    F: Fn(&SuiteTask, PilotArm, u64) -> Arc<dyn Provider>,
{
    let mut notes: Vec<String> = Vec::new();
    let resolved = resolve_scorer(&task.scorer);
    let session_id = format!(
        "pilot-{}-{}-seed{seed}",
        sanitize_tag(&task.id),
        arm.as_str()
    );

    let seq = PILOT_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let data_dir = std::env::temp_dir().join(format!(
        "pc-eval-pilot-data-{}-{seq}-{}-{}-seed{seed}",
        std::process::id(),
        sanitize_tag(&task.id),
        arm.as_str()
    ));
    let setup = (|| -> Result<(Arc<std::sync::Mutex<MemoryStore>>, Arc<SessionStore>), String> {
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("create {}: {e}", data_dir.display()))?;
        let memory = MemoryStore::open(data_dir.join("memory.db"))
            .map_err(|e| format!("open memory store: {e}"))?;
        let sessions = SessionStore::open(data_dir.join("sessions.db"))
            .map_err(|e| format!("open session store: {e}"))?;
        Ok((Arc::new(std::sync::Mutex::new(memory)), Arc::new(sessions)))
    })();

    let (mut score, mut passed) = (0.0f64, false);
    let (mut traces, mut eligible, mut included) = (Vec::new(), 0usize, 0usize);
    let mut wall_ms = 0u64;
    // Provider usage from the completed turn outcome (the primary
    // token source below); `None` on the Err path, where no outcome
    // exists and the trace sums are the only evidence left.
    let mut outcome_usage: Option<Usage> = None;

    match setup {
        Err(e) => notes.push(format!("infra: {e}")),
        Ok((memory_store, session_store)) => {
            let placebo_supplied = !opts.placebo_lessons.is_empty();
            match arm {
                PilotArm::Frozen => {
                    seed_lessons(&memory_store, &opts.frozen_lessons, "frozen", &mut notes)
                }
                PilotArm::Placebo if placebo_supplied => {
                    // pc24: placebo lessons are seeded forced +
                    // token-matched to the frozen pool, so the
                    // scope/probation gates cannot silently turn
                    // this arm into a second `off` (the pre-pc24
                    // large-pilot failure: 0 foreign inclusions).
                    // Budget, stale-scope and trigger gates still
                    // apply in the agent (see lessons "Force").
                    let matched =
                        token_matched_placebo_lessons(&opts.placebo_lessons, &opts.frozen_lessons);
                    notes.push(format!(
                        "placebo force: seeded {} token-matched force lesson(s) \
                         (force=true; scope+probation bypassed, \
                         budget/stale/trigger still apply)",
                        matched.len()
                    ));
                    seed_lessons(&memory_store, &matched, "placebo", &mut notes)
                }
                _ => {}
            }
            if arm == PilotArm::Placebo && !placebo_supplied {
                notes.push(
                    "placebo placeholder: byte-identical to off (no foreign lessons supplied)"
                        .to_owned(),
                );
            }

            if matches!(resolved, ResolvedScorer::Unknown) {
                notes.push(format!("unknown_scorer:{}", task.scorer));
            } else if let Ok(root) = make_suite_workspace(task, seed) {
                let provider = make_provider(task, arm, seed);
                let recorder = Arc::new(TraceRecorder::new(
                    session_id.clone(),
                    0,
                    provider.default_model().to_owned(),
                ));
                let mut run_cfg = cfg.clone();
                run_cfg.checkpoints = false;
                run_cfg.lesson_store_mode = arm.lesson_store_mode(placebo_supplied);
                run_cfg.profile_store = Some(Arc::clone(&memory_store));
                run_cfg.reflections = Some(Arc::clone(&session_store));
                let agent = Agent::new(provider, Arc::clone(tools), run_cfg)
                    .with_observer(recorder.clone());
                let ctx = ToolContext {
                    cwd: root.to_string_lossy().into_owned(),
                    session_id: session_id.clone(),
                };
                let mut history: Vec<Message> = Vec::new();
                let started = Instant::now();
                let outcome = agent
                    .run_turn(&mut history, task.prompt.clone(), &ctx)
                    .await;
                wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                traces = recorder.finish();
                let (s, p, note) = match &outcome {
                    Ok(out) => {
                        outcome_usage = Some(out.usage);
                        score_turn(
                            &resolved,
                            &root,
                            &history,
                            &out.text,
                            &out.tools_run,
                            out.loop_guard_stopped,
                            cfg.guardrails.max_repeats,
                            None,
                        )
                    }
                    Err(e) => score_turn(
                        &resolved,
                        &root,
                        &history,
                        "",
                        &[],
                        false,
                        cfg.guardrails.max_repeats,
                        Some(e.to_string()),
                    ),
                };
                score = s;
                passed = p;
                if let Some(note) = note {
                    notes.push(note);
                }
                let _ = std::fs::remove_dir_all(&root);
            } else {
                notes.push("infra: workspace seed failed".to_owned());
            }
            (eligible, included) = injection_lesson_counts(&session_store, &session_id);
        }
    }
    let _ = std::fs::remove_dir_all(&data_dir);

    let config_hash = traces
        .iter()
        .map(|t| t.config_hash.clone())
        .find(|h| !h.is_empty())
        .unwrap_or_default();
    if config_hash.is_empty() && (!traces.is_empty() || notes.is_empty()) {
        notes.push("config_hash absent in trace".to_owned());
    }

    // Token sums come primarily from the turn outcome's usage
    // accounting: it stays complete even when the trace records
    // carry no token fields (the live-pilot `budget_used=0` bug —
    // the traces stayed empty while the provider reported usage
    // that the outcome captured). Trace sums are only the fallback
    // when no outcome usage exists (Err path, or a provider that
    // reported no usage at all — in which case the traces honestly
    // agree on `None`). Per side, a value is only claimed when the
    // provider actually reported that side: the outcome sum is
    // positive, or a trace step reported the side (a reported 0
    // still counts via the trace). A side never reported stays
    // honest `None` — never estimated, never zero-filled.
    let (prompt_tokens, completion_tokens, cache_tokens) = match outcome_usage {
        Some(usage) if usage.turns_reported > 0 => {
            let trace_prompt = sum_token(&traces, |t| t.input_tokens);
            let trace_completion = sum_token(&traces, |t| t.output_tokens);
            (
                (usage.prompt_tokens > 0 || trace_prompt.is_some()).then_some(usage.prompt_tokens),
                (usage.completion_tokens > 0 || trace_completion.is_some())
                    .then_some(usage.completion_tokens),
                (usage.cache_turns_reported > 0).then_some(
                    usage
                        .cache_read_input_tokens
                        .saturating_add(usage.cache_creation_input_tokens),
                ),
            )
        }
        _ => (
            sum_token(&traces, |t| t.input_tokens),
            sum_token(&traces, |t| t.output_tokens),
            sum_token(&traces, |t| t.cached_input_tokens),
        ),
    };

    PilotRecord {
        task: task.id.clone(),
        arm,
        seed,
        passed,
        score,
        steps: traces.len(),
        prompt_tokens,
        completion_tokens,
        cache_tokens,
        wall_ms,
        config_hash,
        eligible_lessons: eligible,
        included_lessons: included,
        order_index,
        arm_order,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
    }
}

fn paired_deltas(
    records: &[PilotRecord],
    arms: &[PilotArm],
    resamples: usize,
    bootstrap_seed: u64,
) -> (Vec<PairedDelta>, Vec<String>) {
    let mut notes = Vec::new();
    let mut deltas = Vec::new();
    if !arms.contains(&PilotArm::Off) {
        if arms.iter().any(|a| *a != PilotArm::Off) {
            notes.push("paired deltas skipped: off arm not run".to_owned());
        }
        return (deltas, notes);
    }
    let by_pair = |arm: PilotArm| -> BTreeMap<(String, u64), bool> {
        records
            .iter()
            .filter(|r| r.arm == arm)
            .map(|r| ((r.task.clone(), r.seed), r.passed))
            .collect()
    };
    let off = by_pair(PilotArm::Off);
    for arm in arms.iter().copied().filter(|a| *a != PilotArm::Off) {
        let treatment = by_pair(arm);
        let mut diffs: Vec<f64> = Vec::new();
        let mut arm_passed = 0usize;
        let mut base_passed = 0usize;
        let mut discordant = 0usize;
        for (key, arm_ok) in &treatment {
            let Some(off_ok) = off.get(key) else {
                continue;
            };
            let diff = f64::from(*arm_ok) - f64::from(*off_ok);
            if diff != 0.0 {
                discordant += 1;
            }
            arm_passed += usize::from(*arm_ok);
            base_passed += usize::from(*off_ok);
            diffs.push(diff);
        }
        let pairs = diffs.len();
        let discriminant = u64::from(arm as u8);
        let (lo, hi) = bootstrap_ci(&diffs, resamples, bootstrap_seed ^ (discriminant + 1));
        deltas.push(PairedDelta {
            arm,
            baseline: PilotArm::Off,
            pairs,
            mean_delta: mean_score(&diffs),
            ci95_low: lo,
            ci95_high: hi,
            discordant_pairs: discordant,
            arm_pass_rate: if pairs == 0 {
                0.0
            } else {
                arm_passed as f64 / pairs as f64
            },
            baseline_pass_rate: if pairs == 0 {
                0.0
            } else {
                base_passed as f64 / pairs as f64
            },
        });
    }
    (deltas, notes)
}

fn leading_indicators(records: &[PilotRecord], arms: &[PilotArm]) -> Vec<LeadingIndicator> {
    arms.iter()
        .filter_map(|arm| {
            let sessions = records.iter().filter(|r| r.arm == *arm).count();
            if sessions == 0 {
                return None;
            }
            let with_included = records
                .iter()
                .filter(|r| r.arm == *arm && r.included_lessons >= 1)
                .count();
            Some(LeadingIndicator {
                arm: *arm,
                sessions,
                with_included,
                share: with_included as f64 / sessions as f64,
            })
        })
        .collect()
}

/// Run the paired proof pilot: every task × every seed in every
/// arm, arms interleaved in a per-`(task, seed)` randomized (but
/// seeded, reproducible) order, each run isolated in a fresh data
/// directory and workspace (see module docs). Scoring goes through
/// the same resolver as [`run_suite`] — `taskbank:` names included.
///
/// Arms: `off` = lesson store disabled; `frozen` = the injected
/// train lessons ([`PilotOpts::frozen_lessons`]) pre-written into
/// the fresh store, mode read-only; `placebo` = the injected
/// foreign lessons ([`PilotOpts::placebo_lessons`]) read-only,
/// seeded forced + token-matched to the frozen pool (pc24,
/// [`token_matched_placebo_lessons`]) so they really inject
/// despite scope/probation mismatch, or — when none are supplied
/// — the honest placeholder that is byte-identical to `off` but
/// logged as its own arm and flagged in the report. The store
/// API offers no foreign-family selector, so foreign content
/// must be pre-selected by the caller.
///
/// `make_provider` is called once per run with `(task, arm, seed)`;
/// this function constructs no provider and makes no network calls
/// (a live factory + CLI flag are follow-ups, see `docs/BENCHMARKS.md`
/// / PROOF-DESIGN G5). Caller config knobs that must be identical
/// across arms (stall/keepalive/verify per PROOF-DESIGN §6) stay
/// the caller's responsibility; the turn `config_hash` in each
/// record exposes any drift.
pub async fn run_pilot_paired<F>(
    tasks: &[SuiteTask],
    opts: &PilotOpts,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    make_provider: F,
) -> PilotReport
where
    F: Fn(&SuiteTask, PilotArm, u64) -> Arc<dyn Provider>,
{
    run_pilot_paired_inner(tasks, opts, tools, cfg, make_provider, 0, 0)
        .await
        .0
}

/// Budget outcome of [`run_pilot_paired_budgeted`] (additive pc20
/// live-pilot wiring: the pre-existing [`run_pilot_paired`] signature
/// has no stop hook, and [`PilotOpts`] literals in existing tests
/// must keep compiling, so the cap travels as separate parameters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PilotBudgetOutcome {
    /// True when the run stopped early because the cumulative
    /// prompt+completion token sum exceeded the cap.
    pub budget_exceeded: bool,
    /// Cumulative prompt+completion tokens: `budget_used_before`
    /// (e.g. train-phase spend) plus every record produced here.
    /// `None` token fields count as 0 — a provider that reports no
    /// tokens cannot be capped, which the CLI report notes honestly.
    pub budget_used: u64,
}

/// [`run_pilot_paired`] with a hard total-token cap checked after
/// every single run: once `budget_used_before` plus the summed
/// `prompt + completion` tokens of the records produced so far
/// exceeds `budget_tokens` (> 0), no further run starts and the
/// partial report (records-so-far, deltas over complete pairs only)
/// is returned with `budget_exceeded = true`. `budget_tokens == 0`
/// means unlimited and never stops early (identical behaviour to
/// [`run_pilot_paired`]).
#[allow(clippy::too_many_arguments)]
pub async fn run_pilot_paired_budgeted<F>(
    tasks: &[SuiteTask],
    opts: &PilotOpts,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    make_provider: F,
    budget_tokens: u64,
    budget_used_before: u64,
) -> (PilotReport, PilotBudgetOutcome)
where
    F: Fn(&SuiteTask, PilotArm, u64) -> Arc<dyn Provider>,
{
    run_pilot_paired_inner(
        tasks,
        opts,
        tools,
        cfg,
        make_provider,
        budget_tokens,
        budget_used_before,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_pilot_paired_inner<F>(
    tasks: &[SuiteTask],
    opts: &PilotOpts,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    make_provider: F,
    budget_tokens: u64,
    budget_used_before: u64,
) -> (PilotReport, PilotBudgetOutcome)
where
    F: Fn(&SuiteTask, PilotArm, u64) -> Arc<dyn Provider>,
{
    let arms = dedupe_arms(&opts.arms);
    let resamples = opts.effective_resamples();
    let mut records: Vec<PilotRecord> = Vec::new();
    let mut budget_used = budget_used_before;
    let mut budget_exceeded = false;
    'outer: for task in tasks {
        for seed in &opts.seeds {
            let arm_order = pilot_arm_order(&arms, &task.id, *seed, opts.order_seed);
            for arm in arm_order.clone() {
                let order_index = records.len();
                let record = run_pilot_one(
                    task,
                    arm,
                    *seed,
                    opts,
                    &tools,
                    &cfg,
                    &make_provider,
                    order_index,
                    arm_order.clone(),
                )
                .await;
                budget_used = budget_used
                    .saturating_add(record.prompt_tokens.unwrap_or(0))
                    .saturating_add(record.completion_tokens.unwrap_or(0));
                records.push(record);
                if budget_tokens > 0 && budget_used > budget_tokens {
                    budget_exceeded = true;
                    break 'outer;
                }
            }
        }
    }
    let (deltas, mut notes) = paired_deltas(&records, &arms, resamples, opts.bootstrap_seed);
    if budget_exceeded {
        notes.push(format!(
            "budget_exceeded: cumulative prompt+completion tokens {budget_used} \
             exceeded cap {budget_tokens} after {} record(s); pilot stopped early",
            records.len()
        ));
    }
    let placebo_placeholder = opts.placebo_is_placeholder();
    if placebo_placeholder {
        notes.push(
            "placebo arm is a placeholder byte-identical to off: \
             no foreign lessons supplied (PilotOpts::placebo_lessons empty)"
                .to_owned(),
        );
    } else if arms.contains(&PilotArm::Placebo) {
        // pc24 report disclosure: the forced-placebo injection
        // numbers next to the frozen leading indicator, so a
        // placebo arm that still injects 0 (e.g. every foreign
        // scope stale in the test workspaces) is visible in the
        // notes instead of masquerading as an off twin.
        let matched = token_matched_placebo_lessons(&opts.placebo_lessons, &opts.frozen_lessons);
        let placebo_chars: usize = matched.iter().map(|l| l.text.chars().count()).sum();
        let frozen_chars: usize = opts
            .frozen_lessons
            .iter()
            .map(|l| l.text.chars().count())
            .sum();
        let placebo_records: Vec<&PilotRecord> = records
            .iter()
            .filter(|r| r.arm == PilotArm::Placebo)
            .collect();
        let eligible: usize = placebo_records.iter().map(|r| r.eligible_lessons).sum();
        let included: usize = placebo_records.iter().map(|r| r.included_lessons).sum();
        notes.push(format!(
            "force-placebo: seeded={} forced lesson(s) \
             placebo_chars={placebo_chars} frozen_chars={frozen_chars} \
             frozen_lessons={}; eligible_lessons={eligible} \
             included_lessons={included} over {} placebo record(s) \
             (force bypasses scope+probation only; \
             budget/stale/trigger still apply)",
            matched.len(),
            opts.frozen_lessons.len(),
            placebo_records.len()
        ));
    }
    let leading = leading_indicators(&records, &arms);
    (
        PilotReport {
            provider_label: opts.provider_label.clone(),
            arms,
            seeds: opts.seeds.clone(),
            order_seed: opts.order_seed,
            bootstrap_resamples: resamples,
            bootstrap_seed: opts.bootstrap_seed,
            leading_indicators: leading,
            records,
            deltas,
            placebo_placeholder,
            notes,
        },
        PilotBudgetOutcome {
            budget_exceeded,
            budget_used,
        },
    )
}

// ---------------------------------------------------------------------------
// Screening runner (Opus R4 Phase 1, Q2/Q5): off x3 + oracle x2 per
// task, keep only tasks with headroom. Library only: the provider
// factory is the caller's (fake in tests, live later via CLI).
// ---------------------------------------------------------------------------

/// Options for [`screen_tasks`]. The defaults are the pre-registered
/// Phase-1 screening counts: `seeds_off = 3`, `seeds_oracle = 2`.
#[derive(Debug, Clone)]
pub struct ScreenOpts {
    /// Off-arm runs per task (seed labels `1..=seeds_off`).
    pub seeds_off: usize,
    /// Oracle-arm runs per task (seed labels `1..=seeds_oracle`).
    pub seeds_oracle: usize,
    /// Honest provider label stamped into the report (`fake` for a
    /// fake factory; the runner cannot verify what it built).
    pub provider_label: String,
}

impl Default for ScreenOpts {
    fn default() -> Self {
        Self {
            seeds_off: 3,
            seeds_oracle: 2,
            provider_label: "fake".to_owned(),
        }
    }
}

/// Per-task screening verdict: off/oracle pass counts, the keep/drop
/// decision and its reason (`Grund`).
#[derive(Debug, Clone)]
pub struct ScreenTaskReport {
    /// Task id as configured (hidden variants carry `:hidden`).
    pub task_id: String,
    /// Resolved task-bank family wire label, `None` when the task's
    /// scorer does not resolve to a bank family (no oracle lesson
    /// exists for it; the task always drops with that reason).
    pub family: Option<String>,
    /// Off-arm passes over `off_runs` runs.
    pub off_passes: usize,
    /// Off-arm runs executed (`seeds_off`).
    pub off_runs: usize,
    /// Oracle-arm passes over `oracle_runs` runs.
    pub oracle_passes: usize,
    /// Oracle-arm runs executed (`seeds_oracle`).
    pub oracle_runs: usize,
    /// Summed distinct eligible lesson ids over the oracle runs
    /// (injection-log facts via the pilot records; proof the oracle
    /// lesson actually reached injection consideration).
    pub oracle_eligible_lessons: usize,
    /// Summed distinct included lesson ids over the oracle runs
    /// (eligible + non-stale + in-budget at injection time).
    pub oracle_included_lessons: usize,
    /// Keep decision: `off_passes <= 2/3` of off runs AND
    /// `oracle_passes == oracle_runs` (with both seed counts > 0
    /// and an oracle lesson available).
    pub keep: bool,
    /// Human-readable ground for the decision (`keep: ...` /
    /// `drop: ...` naming every failed keep condition).
    pub reason: String,
}

/// Whole-screening report. Serializes via [`ScreenReport::to_json`].
#[derive(Debug, Clone)]
pub struct ScreenReport {
    /// Provider label from opts (honesty stamp).
    pub provider_label: String,
    /// Configured off-arm runs per task.
    pub seeds_off: usize,
    /// Configured oracle-arm runs per task.
    pub seeds_oracle: usize,
    /// Per-task verdicts in task order.
    pub tasks: Vec<ScreenTaskReport>,
    /// Number of tasks with `keep = true`.
    pub kept_tasks: usize,
}

impl ScreenReport {
    /// Ids of the kept tasks, in report order.
    #[must_use]
    pub fn kept_task_ids(&self) -> Vec<&str> {
        self.tasks
            .iter()
            .filter(|t| t.keep)
            .map(|t| t.task_id.as_str())
            .collect()
    }

    /// JSON view (stable keys; counts and reasons only — no
    /// wall-times or temp paths).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "rig": "screen-tasks-v1",
            "provider_mode": self.provider_label,
            "seeds_off": self.seeds_off,
            "seeds_oracle": self.seeds_oracle,
            "task_count": self.tasks.len(),
            "kept_tasks": self.kept_tasks,
            "tasks": self.tasks.iter().map(|t| {
                serde_json::json!({
                    "id": t.task_id,
                    "family": t.family,
                    "off_passes": t.off_passes,
                    "off_runs": t.off_runs,
                    "oracle_passes": t.oracle_passes,
                    "oracle_runs": t.oracle_runs,
                    "oracle_eligible_lessons": t.oracle_eligible_lessons,
                    "oracle_included_lessons": t.oracle_included_lessons,
                    "keep": t.keep,
                    "reason": t.reason,
                })
            }).collect::<Vec<_>>(),
        })
    }

    /// Compact JSON string of [`ScreenReport::to_json`].
    #[must_use]
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&self.to_json()).expect("report json is plain data")
    }
}

/// Screen tasks for headroom (Opus R4 Phase 1): per task, run the
/// `off` arm `seeds_off` times (default 3, lesson store disabled)
/// and the oracle arm `seeds_oracle` times (default 2) through the
/// unchanged pilot runner — oracle = pilot `frozen` with the
/// family's hand-written correct convention
/// ([`crate::taskbank::oracle_lesson`]) seeded into a fresh store
/// in read-only mode, so it reaches the agent via the normal
/// injection pipeline; scoring is the same bank scorer, no shortcut
/// past it. A task is kept iff `off_passes <= 2/3` of its off runs
/// AND `oracle_passes == seeds_oracle` (full oracle pass); every
/// other outcome drops with the failed condition(s) in `reason`.
///
/// Tasks whose scorer does not resolve to a task-bank family have
/// no oracle lesson and always drop (reason recorded); zero seed
/// counts likewise drop honestly instead of dividing by zero.
/// `make_provider` is called once per run with `(task, arm, seed)`
/// where `arm` is [`PilotArm::Off`] / [`PilotArm::Frozen`]; this
/// function constructs no provider and makes no network calls.
/// Screening verdicts are a selection step: evaluate kept tasks on
/// fresh seeds for measurement.
pub async fn screen_tasks<F>(
    tasks: &[SuiteTask],
    opts: &ScreenOpts,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    make_provider: F,
) -> ScreenReport
where
    F: Fn(&SuiteTask, PilotArm, u64) -> Arc<dyn Provider>,
{
    let mut reports: Vec<ScreenTaskReport> = Vec::with_capacity(tasks.len());
    for task in tasks {
        let resolved = taskbank_task_for_scorer(&task.scorer);
        let (family_label, oracle_lessons) = match &resolved {
            Some(bank_task) => (
                Some(bank_task.family.as_str().to_owned()),
                vec![oracle_lesson(bank_task.family)],
            ),
            None => (None, Vec::new()),
        };

        let off_seeds: Vec<u64> = (1..=u64::try_from(opts.seeds_off).unwrap_or(0)).collect();
        let off_opts = PilotOpts {
            arms: vec![PilotArm::Off],
            seeds: off_seeds,
            order_seed: 42,
            bootstrap_resamples: 200,
            bootstrap_seed: 42,
            provider_label: opts.provider_label.clone(),
            frozen_lessons: Vec::new(),
            placebo_lessons: Vec::new(),
        };
        let off_report = run_pilot_paired(
            std::slice::from_ref(task),
            &off_opts,
            Arc::clone(&tools),
            cfg.clone(),
            &make_provider,
        )
        .await;
        let off_passes = off_report
            .records_for_arm(PilotArm::Off)
            .iter()
            .filter(|r| r.passed)
            .count();

        let oracle_seeds: Vec<u64> = (1..=u64::try_from(opts.seeds_oracle).unwrap_or(0)).collect();
        let oracle_opts = PilotOpts {
            arms: vec![PilotArm::Frozen],
            seeds: oracle_seeds,
            order_seed: 42,
            bootstrap_resamples: 200,
            bootstrap_seed: 42,
            provider_label: opts.provider_label.clone(),
            frozen_lessons: oracle_lessons,
            placebo_lessons: Vec::new(),
        };
        let oracle_report = run_pilot_paired(
            std::slice::from_ref(task),
            &oracle_opts,
            Arc::clone(&tools),
            cfg.clone(),
            &make_provider,
        )
        .await;
        let oracle_records = oracle_report.records_for_arm(PilotArm::Frozen);
        let oracle_passes = oracle_records.iter().filter(|r| r.passed).count();
        let oracle_eligible_lessons: usize =
            oracle_records.iter().map(|r| r.eligible_lessons).sum();
        let oracle_included_lessons: usize =
            oracle_records.iter().map(|r| r.included_lessons).sum();

        let mut drops: Vec<String> = Vec::new();
        if resolved.is_none() {
            drops
                .push("no oracle lesson: scorer does not resolve to a task-bank family".to_owned());
        }
        if opts.seeds_off == 0 || opts.seeds_oracle == 0 {
            drops.push(format!(
                "invalid seed counts: seeds_off={} seeds_oracle={} (both must be > 0)",
                opts.seeds_off, opts.seeds_oracle
            ));
        } else {
            if off_passes * 3 > opts.seeds_off * 2 {
                drops.push(format!(
                    "off {off_passes}/{} > 2/3 (no headroom)",
                    opts.seeds_off
                ));
            }
            if oracle_passes != opts.seeds_oracle {
                drops.push(format!(
                    "oracle {oracle_passes}/{} < {}/{} (hand-written lesson did not carry the task)",
                    opts.seeds_oracle, opts.seeds_oracle, opts.seeds_oracle
                ));
            }
        }
        let keep = drops.is_empty();
        let reason = if keep {
            format!(
                "keep: off {off_passes}/{} <= 2/3 and oracle {oracle_passes}/{} == {}/{}",
                opts.seeds_off, opts.seeds_oracle, opts.seeds_oracle, opts.seeds_oracle
            )
        } else {
            format!("drop: {}", drops.join("; "))
        };
        reports.push(ScreenTaskReport {
            task_id: task.id.clone(),
            family: family_label,
            off_passes,
            off_runs: opts.seeds_off,
            oracle_passes,
            oracle_runs: opts.seeds_oracle,
            oracle_eligible_lessons,
            oracle_included_lessons,
            keep,
            reason,
        });
    }
    let kept_tasks = reports.iter().filter(|t| t.keep).count();
    ScreenReport {
        provider_label: opts.provider_label.clone(),
        seeds_off: opts.seeds_off,
        seeds_oracle: opts.seeds_oracle,
        tasks: reports,
        kept_tasks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskbank::{TaskFamily, builtin_taskbank};
    use async_trait::async_trait;
    use futures::stream::{self, Stream};
    use primecortex_provider::{CompletionRequest, ProviderEvent};
    use primecortex_types::Result;
    use std::pin::Pin;

    /// Scripted provider with configurable reported usage (pc21
    /// token-accounting regression rig): one text-only turn whose
    /// `Done` (and optional preceding `CacheUsage`) carries exactly
    /// the configured token fields — `None` means "not reported",
    /// mirroring a wire that omits usage. Fake/local only.
    #[derive(Debug, Clone)]
    struct UsageFakeProvider {
        prompt_tokens: Option<u32>,
        completion_tokens: Option<u32>,
        cache_read_input_tokens: Option<u32>,
        cache_creation_input_tokens: Option<u32>,
    }

    impl UsageFakeProvider {
        fn new(prompt_tokens: Option<u32>, completion_tokens: Option<u32>) -> Self {
            Self {
                prompt_tokens,
                completion_tokens,
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
            }
        }

        fn with_cache(mut self, read: Option<u32>, creation: Option<u32>) -> Self {
            self.cache_read_input_tokens = read;
            self.cache_creation_input_tokens = creation;
            self
        }
    }

    #[async_trait]
    impl Provider for UsageFakeProvider {
        fn slug(&self) -> &str {
            "fake-usage"
        }

        fn default_model(&self) -> &str {
            "fake-model"
        }

        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
            let mut events = vec![Ok(ProviderEvent::TextDelta("ready".to_owned()))];
            if self.cache_read_input_tokens.is_some() || self.cache_creation_input_tokens.is_some()
            {
                events.push(Ok(ProviderEvent::CacheUsage {
                    cache_read_input_tokens: self.cache_read_input_tokens,
                    cache_creation_input_tokens: self.cache_creation_input_tokens,
                }));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: self.prompt_tokens,
                completion_tokens: self.completion_tokens,
            }));
            Ok(Box::pin(stream::iter(events)))
        }
    }

    fn manifest_task() -> SuiteTask {
        builtin_taskbank()
            .into_iter()
            .find(|t| t.family == TaskFamily::Manifest)
            .expect("bank instance for family")
            .to_suite_task()
    }

    fn off_opts(seeds: Vec<u64>) -> PilotOpts {
        PilotOpts {
            arms: vec![PilotArm::Off],
            seeds,
            bootstrap_resamples: 200,
            ..PilotOpts::default()
        }
    }

    #[tokio::test]
    async fn pilot_record_tokens_come_from_turn_outcome_usage() {
        // Provider reports prompt=100 / completion=20 (plus cache
        // read=7 / creation=3): the record must carry the outcome
        // sums and the budgeted wrapper must count 100+20=120 for
        // the single run.
        let task = manifest_task();
        let fake = UsageFakeProvider::new(Some(100), Some(20)).with_cache(Some(7), Some(3));
        let factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            Arc::new(fake.clone())
        };
        let (report, outcome) = run_pilot_paired_budgeted(
            std::slice::from_ref(&task),
            &off_opts(vec![1]),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            factory,
            0,
            0,
        )
        .await;
        assert_eq!(report.records.len(), 1, "{:?}", report.records);
        let record = &report.records[0];
        assert_eq!(record.prompt_tokens, Some(100), "{record:?}");
        assert_eq!(record.completion_tokens, Some(20), "{record:?}");
        assert_eq!(
            record.cache_tokens,
            Some(10),
            "cache read 7 + creation 3 from the outcome: {record:?}"
        );
        assert_eq!(outcome.budget_used, 120, "{outcome:?}");
        assert!(!outcome.budget_exceeded, "{outcome:?}");
    }

    #[tokio::test]
    async fn pilot_without_reported_usage_stays_honestly_none() {
        // Provider reports no usage fields at all: tokens stay
        // `None` (never estimated, never zero-filled) and the
        // budget counter honestly stays at the starting value.
        let task = manifest_task();
        let factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            Arc::new(UsageFakeProvider::new(None, None))
        };
        let (report, outcome) = run_pilot_paired_budgeted(
            std::slice::from_ref(&task),
            &off_opts(vec![1]),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            factory,
            0,
            0,
        )
        .await;
        assert_eq!(report.records.len(), 1, "{:?}", report.records);
        let record = &report.records[0];
        assert_eq!(record.prompt_tokens, None, "{record:?}");
        assert_eq!(record.completion_tokens, None, "{record:?}");
        assert_eq!(record.cache_tokens, None, "{record:?}");
        assert_eq!(outcome.budget_used, 0, "{outcome:?}");
        assert!(!outcome.budget_exceeded, "{outcome:?}");
    }

    #[tokio::test]
    async fn pilot_budget_cap_stops_after_first_run() {
        // Cap 50 < one run's 120 tokens: with two seeds configured,
        // the pilot must stop after the very first run.
        let task = manifest_task();
        let factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            Arc::new(UsageFakeProvider::new(Some(100), Some(20)))
        };
        let (report, outcome) = run_pilot_paired_budgeted(
            std::slice::from_ref(&task),
            &off_opts(vec![1, 2]),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            factory,
            50,
            0,
        )
        .await;
        assert_eq!(report.records.len(), 1, "{:?}", report.records);
        assert_eq!(report.records[0].prompt_tokens, Some(100));
        assert_eq!(report.records[0].completion_tokens, Some(20));
        assert_eq!(outcome.budget_used, 120, "{outcome:?}");
        assert!(outcome.budget_exceeded, "{outcome:?}");
    }

    fn foreign_lesson(text: &str, scope: &str) -> Lesson {
        let mut lesson = Lesson::new(
            text.to_owned(),
            primecortex_memory::LessonProvenance::verified(
                "foreign-trace",
                "foreign-session",
                1_700_000_000,
            ),
        );
        lesson.scope_glob = scope.to_owned();
        lesson.trigger = primecortex_memory::LessonTrigger::TaskStart;
        lesson
    }

    #[test]
    fn token_matched_placebo_caps_count_truncates_and_forces() {
        let placebo = vec![
            foreign_lesson(&"p".repeat(100), "*.sql"),
            foreign_lesson(&"q".repeat(10), "*.sql"),
            foreign_lesson(&"r".repeat(100), "*.sql"),
        ];
        let frozen = vec![
            foreign_lesson(&"f".repeat(20), ""),
            foreign_lesson(&"g".repeat(40), ""),
        ];
        let matched = token_matched_placebo_lessons(&placebo, &frozen);
        assert_eq!(matched.len(), 2, "count capped at the frozen count");
        assert!(matched.iter().all(|l| l.force), "every lesson forced");
        assert!(
            placebo.iter().all(|l| !l.force),
            "caller copies are never mutated"
        );
        // Frozen total 60 chars over 2 lessons = 30-char cap: the
        // long text truncates, the short one keeps its raw text.
        assert_eq!(matched[0].text.chars().count(), 30);
        assert_eq!(matched[1].text, "q".repeat(10), "short text stays raw");

        // No frozen reference: raw texts pass through (forced).
        let raw = token_matched_placebo_lessons(&placebo, &[]);
        assert_eq!(raw.len(), 3);
        assert!(raw.iter().all(|l| l.force));
        assert_eq!(raw[0].text.chars().count(), 100);

        assert!(token_matched_placebo_lessons(&[], &frozen).is_empty());
    }

    #[tokio::test]
    async fn pilot_force_placebo_actually_injects_unlike_frozen_control() {
        // The pre-pc24 large-pilot failure, reproduced fake/local:
        // a foreign lesson whose scope (`*.sql`) never matches the
        // manifest task's paths injected ZERO times as frozen and
        // as (unforced) placebo seed. With pc24 forcing, the
        // placebo arm must include it (> 0) while the identical
        // frozen control stays at 0, and the config hash must
        // differ from `off` (read-only forced store vs disabled).
        let task = manifest_task();
        let frozen_control = foreign_lesson("FROZENCONTROL foreign advice text", "*.sql");
        let placebo_foreign = foreign_lesson("PLACEBO foreign advice text", "*.sql");
        assert!(!placebo_foreign.force, "caller supplies it unforced");
        let opts = PilotOpts {
            arms: PilotArm::all().to_vec(),
            seeds: vec![1],
            bootstrap_resamples: 200,
            frozen_lessons: vec![frozen_control],
            placebo_lessons: vec![placebo_foreign],
            ..PilotOpts::default()
        };
        let factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            Arc::new(UsageFakeProvider::new(Some(10), Some(5)))
        };
        let report = run_pilot_paired(
            std::slice::from_ref(&task),
            &opts,
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            factory,
        )
        .await;
        assert!(!report.placebo_placeholder, "supplied placebo is real");
        let off = report.records_for_arm(PilotArm::Off);
        let placebo = report.records_for_arm(PilotArm::Placebo);
        let frozen = report.records_for_arm(PilotArm::Frozen);
        assert_eq!(off.len(), 1);
        assert_eq!(placebo.len(), 1);
        assert_eq!(frozen.len(), 1);
        assert_eq!(off[0].included_lessons, 0, "off injects nothing");
        assert_eq!(
            frozen[0].included_lessons, 0,
            "unforced scope-mismatched control stays filtered: {:?}",
            frozen[0]
        );
        assert!(
            placebo[0].eligible_lessons >= 1,
            "force lesson reaches injection consideration: {:?}",
            placebo[0]
        );
        assert!(
            placebo[0].included_lessons >= 1,
            "force placebo really injects (was 0 before pc24): {:?}",
            placebo[0]
        );
        assert!(
            !placebo[0].config_hash.is_empty(),
            "placebo trace carries a config hash"
        );
        assert_ne!(
            placebo[0].config_hash, off[0].config_hash,
            "forced read-only placebo store hashes differently from off"
        );
        assert!(
            report.notes.iter().any(|n| n.contains("force-placebo:")
                && n.contains("included_lessons=1")
                && n.contains("eligible_lessons=1")),
            "report notes disclose force-placebo numbers: {:?}",
            report.notes
        );
        let json = report.to_json();
        assert_eq!(json["force_placebo"]["included_lessons"], 1, "{json}");
        assert_eq!(json["force_placebo"]["eligible_lessons"], 1, "{json}");
        assert_eq!(json["force_placebo"]["placeholder"], false, "{json}");
    }

    #[tokio::test]
    async fn pilot_force_placebo_respects_per_event_top_k_cap() {
        // Force bypasses scope/probation only: the agent's
        // per-event top-k cap (3) still binds, so ten seeded force
        // lessons include at most 3 in the single turn-start event
        // of this text-only fake run.
        let task = manifest_task();
        let placebo_lessons: Vec<Lesson> = (0..10)
            .map(|i| {
                foreign_lesson(
                    &format!("force placebo lesson {i} {}", "x".repeat(30)),
                    "*.sql",
                )
            })
            .collect();
        let frozen_lessons: Vec<Lesson> = (0..10)
            .map(|i| foreign_lesson(&format!("frozen lesson {i} {}", "y".repeat(30)), ""))
            .collect();
        let opts = PilotOpts {
            arms: vec![PilotArm::Placebo],
            seeds: vec![1],
            bootstrap_resamples: 200,
            frozen_lessons,
            placebo_lessons,
            ..PilotOpts::default()
        };
        let factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            Arc::new(UsageFakeProvider::new(Some(10), Some(5)))
        };
        let report = run_pilot_paired(
            std::slice::from_ref(&task),
            &opts,
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            factory,
        )
        .await;
        let placebo = report.records_for_arm(PilotArm::Placebo);
        assert_eq!(placebo.len(), 1);
        assert!(
            placebo[0].included_lessons >= 1,
            "force placebo injects: {:?}",
            placebo[0]
        );
        assert!(
            placebo[0].included_lessons <= 3,
            "per-event top-k cap binds force lessons too: {:?}",
            placebo[0]
        );
    }
}
