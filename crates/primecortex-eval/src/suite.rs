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
//! Trace-retrieval arm (pc26, Opus R5 #1): [`PilotArm::Trace`] seeds
//! exactly ONE lesson per task — the action/command excerpt of the
//! family's best verified train episode (scorer pass, fewest steps;
//! see [`best_verified_train_excerpt`] / [`episode_excerpt`]) — as a
//! verified, unforced, `task_start` lesson into a read-only store,
//! so Oracle vs Trace vs Distilled (`frozen`) contrast on identical
//! seeds runs through the same injection pipeline. Excerpts are
//! built by the caller (the pilot CLI keeps them in memory from its
//! train-phase turn histories; no new schema) and handed over
//! family-keyed via
//! [`run_pilot_paired_budgeted_with_trace`]. [`PilotArm::Oracle`]
//! is the same per-task family seeding with the hand-written
//! [`crate::taskbank::oracle_lesson`] instead of an excerpt.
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
use primecortex_memory::lessons::{Lesson, LessonProvenance, LessonStoreMode, LessonTrigger};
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
use crate::trace::{
    CARGO_SHARE_UNAVAILABLE_REASON, TraceRecorder, TurnDecomposition, TurnTraceRecord,
    trace_retry_rate, turn_decomposition,
};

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
    ///
    /// Never panics: a serialization failure on this plain-data
    /// value falls back to the empty JSON object.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&self.to_json()).unwrap_or_else(|_| "{}".to_owned())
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
    // PROV-14: fresh private random-suffix dir (never a predictable
    // pid/seq path a killed run or pre-planted symlink could dirty).
    let root = crate::scenario::fresh_temp_dir(&format!(
        "pc-eval-suite-{}-{seq}-{}-{seed}",
        std::process::id(),
        sanitize_tag(&task.id)
    ))
    .ok_or_else(|| "create suite workspace: no fresh temp dir available".to_owned())?;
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
    // PROV-11: per-run deadline so a drip-feeding provider cannot
    // hang the suite forever; timeout scores as a failed run.
    let turn_deadline = crate::scenario::turn_timeout();
    let outcome = tokio::time::timeout(
        turn_deadline,
        agent.run_turn(&mut history, task.prompt.clone(), &ctx),
    )
    .await;
    let traces = recorder.finish();

    let (score, passed, note) = match &outcome {
        Ok(Ok(out)) => score_turn(
            resolved,
            &root,
            &history,
            &out.text,
            &out.tools_run,
            out.loop_guard_stopped,
            cfg.guardrails.max_repeats,
            None,
        ),
        Ok(Err(e)) => score_turn(
            resolved,
            &root,
            &history,
            "",
            &[],
            false,
            cfg.guardrails.max_repeats,
            Some(e.to_string()),
        ),
        Err(_) => score_turn(
            resolved,
            &root,
            &history,
            "",
            &[],
            false,
            cfg.guardrails.max_repeats,
            Some(format!("turn timeout after {}s", turn_deadline.as_secs())),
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
        // PROV-21: a single observation cannot support a 95% CI —
        // report the widest honest bounds for a [0, 1] score
        // instead of the degenerate [x, x].
        let (ci_low, ci_high) = if scores.is_empty() {
            (0.0, 0.0)
        } else if scores.len() == 1 {
            (0.0, 1.0)
        } else {
            bootstrap_ci(&scores, resamples, opts.bootstrap_seed ^ (index as u64))
        };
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
    let (overall_low, overall_high) = if all_scores.is_empty() {
        (0.0, 0.0)
    } else if all_scores.len() == 1 {
        (0.0, 1.0)
    } else {
        bootstrap_ci(&all_scores, resamples, opts.bootstrap_seed)
    };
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
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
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
    /// Trace-retrieval arm (pc26, Opus R5 #1): exactly ONE lesson
    /// per task is seeded — the action/command excerpt of the
    /// family's best verified train episode (see
    /// [`best_verified_train_excerpt`]), handed over family-keyed
    /// to [`run_pilot_paired_budgeted_with_trace`] — as a verified,
    /// unforced (`force = false`), `task_start` lesson with the
    /// train-derived scope, in a read-only store. Honest empty arm
    /// when the task's family has no excerpt (no verified train
    /// episode): the run still happens against an empty read-only
    /// store and the record note says so — never a silent `off`
    /// twin without a flag (the report note names the missing
    /// families).
    Trace,
    /// Oracle arm (pc26): exactly ONE lesson per task — the
    /// family's hand-written correct convention
    /// ([`crate::taskbank::oracle_lesson`]) — seeded read-only,
    /// through the same injection pipeline as `trace`/`frozen`
    /// (screening's oracle-via-`frozen` shape, as its own arm so
    /// Oracle vs Trace vs Distilled contrast in one paired pilot).
    /// Tasks whose scorer resolves to no task-bank family seed
    /// nothing and say so in the record note.
    Oracle,
}

impl PilotArm {
    /// All three legacy pilot arms, in canonical (pre-shuffle)
    /// order. Unchanged by pc26 on purpose: existing pilots/tests
    /// key on exactly `off`/`placebo`/`frozen`; `trace`/`oracle`
    /// are opt-in arms selected explicitly (see
    /// [`Self::all_with_trace`]).
    #[must_use]
    pub fn all() -> [Self; 3] {
        [Self::Off, Self::Placebo, Self::Frozen]
    }

    /// Legacy arms plus the trace-retrieval arm, canonical order.
    #[must_use]
    pub fn all_with_trace() -> [Self; 4] {
        [Self::Off, Self::Placebo, Self::Frozen, Self::Trace]
    }

    /// Stable wire label (`off` / `placebo` / `frozen` / `trace` /
    /// `oracle`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Placebo => "placebo",
            Self::Frozen => "frozen",
            Self::Trace => "trace",
            Self::Oracle => "oracle",
        }
    }

    /// Parse a wire label (legacy three plus `trace`/`oracle`).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "off" => Some(Self::Off),
            "placebo" => Some(Self::Placebo),
            "frozen" => Some(Self::Frozen),
            "trace" => Some(Self::Trace),
            "oracle" => Some(Self::Oracle),
            _ => None,
        }
    }

    /// Lesson-store mode this arm runs with, given whether foreign
    /// lessons were supplied for the placebo arm. `Frozen`,
    /// `Trace` and `Oracle` are always read-only; `Placebo` is
    /// read-only only with supplied lessons (otherwise the
    /// documented byte-identical-off placeholder).
    #[must_use]
    pub fn lesson_store_mode(self, placebo_lessons_supplied: bool) -> LessonStoreMode {
        match self {
            Self::Off => LessonStoreMode::Off,
            Self::Frozen | Self::Trace | Self::Oracle => LessonStoreMode::ReadOnly,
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

/// Hard cap on one trace-arm excerpt lesson's text, in Unicode
/// scalar characters (pc26, Opus R5 #1: decisive tool calls only,
/// never the full transcript). Enforced both when the excerpt is
/// built ([`episode_excerpt`]) and again when a trace lesson is
/// built/seeded ([`trace_lesson_from_train_excerpt`], runner), so
/// a caller-supplied lesson cannot smuggle a longer text in.
pub const TRACE_EXCERPT_CHAR_CAP: usize = 600;

/// Pilot seeding guardrail (pc26, Opus R5 guardrail `k <= 2`):
/// at most this many seeded lessons per `scope_glob` enter a pilot
/// run's store for the `frozen`/`placebo`/`trace` arms (see
/// [`capped_seed_lessons`]). Honest boundary: the agent's global
/// per-event top-k (`LESSON_INJECTION_TOP_K = 1` since Wave 4 in
/// `primecortex-core`, outside this task's file scope) is unchanged
/// — the pilot guarantee is at seeding level: the trace arm seeds
/// exactly 1 lesson per task/family, and no scope contributes more
/// than 2 seeded lessons, so a single family/scope cannot exceed
/// `k = 2` eligible lessons in a pilot run.
pub const PILOT_SEED_PER_SCOPE_CAP: usize = 2;

/// Family-keyed trace lessons for the trace arm: key =
/// task-bank family wire label (`TaskFamily::as_str()`, e.g.
/// `fam-manifest`), value = the family's single excerpt lesson
/// ([`trace_lesson_from_train_excerpt`]). Keyed (not pooled) so a
/// task only ever seeds its own family's excerpt — exactly one
/// lesson per task, never cross-family contamination.
pub type TraceLessonsByFamily = BTreeMap<String, Lesson>;

fn take_chars(text: &str, cap: usize) -> String {
    text.chars().take(cap).collect()
}

fn first_nonempty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .to_owned()
}

/// Relativize a tool-argument path against the episode workspace
/// root for display/scope derivation: strips the root prefix when
/// present, leading `./`, and backslashes; an absolute path outside
/// the root collapses to its file name (documented heuristic — a
/// temp-workspace prefix must never become a lesson scope).
fn relativize_episode_path(root: &std::path::Path, raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let root_str = root.to_string_lossy().replace('\\', "/");
    let root_str = root_str.trim_end_matches('/');
    if let Some(rest) = replaced.strip_prefix(&format!("{root_str}/")) {
        return rest.to_owned();
    }
    let mut p = replaced.as_str();
    while let Some(rest) = p.strip_prefix("./") {
        p = rest;
    }
    if let Some(rest) = p.strip_prefix('/') {
        // Absolute outside the root: file name only.
        return rest.rsplit('/').next().unwrap_or(rest).to_owned();
    }
    p.to_owned()
}

/// Scope glob derived from an episode's target paths, mirroring
/// the agent's `lesson_scope_from_touched` rule (private to core):
/// first path with ≥2 segments → `<parent>/**`; first single-segment
/// path with an extension → `*.<ext>`; otherwise global (`""`).
/// `*.ext` and `""` scopes reference no concrete path, so they can
/// never be stale-blocked; a `<dir>/**` scope is stale only when
/// the directory is absent in the test workspace, which the pilot
/// record's eligible/included counts disclose honestly.
fn trace_scope_from_paths(paths: &[String]) -> String {
    for path in paths {
        let replaced = path.replace('\\', "/");
        let segments: Vec<&str> = replaced.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() >= 2 {
            return format!("{}/**", segments[..segments.len() - 1].join("/"));
        }
        if segments.len() == 1
            && let Some((_, ext)) = segments[0].rsplit_once('.')
            && !ext.is_empty()
        {
            return format!("*.{ext}");
        }
    }
    String::new()
}

fn collect_arg_strings(value: &serde_json::Value, keys: &[&str], out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for key in keys {
                match map.get(*key) {
                    Some(serde_json::Value::String(s)) => {
                        if !out.contains(s) {
                            out.push(s.clone());
                        }
                    }
                    Some(serde_json::Value::Array(items)) => {
                        for item in items {
                            if let serde_json::Value::String(s) = item
                                && !out.contains(s)
                            {
                                out.push(s.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            for item in map.values() {
                collect_arg_strings(item, keys, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_arg_strings(item, keys, out);
            }
        }
        _ => {}
    }
}

fn first_arg_string(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    let mut out = Vec::new();
    collect_arg_strings(value, keys, &mut out);
    out.into_iter().next()
}

/// One-line summary of a tool result for an excerpt line: the
/// first non-empty line of a string payload (or of a well-known
/// string field in an object payload), else compact JSON —
/// always truncated. Full tool output never enters an excerpt.
fn tool_result_summary(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => take_chars(&first_nonempty_line(s), 160),
        serde_json::Value::Object(map) => {
            for key in ["output", "stdout", "stderr", "text", "message", "error"] {
                if let Some(serde_json::Value::String(s)) = map.get(key) {
                    let line = first_nonempty_line(s);
                    if !line.is_empty() {
                        return take_chars(&line, 160);
                    }
                }
            }
            take_chars(&serde_json::to_string(content).unwrap_or_default(), 160)
        }
        other => take_chars(&serde_json::to_string(other).unwrap_or_default(), 160),
    }
}

/// Action/command excerpt of one finished turn, extracted from
/// its accumulated turn history (the pilot CLI's train phase keeps
/// the history in memory; no SessionStore schema is read or added
/// — see the CLI train-phase notes).
///
/// Heuristic (documented, deliberately narrow): one line per
/// executed-shaped [`ContentPart::ToolCall`] —
/// `name target-path[: command] → ok|error: <result first line>` —
/// with exact-duplicate lines collapsed (retry loops must not eat
/// the budget), assistant prose/thinking skipped, and file
/// *contents* never dumped (a write call contributes its target
/// path, not its payload). The joined text is capped at
/// [`TRACE_EXCERPT_CHAR_CAP`] chars. An episode with no tool calls
/// yields empty text (honest "no excerpt", never padded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeExcerpt {
    /// Capped excerpt text (≤ [`TRACE_EXCERPT_CHAR_CAP`] chars).
    pub text: String,
    /// Relativized target paths in first-seen order (structured
    /// path arguments first, then path-like command tokens).
    pub target_paths: Vec<String>,
    /// Train scope glob derived from `target_paths`
    /// ([`trace_scope_from_paths`]).
    pub scope_glob: String,
}

/// Build the [`EpisodeExcerpt`] of a turn history rooted at
/// workspace `root` (used to relativize absolute target paths).
#[must_use]
pub fn episode_excerpt(history: &[Message], root: &std::path::Path) -> EpisodeExcerpt {
    const PATH_KEYS: &[&str] = &[
        "path",
        "file_path",
        "filepath",
        "filePath",
        "target_path",
        "target",
        "dir",
        "directory",
    ];
    // First recorded result per tool-call id.
    let mut results: BTreeMap<String, (bool, &serde_json::Value)> = BTreeMap::new();
    for message in history {
        for part in &message.content {
            if let ContentPart::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } = part
            {
                results
                    .entry(tool_call_id.clone())
                    .or_insert((*is_error, content));
            }
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut target_paths: Vec<String> = Vec::new();
    for message in history {
        for part in &message.content {
            let ContentPart::ToolCall {
                id,
                name,
                arguments,
            } = part
            else {
                continue;
            };
            let mut raw_paths = Vec::new();
            collect_arg_strings(arguments, PATH_KEYS, &mut raw_paths);
            let mut rel_paths: Vec<String> = Vec::new();
            for raw in &raw_paths {
                let rel = relativize_episode_path(root, raw);
                if !rel.is_empty() && !rel_paths.contains(&rel) {
                    rel_paths.push(rel);
                }
            }
            let command = first_arg_string(arguments, &["command", "cmd"]);
            if let Some(cmd) = &command {
                for token in cmd.split_whitespace() {
                    let token = token.trim_matches(|c: char| {
                        matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')' | ':')
                    });
                    if token.contains('/') {
                        let rel = relativize_episode_path(root, token);
                        if !rel.is_empty() && !rel_paths.contains(&rel) {
                            rel_paths.push(rel);
                        }
                    }
                }
            }
            for rel in &rel_paths {
                if !target_paths.contains(rel) {
                    target_paths.push(rel.clone());
                }
            }
            let mut line = name.clone();
            if let Some(path) = rel_paths.first() {
                line.push(' ');
                line.push_str(path);
            }
            if let Some(cmd) = &command {
                line.push_str(": ");
                line.push_str(&take_chars(&first_nonempty_line(cmd), 140));
            } else if rel_paths.is_empty()
                && let serde_json::Value::Object(map) = arguments
                && !map.is_empty()
            {
                // No path/command to show: name the argument keys
                // only — values (potential file contents) stay out.
                let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
                keys.sort_unstable();
                line.push_str(&format!(" {{{}}}", keys.join(",")));
            }
            match results.get(id) {
                Some((is_error, content)) => {
                    line.push_str(if *is_error {
                        " → error: "
                    } else {
                        " → ok: "
                    });
                    line.push_str(&tool_result_summary(content));
                }
                None => line.push_str(" → (no result recorded)"),
            }
            let line = take_chars(line.trim(), 200);
            if !line.is_empty() && !lines.contains(&line) {
                lines.push(line);
            }
        }
    }
    let scope_glob = trace_scope_from_paths(&target_paths);
    EpisodeExcerpt {
        text: take_chars(&lines.join("\n"), TRACE_EXCERPT_CHAR_CAP),
        target_paths,
        scope_glob,
    }
}

/// One train episode's excerpt candidate, as collected by the
/// pilot CLI train phase (in memory only; discarded after the
/// pilot process, by design — no new schema).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainEpisodeExcerpt {
    /// Task-bank family wire label (`TaskFamily::as_str()`).
    pub family: String,
    /// Train instance id that produced the episode.
    pub task_id: String,
    /// Session id of the train episode (lesson provenance).
    pub source_session: String,
    /// Model steps of the episode (trace records; tool-call count
    /// fallback when no trace record exists).
    pub steps: usize,
    /// Scorer verdict on the post-turn workspace (`true` =
    /// verified episode; the only excerpts the trace arm seeds).
    pub passed: bool,
    /// Capped action/command excerpt text.
    pub excerpt: String,
    /// Train-derived scope glob ([`EpisodeExcerpt::scope_glob`]).
    pub scope_glob: String,
}

/// The family's best verified train episode: scorer-passed
/// candidates only, fewest steps first, deterministic tie-breaks
/// (task id, source session, excerpt text). `None` when no
/// verified episode exists — the honest empty trace arm for that
/// family (never a failed episode's excerpt dressed up).
#[must_use]
pub fn best_verified_train_excerpt(
    candidates: &[TrainEpisodeExcerpt],
) -> Option<TrainEpisodeExcerpt> {
    candidates
        .iter()
        .filter(|c| c.passed && !c.excerpt.trim().is_empty())
        .min_by(|a, b| {
            a.steps
                .cmp(&b.steps)
                .then_with(|| a.task_id.cmp(&b.task_id))
                .then_with(|| a.source_session.cmp(&b.source_session))
                .then_with(|| a.excerpt.cmp(&b.excerpt))
        })
        .cloned()
}

/// Turn one family's best-episode excerpt into its trace-arm
/// lesson: capped text, train scope, `task_start` trigger (the
/// seeding is per-task family-matched, so turn-start delivery —
/// like the oracle lesson — is the fitting point; `task_start`
/// lessons are also eligible at first-touch), verified provenance
/// (`trace-excerpt:<family>:<task>` + the episode's session),
/// `force = false`, and a deterministic id derived from
/// family/task/scope/text (same episode → same lesson row id →
/// same snapshot hash and probation-gate decision across runs).
/// `None` for an empty excerpt.
#[must_use]
pub fn trace_lesson_from_train_excerpt(episode: &TrainEpisodeExcerpt) -> Option<Lesson> {
    let text = take_chars(episode.excerpt.trim(), TRACE_EXCERPT_CHAR_CAP);
    if text.trim().is_empty() {
        return None;
    }
    let digest = fnv1a64(&format!(
        "{}\n{}\n{}\n{}",
        episode.family, episode.task_id, episode.scope_glob, text
    ));
    let mut lesson = Lesson::new(
        text,
        LessonProvenance::verified(
            format!("trace-excerpt:{}:{}", episode.family, episode.task_id),
            episode.source_session.clone(),
            1_700_000_000,
        ),
    );
    lesson.id = format!("trace-{}-{digest:016x}", sanitize_tag(&episode.family));
    lesson.scope_glob = episode.scope_glob.clone();
    lesson.trigger = LessonTrigger::TaskStart;
    lesson.force = false;
    Some(lesson)
}

/// Cap seeded lessons to at most `per_scope` per `scope_glob`,
/// input order preserved (the pc26 `k <= 2` seeding guardrail,
/// see [`PILOT_SEED_PER_SCOPE_CAP`]). `per_scope == 0` means no
/// cap. Returns clones; callers compare lengths to disclose
/// truncation in notes.
#[must_use]
pub fn capped_seed_lessons(lessons: &[Lesson], per_scope: usize) -> Vec<Lesson> {
    if per_scope == 0 {
        return lessons.to_vec();
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut out = Vec::new();
    for lesson in lessons {
        let count = counts.entry(lesson.scope_glob.clone()).or_default();
        if *count < per_scope {
            *count += 1;
            out.push(lesson.clone());
        }
    }
    out
}

/// Efficiency/decomposition facts of one pilot record (pc28,
/// additive): the split cache counts (numerator/denominator inputs
/// for the arm cache-read share), the turn's
/// [`TurnDecomposition`] from its trace records, and the trace
/// retry rate. Serialized in the pilot report per record under
/// `efficiency` and aggregated per arm by [`efficiency_report`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RecordEfficiency {
    /// Cache-read tokens alone; `None` when unreported.
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    /// Cache-creation tokens alone; `None` when unreported.
    #[serde(default)]
    pub cache_creation_tokens: Option<u64>,
    /// Turn decomposition from the trace records (model / tool /
    /// cargo time). Hand-built records without traces decompose to
    /// all-`None` components (see [`turn_decomposition`]).
    #[serde(default)]
    pub decomposition: TurnDecompositionFacts,
    /// Retries over the turn's steps ([`trace_retry_rate`]);
    /// `None` with fewer than 2 traced steps.
    #[serde(default)]
    pub retry_rate: Option<f64>,
}

/// JSON-friendly mirror of [`crate::trace::TurnDecomposition`]
/// added to the record because [`PilotRecord`] only carries the
/// decomposition facts the runner chooses to stamp; see
/// [`RecordEfficiency::decomposition`].
pub type TurnDecompositionFacts = TurnDecomposition;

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
    /// Provider-reported cache-read tokens alone (additive pc28
    /// split of `cache_tokens`; the numerator of
    /// `cache_read_share`). `None` when cache usage was never
    /// reported — never derived from the combined field.
    pub cache_read_tokens: Option<u64>,
    /// Provider-reported cache-creation tokens alone (additive pc28
    /// split of `cache_tokens`; part of the share denominator).
    /// `None` likewise.
    pub cache_creation_tokens: Option<u64>,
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
    /// Efficiency facts of this run (additive pc28): cache split,
    /// turn decomposition, retry rate. Defaults to all-unknown
    /// facts on hand-built records (see `RecordEfficiency`).
    pub efficiency: RecordEfficiency,
    /// Per-lesson injection facts of this run (Wave 4 item 6,
    /// additive): one row per `kind = lesson` turn-injection row of
    /// the per-cell session store, captured where the leading
    /// indicators are computed. Empty on records built before this
    /// field existed (old JSONL parses as empty, never fabricated).
    pub injections: Vec<PilotInjectionFact>,
}

/// One persisted lesson-injection fact of a pilot record (Wave 4
/// item 6): mirrors one `turn_injections` row (`kind = lesson`) of
/// the per-cell session store so validity gates and acted-on
/// analyses survive the per-cell store deletion.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PilotInjectionFact {
    /// Lesson id (`TurnInjection::item_id`).
    pub lesson_id: String,
    /// Whether the lesson was actually included in the prompt.
    pub included: bool,
    /// Injection kind (`lesson` for every captured row today).
    pub kind: String,
    /// 0-based provider-call (step) index within the turn.
    pub step: i64,
}

impl Default for PilotRecord {
    /// All-unknown record (additive pc28): zero counts, no tokens,
    /// empty efficiency facts. Exists so test helpers can keep a
    /// stable literal shape via `..Default::default()`; runners
    /// always construct full records explicitly.
    fn default() -> Self {
        Self {
            task: String::new(),
            arm: PilotArm::Off,
            seed: 0,
            passed: false,
            score: 0.0,
            steps: 0,
            prompt_tokens: None,
            completion_tokens: None,
            cache_tokens: None,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            wall_ms: 0,
            config_hash: String::new(),
            eligible_lessons: 0,
            included_lessons: 0,
            order_index: 0,
            arm_order: Vec::new(),
            note: None,
            efficiency: RecordEfficiency::default(),
            injections: Vec::new(),
        }
    }
}

impl Default for RecordEfficiency {
    fn default() -> Self {
        Self {
            cache_read_tokens: None,
            cache_creation_tokens: None,
            decomposition: TurnDecomposition {
                model_latency_ms: None,
                tool_latency_ms: None,
                cargo_tool_latency_ms: None,
                cargo_share_of_tool_time: None,
                tool_dispatches: 0,
                cargo_dispatches: 0,
            },
            retry_rate: None,
        }
    }
}

/// Per-arm efficiency aggregate (pc28, Opus R7 Q5): tokens and
/// wall time per *verified* success (scorer `passed`), cache-read
/// share, cargo share of tool time, and retry rate. Pure function
/// of [`PilotRecord`]s — see [`efficiency_report`] for the exact
/// metric definitions and the honest-`None` rules.
///
/// JSON-serializable (additive report field `efficiency`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ArmEfficiency {
    /// Arm measured.
    pub arm: PilotArm,
    /// Records (sessions) of this arm.
    pub sessions: usize,
    /// Records with scorer `passed == true` (verified successes).
    pub verified_successes: usize,
    /// (Prompt + completion) summed over records that reported at
    /// least one side; `None` when no record reported either side.
    /// Unreported sides of a reporting record count as 0 here (the
    /// provider reported usage; the missing side contributed
    /// nothing) — the prompt/completion subtotals below disclose
    /// each side's own reporting coverage.
    pub total_tokens: Option<u64>,
    /// Summed prompt tokens over records reporting them; `None`
    /// when no record reported prompt tokens.
    pub prompt_tokens: Option<u64>,
    /// Summed completion tokens over records reporting them;
    /// `None` likewise.
    pub completion_tokens: Option<u64>,
    /// Summed cache-read tokens over records reporting them;
    /// `None` when no record reported cache reads.
    pub cache_read_tokens: Option<u64>,
    /// Summed cache-creation tokens over records reporting them;
    /// `None` likewise.
    pub cache_creation_tokens: Option<u64>,
    /// Records that reported prompt tokens (coverage denominator
    /// for the prompt subtotal above).
    pub prompt_reporting_sessions: usize,
    /// Records that reported completion tokens.
    pub completion_reporting_sessions: usize,
    /// Records that reported any cache usage (read or creation).
    pub cache_reporting_sessions: usize,
    /// `total_tokens / verified_successes`; `None` when there are
    /// no verified successes (division by zero is never dressed up
    /// as a cost) or when no record reported tokens.
    pub tokens_per_success: Option<f64>,
    /// Dollar cost per verified success under a caller-supplied
    /// price model; `None` until a price model is configured (no
    /// price table lives in this crate — see [`efficiency_report`]).
    pub cost_per_success_usd: Option<f64>,
    /// `cache_read / (prompt + cache_read + cache_creation)` over
    /// the arm sums (prompt over prompt-reporting records, cache
    /// over cache-reporting records — the same denominator shape
    /// as `Usage::cache_rate`); `None` when no record reported
    /// cache usage or the denominator is 0.
    pub cache_read_share: Option<f64>,
    /// Mean model steps per session (`steps` summed / sessions);
    /// 0.0 for an arm with no sessions (such arms are omitted from
    /// the report list instead, except when explicitly requested
    /// via [`efficiency_report`](crate::suite::efficiency_report)
    /// over an empty slice, which yields an empty list).
    pub avg_steps: f64,
    /// Mean harness wall time per session, seconds
    /// (`wall_ms` summed / sessions / 1000).
    pub avg_wall_s: f64,
    /// Cargo/verify share of *tool* time:
    /// `Σ cargo_tool_latency_ms / Σ tool_latency_ms` over records
    /// whose decomposition carries both; `None` (with
    /// `cargo_share_unavailable_reason`) when no record is
    /// classifiable — unclassifiable is never reported as 0%.
    pub cargo_share_of_tool_time: Option<f64>,
    /// Why `cargo_share_of_tool_time` is `None`; `None` when the
    /// share was computed (or when no record produced tool facts
    /// at all — then the share denominator itself is absent and
    /// the reason says so via the same constant).
    pub cargo_share_unavailable_reason: Option<String>,
    /// Share of sessions whose turn had a derivable retry rate
    /// ([`trace_retry_rate`]) that were retry steps:
    /// mean of per-record `retry_rate` over records carrying one;
    /// `None` when no record of the arm carried ≥2 traced steps.
    pub retry_rate: Option<f64>,
    /// Summed model-latency milliseconds over records carrying it
    /// (turn-decomposition component; `None` when none carried it).
    pub model_latency_ms: Option<u64>,
    /// Summed tool-latency milliseconds over records carrying tool
    /// facts (turn-decomposition component; `None` likewise).
    pub tool_latency_ms: Option<u64>,
}

/// Price model for [`efficiency_report`]'s dollar figures (pc28):
/// USD per 1M tokens, per side. The crate ships **no** price
/// table — prices are deployment facts (router, negotiated rates,
/// cache discounts) and inventing one here would fabricate the
/// very number this report exists to ground. Callers that know
/// their rates pass them in; everyone else gets honest `None`s.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TokenPricesUsd {
    /// USD per 1M uncached prompt tokens.
    pub prompt_per_mtok: f64,
    /// USD per 1M completion tokens.
    pub completion_per_mtok: f64,
    /// USD per 1M cache-read tokens (typically a fraction of the
    /// prompt rate; 0.0 when unknown-but-free is wrong — pass the
    /// real cached-input rate).
    pub cache_read_per_mtok: f64,
    /// USD per 1M cache-creation tokens.
    pub cache_creation_per_mtok: f64,
}

/// Aggregate [`PilotRecord`]s into per-arm efficiency rows (pc28,
/// pure: records in, numbers out, no I/O).
///
/// Metric definitions (exact):
/// - `sessions` = records of the arm; `verified_successes` =
///   records with `passed == true`.
/// - Token subtotals sum only over records reporting that side
///   (`None` stays absent, never zero-filled at record level); a
///   subtotal is `None` when no record of the arm reported it.
///   `total_tokens` = prompt + completion where a record counts
///   when it reported at least one side (the other side then
///   contributes its reported 0-equivalent — see field docs);
///   `None` when no record reported either side.
/// - `tokens_per_success` = `total_tokens / verified_successes`;
///   `None` when `verified_successes == 0` (honest: a cost per
///   success does not exist yet) or `total_tokens` is `None`.
/// - `cost_per_success_usd` = (arm token sums × `prices`) /
///   `verified_successes`, computed ONLY under full coverage
///   (PROV-5, Marco billing rule): every record must report both
///   prompt and completion sides, every record must agree on
///   cache-side reporting (all report cache-read/creation or none
///   do), and every price must be finite and ≥ 0. Partial
///   coverage would understate the dollar figure, so it yields
///   `None`; the `*_reporting_sessions` counts disclose coverage.
///   Cache tokens price at their own rates; prompt tokens here
///   are the *uncached* reported prompt counts (all wires
///   normalize to that subset, PROV-10), so no double counting.
/// - `cache_read_share` = `Σ cache_read / (Σ prompt +
///   Σ cache_read + Σ cache_creation)` over the respective
///   reporting records (the `Usage::cache_rate` denominator
///   shape); `None` when no record reported cache usage or the
///   denominator is 0.
/// - `avg_steps` / `avg_wall_s` = per-session means over all
///   records of the arm.
/// - `cargo_share_of_tool_time` pools the per-record
///   decomposition sums (`Σ cargo / Σ tool` over records carrying
///   both); `None` + [`CARGO_SHARE_UNAVAILABLE_REASON`] when no
///   record is classifiable (pre-pc28 traces carry no `command`
///   fact — see `trace` module docs).
/// - `retry_rate` = mean of per-record [`trace_retry_rate`] over
///   records carrying one; `None` when none do.
///
/// Arms appear in first-seen record order; an arm with zero
/// records never appears. Empty input → empty list (honestly
/// nothing measured). The result serializes via serde and is
/// stamped into [`PilotReport::to_json`] under `efficiency`.
#[must_use]
pub fn efficiency_report(
    records: &[PilotRecord],
    prices: Option<&TokenPricesUsd>,
) -> Vec<ArmEfficiency> {
    let mut order: Vec<PilotArm> = Vec::new();
    for record in records {
        if !order.contains(&record.arm) {
            order.push(record.arm);
        }
    }
    order
        .iter()
        .map(|arm| {
            let arm_records: Vec<&PilotRecord> = records.iter().filter(|r| r.arm == *arm).collect();
            let sessions = arm_records.len();
            let verified_successes = arm_records.iter().filter(|r| r.passed).count();
            let sum_side = |pick: &dyn Fn(&PilotRecord) -> Option<u64>| -> Option<u64> {
                let mut any = false;
                let mut total = 0u64;
                for record in &arm_records {
                    if let Some(v) = pick(record) {
                        any = true;
                        total = total.saturating_add(v);
                    }
                }
                any.then_some(total)
            };
            let prompt_tokens = sum_side(&|r| r.prompt_tokens);
            let completion_tokens = sum_side(&|r| r.completion_tokens);
            let cache_read_tokens = sum_side(&|r| effective_cache_read(r));
            let cache_creation_tokens = sum_side(&|r| effective_cache_creation(r));
            let prompt_reporting_sessions = arm_records
                .iter()
                .filter(|r| r.prompt_tokens.is_some())
                .count();
            let completion_reporting_sessions = arm_records
                .iter()
                .filter(|r| r.completion_tokens.is_some())
                .count();
            let cache_reporting_sessions = arm_records
                .iter()
                .filter(|r| {
                    effective_cache_read(r).is_some() || effective_cache_creation(r).is_some()
                })
                .count();
            let total_tokens = match (prompt_tokens, completion_tokens) {
                (Some(p), Some(c)) => Some(p.saturating_add(c)),
                (Some(p), None) => Some(p),
                (None, Some(c)) => Some(c),
                (None, None) => None,
            };
            // PROV-5: per-success figures exist only under full
            // coverage — partial reporting would understate them.
            let full_token_coverage = sessions > 0
                && prompt_reporting_sessions == sessions
                && completion_reporting_sessions == sessions;
            let cache_read_reporting = arm_records
                .iter()
                .filter(|r| effective_cache_read(r).is_some())
                .count();
            let cache_creation_reporting = arm_records
                .iter()
                .filter(|r| effective_cache_creation(r).is_some())
                .count();
            let cache_coverage_consistent = (cache_read_reporting == 0
                || cache_read_reporting == sessions)
                && (cache_creation_reporting == 0 || cache_creation_reporting == sessions);
            let tokens_per_success = match (total_tokens, verified_successes) {
                (Some(total), successes) if successes > 0 && full_token_coverage => {
                    Some(total as f64 / successes as f64)
                }
                _ => None,
            };
            let prices_valid = prices.is_some_and(|p| {
                p.prompt_per_mtok.is_finite()
                    && p.completion_per_mtok.is_finite()
                    && p.cache_read_per_mtok.is_finite()
                    && p.cache_creation_per_mtok.is_finite()
                    && p.prompt_per_mtok >= 0.0
                    && p.completion_per_mtok >= 0.0
                    && p.cache_read_per_mtok >= 0.0
                    && p.cache_creation_per_mtok >= 0.0
            });
            let cost_per_success_usd = match (prices, verified_successes) {
                (Some(prices), successes)
                    if successes > 0
                        && full_token_coverage
                        && cache_coverage_consistent
                        && prices_valid =>
                {
                    let prompt_usd =
                        prompt_tokens.unwrap_or(0) as f64 / 1_000_000.0 * prices.prompt_per_mtok;
                    let completion_usd = completion_tokens.unwrap_or(0) as f64 / 1_000_000.0
                        * prices.completion_per_mtok;
                    let read_usd = cache_read_tokens.unwrap_or(0) as f64 / 1_000_000.0
                        * prices.cache_read_per_mtok;
                    let creation_usd = cache_creation_tokens.unwrap_or(0) as f64 / 1_000_000.0
                        * prices.cache_creation_per_mtok;
                    let total =
                        (prompt_usd + completion_usd + read_usd + creation_usd) / successes as f64;
                    total.is_finite().then_some(total)
                }
                _ => None,
            };
            let cache_read_share = match (
                cache_read_tokens,
                prompt_tokens,
                cache_creation_tokens,
                cache_reporting_sessions,
            ) {
                (Some(read), prompt, creation, reporting) if reporting > 0 => {
                    let denominator = prompt
                        .unwrap_or(0)
                        .saturating_add(read)
                        .saturating_add(creation.unwrap_or(0));
                    (denominator > 0).then_some(read as f64 / denominator as f64)
                }
                _ => None,
            };
            let (avg_steps, avg_wall_s) = if sessions == 0 {
                (0.0, 0.0)
            } else {
                let steps_sum: usize = arm_records.iter().map(|r| r.steps).sum();
                let wall_sum_ms: u64 = arm_records.iter().map(|r| r.wall_ms).sum();
                (
                    steps_sum as f64 / sessions as f64,
                    wall_sum_ms as f64 / sessions as f64 / 1_000.0,
                )
            };
            let mut cargo_sum: u64 = 0;
            let mut tool_sum: u64 = 0;
            let mut cargo_records = 0usize;
            let mut model_sum: Option<u64> = None;
            let mut tool_total: Option<u64> = None;
            let mut retry_rates: Vec<f64> = Vec::new();
            for record in &arm_records {
                let d = &record.efficiency.decomposition;
                if let Some(m) = d.model_latency_ms {
                    model_sum = Some(model_sum.unwrap_or(0).saturating_add(m));
                }
                if let (Some(cargo), Some(tool)) = (d.cargo_tool_latency_ms, d.tool_latency_ms) {
                    cargo_records += 1;
                    cargo_sum = cargo_sum.saturating_add(cargo);
                    tool_sum = tool_sum.saturating_add(tool);
                    tool_total = Some(tool_total.unwrap_or(0).saturating_add(tool));
                } else if let Some(tool) = d.tool_latency_ms {
                    tool_total = Some(tool_total.unwrap_or(0).saturating_add(tool));
                }
                if let Some(rate) = record.efficiency.retry_rate {
                    retry_rates.push(rate);
                }
            }
            let (cargo_share_of_tool_time, cargo_share_unavailable_reason) =
                if cargo_records > 0 && tool_sum > 0 {
                    (Some(cargo_sum as f64 / tool_sum as f64), None)
                } else {
                    (None, Some(CARGO_SHARE_UNAVAILABLE_REASON.to_owned()))
                };
            let retry_rate = if retry_rates.is_empty() {
                None
            } else {
                Some(retry_rates.iter().sum::<f64>() / retry_rates.len() as f64)
            };
            ArmEfficiency {
                arm: *arm,
                sessions,
                verified_successes,
                total_tokens,
                prompt_tokens,
                completion_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                prompt_reporting_sessions,
                completion_reporting_sessions,
                cache_reporting_sessions,
                tokens_per_success,
                cost_per_success_usd,
                cache_read_share,
                avg_steps,
                avg_wall_s,
                cargo_share_of_tool_time,
                cargo_share_unavailable_reason,
                retry_rate,
                model_latency_ms: model_sum,
                tool_latency_ms: tool_total,
            }
        })
        .collect()
}

/// Cache-read count of a record for aggregation: the pc28 split
/// field when present, else honest `None` (the combined
/// `cache_tokens` field is *not* split by guessing).
fn effective_cache_read(record: &PilotRecord) -> Option<u64> {
    record
        .cache_read_tokens
        .or(record.efficiency.cache_read_tokens)
}

/// Cache-creation count of a record (see [`effective_cache_read`]).
fn effective_cache_creation(record: &PilotRecord) -> Option<u64> {
    record
        .cache_creation_tokens
        .or(record.efficiency.cache_creation_tokens)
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
    /// McNemar exact two-sided p-value on the discordant pairs
    /// (Wave 4, additive): `b` = arm-pass/off-fail, `c` =
    /// arm-fail/off-pass; 1.0 when there are no discordant pairs.
    pub mcnemar_p_value: f64,
    /// Task-clustered paired bootstrap 95% CI lower bound on
    /// `mean_delta` (Wave 4, additive): resamples whole tasks
    /// (all seeds of a task together), SplitMix64-seeded like the
    /// suite bootstrap. Fewer than 2 tasks → full `[-1, 1]` range
    /// (PROV-21: no between-task variance exists to resample, and
    /// a `[mean, mean]` point would fake certainty).
    pub clustered_ci95_low: f64,
    /// Task-clustered paired bootstrap 95% CI upper bound.
    pub clustered_ci95_high: f64,
}

/// McNemar exact two-sided p-value for discordant counts
/// (`b` arm-only passes, `c` baseline-only passes): under the null
/// each discordant pair is a fair coin, so
/// `p = min(1, 2 · P(X ≤ min(b, c)))` with `X ~ Bin(b+c, 0.5)`.
/// No discordant pairs → 1.0 (no evidence either way).
///
/// PROV-21: computed k-anchored in log space (largest tail term via
/// `ln_gamma`, downward recurrence) — the old from-`0.5^n`
/// recurrence underflowed to p=0.0 for n≳1074 even for balanced
/// splits. Extreme one-sided splits still underflow to 0.0, which
/// is honest there (true p below ~1e-300).
#[must_use]
pub fn mcnemar_exact_p_value(b: usize, c: usize) -> f64 {
    let n = b + c;
    if n == 0 {
        return 1.0;
    }
    let k = b.min(c);
    let nf = n as f64;
    let kf = k as f64;
    let log_term_k = ln_gamma(nf + 1.0)
        - ln_gamma(kf + 1.0)
        - ln_gamma(nf - kf + 1.0)
        - nf * std::f64::consts::LN_2;
    // Relative terms t_i = term_i / term_k via downward recurrence
    // t_{i-1} = t_i * i / (n - i + 1), starting t_k = 1.
    let mut rel_sum = 1.0f64;
    let mut t = 1.0f64;
    for i in (1..=k).rev() {
        t *= i as f64 / (n - i + 1) as f64;
        rel_sum += t;
    }
    (2.0 * log_term_k.exp() * rel_sum).min(1.0)
}

/// Lanczos approximation of `ln Γ(x)` for `x > 0` (g = 7, n = 9
/// coefficients; ~1e-15 relative accuracy for x ≥ 1).
fn ln_gamma(x: f64) -> f64 {
    const C: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.5203681218851,
        -1259.1392167224028,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507343278686905,
        -0.13857109526572012,
        9.984_369_578_019_572e-6,
        1.5056327351493116e-7,
    ];
    if x < 0.5 {
        // Reflection formula.
        return std::f64::consts::PI.ln()
            - (std::f64::consts::PI * x).sin().ln()
            - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let mut a = C[0];
    let t = x + 7.5;
    for (i, c) in C.iter().enumerate().skip(1) {
        a += c / (x + i as f64);
    }
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + a.ln()
}

/// Task-clustered paired bootstrap 95% CI on the mean delta:
/// resamples whole tasks (every seed diff of a task travels
/// together) with a SplitMix64 stream seeded from `seed`, exactly
/// like [`bootstrap_ci`] but at task granularity. One task →
/// degenerate `[mean, mean]` (no between-task variance exists to
/// resample — honest, documented); empty → `[0, 0]`.
fn clustered_bootstrap_ci(
    by_task: &BTreeMap<String, Vec<f64>>,
    resamples: usize,
    seed: u64,
) -> (f64, f64) {
    if by_task.is_empty() {
        return (0.0, 0.0);
    }
    let tasks: Vec<&Vec<f64>> = by_task.values().collect();
    if tasks.len() == 1 {
        let mean = mean_score(tasks[0]);
        return (mean, mean);
    }
    let rounds = resamples.max(200);
    let mut rng = SplitMix64(seed);
    let mut means = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for _ in 0..tasks.len() {
            for diff in tasks[rng.below(tasks.len())] {
                sum += diff;
                count += 1;
            }
        }
        means.push(if count == 0 { 0.0 } else { sum / count as f64 });
    }
    means.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    (percentile(&means, 0.025), percentile(&means, 0.975))
}

/// Share of placebo sessions that must show ≥1 included lesson for
/// the batch placebo gate to pass (Wave 4 validity; R3B part 6: a
/// placebo that never injects is a second `off` arm).
pub const PLACEBO_INCLUSION_GATE: f64 = 0.80;

/// Per-arm leading-indicator share gate (Wave 4 validity; the
/// pre-existing ≥30% retrieval rule, now a batch-validity gate).
pub const LEADING_INDICATOR_GATE: f64 = 0.30;

/// Batch-validity verdict of a pilot report (Wave 4 item 7,
/// additive, report side only): the three pre-registered gates a
/// live batch must pass before any delta is interpretable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PilotValidity {
    /// Share of placebo records with ≥1 `included = true` lesson
    /// injection fact; `None` when the placebo arm has no records.
    pub placebo_inclusion_rate: Option<f64>,
    /// Placebo inclusion ≥ [`PLACEBO_INCLUSION_GATE`] (failed when
    /// the arm has no records).
    pub placebo_gate_passed: bool,
    /// Every non-`off` arm's leading indicator ≥
    /// [`LEADING_INDICATOR_GATE`] (failed when no treatment arm ran).
    pub leading_indicator_passed: bool,
    /// Share of all records reporting prompt tokens
    /// (`prompt_tokens.is_some()`); the gate needs full coverage.
    pub token_coverage: f64,
    /// All three gates passed.
    pub batch_valid: bool,
}

impl PilotValidity {
    /// Names of the failed gates, for the CLI `BATCH INVALID:` line.
    #[must_use]
    pub fn failed_gates(&self) -> Vec<&'static str> {
        let mut failed = Vec::new();
        if !self.placebo_gate_passed {
            failed.push("placebo_inclusion");
        }
        if !self.leading_indicator_passed {
            failed.push("leading_indicator");
        }
        if self.token_coverage < 1.0 {
            failed.push("token_coverage");
        }
        failed
    }
}

/// Compute the batch-validity verdict from records + leading
/// indicators (pure; see [`PilotValidity`] for the gate rules).
fn pilot_validity(records: &[PilotRecord], leading: &[LeadingIndicator]) -> PilotValidity {
    let placebo: Vec<&PilotRecord> = records
        .iter()
        .filter(|r| r.arm == PilotArm::Placebo)
        .collect();
    let placebo_inclusion_rate = if placebo.is_empty() {
        None
    } else {
        let with_included = placebo
            .iter()
            .filter(|r| {
                r.injections
                    .iter()
                    .any(|f| f.included && f.kind == "lesson")
            })
            .count();
        Some(with_included as f64 / placebo.len() as f64)
    };
    let placebo_gate_passed = placebo_inclusion_rate.is_some_and(|r| r >= PLACEBO_INCLUSION_GATE);
    let treatment: Vec<&LeadingIndicator> =
        leading.iter().filter(|l| l.arm != PilotArm::Off).collect();
    let leading_indicator_passed =
        !treatment.is_empty() && treatment.iter().all(|l| l.share >= LEADING_INDICATOR_GATE);
    let token_coverage = if records.is_empty() {
        0.0
    } else {
        records.iter().filter(|r| r.prompt_tokens.is_some()).count() as f64 / records.len() as f64
    };
    let batch_valid = placebo_gate_passed && leading_indicator_passed && token_coverage >= 1.0;
    PilotValidity {
        placebo_inclusion_rate,
        placebo_gate_passed,
        leading_indicator_passed,
        token_coverage,
        batch_valid,
    }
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
    /// Batch-validity verdict (Wave 4 item 7, additive; computed in
    /// the report builder from `records` + `leading_indicators`).
    pub validity: PilotValidity,
    /// Per-arm efficiency aggregates (pc28, additive; computed
    /// from `records` by [`efficiency_report`] with no price
    /// model — `cost_per_success_usd` stays honest `None` until a
    /// caller prices it). Arms with ≥1 record, first-seen order.
    pub efficiency: Vec<ArmEfficiency>,
    /// True when placebo ran as the byte-identical-off placeholder
    /// (no foreign lessons supplied; see [`PilotArm::Placebo`]).
    pub placebo_placeholder: bool,
    /// Sorted family wire labels that carried a seeded excerpt
    /// lesson into this pilot (pc26 trace arm; empty when the
    /// trace arm did not run or no family had a verified excerpt).
    /// Per-task seeding/missing notes ride in the records.
    pub trace_excerpt_families: Vec<String>,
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

    /// Efficiency aggregate for one arm, if it produced records
    /// (pc28; see [`efficiency_report`]).
    #[must_use]
    pub fn efficiency_for(&self, arm: PilotArm) -> Option<&ArmEfficiency> {
        self.efficiency.iter().find(|e| e.arm == arm)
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
            "trace_excerpt_families": self.trace_excerpt_families,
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
                        "cache_read": r.cache_read_tokens,
                        "cache_creation": r.cache_creation_tokens,
                    },
                    "wall_ms": r.wall_ms,
                    "config_hash": r.config_hash,
                    "eligible_lessons": r.eligible_lessons,
                    "included_lessons": r.included_lessons,
                    "injections": r.injections.iter().map(|f| {
                        serde_json::json!({
                            "lesson_id": f.lesson_id,
                            "included": f.included,
                            "kind": f.kind,
                            "step": f.step,
                        })
                    }).collect::<Vec<_>>(),
                    "order_index": r.order_index,
                    "arm_order": r.arm_order.iter().map(arm_json).collect::<Vec<_>>(),
                    "efficiency": {
                        "cache_read_tokens": r.efficiency.cache_read_tokens,
                        "cache_creation_tokens": r.efficiency.cache_creation_tokens,
                        "model_latency_ms": r.efficiency.decomposition.model_latency_ms,
                        "tool_latency_ms": r.efficiency.decomposition.tool_latency_ms,
                        "cargo_tool_latency_ms": r.efficiency.decomposition.cargo_tool_latency_ms,
                        "cargo_share_of_tool_time": r.efficiency.decomposition.cargo_share_of_tool_time,
                        "tool_dispatches": r.efficiency.decomposition.tool_dispatches,
                        "cargo_dispatches": r.efficiency.decomposition.cargo_dispatches,
                        "retry_rate": r.efficiency.retry_rate,
                    },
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
                    "mcnemar_p_value": d.mcnemar_p_value,
                    "clustered_ci95": [d.clustered_ci95_low, d.clustered_ci95_high],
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
            "validity": {
                "placebo_inclusion_rate": self.validity.placebo_inclusion_rate,
                "placebo_gate_passed": self.validity.placebo_gate_passed,
                "leading_indicator_passed": self.validity.leading_indicator_passed,
                "token_coverage": self.validity.token_coverage,
                "batch_valid": self.validity.batch_valid,
                "failed_gates": self.validity.failed_gates(),
            },
            "efficiency": self.efficiency.iter().map(|e| {
                serde_json::json!({
                    "arm": e.arm.as_str(),
                    "sessions": e.sessions,
                    "verified_successes": e.verified_successes,
                    "total_tokens": e.total_tokens,
                    "prompt_tokens": e.prompt_tokens,
                    "completion_tokens": e.completion_tokens,
                    "cache_read_tokens": e.cache_read_tokens,
                    "cache_creation_tokens": e.cache_creation_tokens,
                    "prompt_reporting_sessions": e.prompt_reporting_sessions,
                    "completion_reporting_sessions": e.completion_reporting_sessions,
                    "cache_reporting_sessions": e.cache_reporting_sessions,
                    "tokens_per_success": e.tokens_per_success,
                    "cost_per_success_usd": e.cost_per_success_usd,
                    "cache_read_share": e.cache_read_share,
                    "avg_steps": e.avg_steps,
                    "avg_wall_s": e.avg_wall_s,
                    "cargo_share_of_tool_time": e.cargo_share_of_tool_time,
                    "cargo_share_unavailable_reason": e.cargo_share_unavailable_reason,
                    "retry_rate": e.retry_rate,
                    "model_latency_ms": e.model_latency_ms,
                    "tool_latency_ms": e.tool_latency_ms,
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

/// Lesson injection facts of this session (Wave 4 item 6): every
/// `kind = lesson` row of the session's injection log as a
/// [`PilotInjectionFact`]. Errors degrade to empty (facts are never
/// fabricated from the store).
fn injection_lesson_facts(store: &SessionStore, session_id: &str) -> Vec<PilotInjectionFact> {
    let Ok(rows) = store.turn_injections(session_id) else {
        return Vec::new();
    };
    rows.iter()
        .filter(|r| r.kind == "lesson")
        .map(|r| PilotInjectionFact {
            lesson_id: r.item_id.clone(),
            included: r.included,
            kind: r.kind.clone(),
            step: r.step,
        })
        .collect()
}

/// Distinct lesson ids from injection facts:
/// `(eligible, included)` = all ids / those with an
/// `included = true` fact.
fn injection_lesson_counts(facts: &[PilotInjectionFact]) -> (usize, usize) {
    let mut eligible: BTreeSet<&str> = BTreeSet::new();
    let mut included: BTreeSet<&str> = BTreeSet::new();
    for fact in facts {
        eligible.insert(fact.lesson_id.as_str());
        if fact.included {
            included.insert(fact.lesson_id.as_str());
        }
    }
    (eligible.len(), included.len())
}

/// T35: a trace-arm excerpt becomes natural-language guidance
/// at seeding (each excerpt line's action prefix only — never
/// its `→ ok: …` result echo), so the shared validator admits
/// it like every other non-force writer.
fn trace_guidance_text(excerpt: &str) -> String {
    let mut actions: Vec<String> = Vec::new();
    for line in excerpt.lines() {
        let action = line
            .split('\u{2192}')
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !action.is_empty() && !actions.contains(&action) {
            actions.push(action);
        }
    }
    if actions.is_empty() {
        return excerpt.to_owned();
    }
    format!(
        "When this task is attempted, follow the verified steps {} \
         instead of exploring broadly first.",
        actions.join(", ")
    )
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

/// [`seed_lessons`] behind the pc26 `k <= 2` seeding guardrail
/// ([`PILOT_SEED_PER_SCOPE_CAP`]): at most 2 lessons per scope
/// glob are seeded; a truncation is disclosed in the run note,
/// never silent.
fn seed_lessons_capped(
    store: &std::sync::Mutex<MemoryStore>,
    lessons: &[Lesson],
    arm_label: &str,
    notes: &mut Vec<String>,
) {
    let capped = capped_seed_lessons(lessons, PILOT_SEED_PER_SCOPE_CAP);
    if capped.len() < lessons.len() {
        notes.push(format!(
            "{arm_label} lesson seeding capped at {PILOT_SEED_PER_SCOPE_CAP} per scope \
             ({} -> {} lessons; pc26 k<=2 guardrail)",
            lessons.len(),
            capped.len()
        ));
    }
    seed_lessons(store, &capped, arm_label, notes);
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
    trace_lessons_by_family: &TraceLessonsByFamily,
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
    // PROV-14: fresh private random-suffix data dir.
    let data_dir = crate::scenario::fresh_temp_dir(&format!(
        "pc-eval-pilot-data-{}-{seq}-{}-{}-seed{seed}",
        std::process::id(),
        sanitize_tag(&task.id),
        arm.as_str()
    ))
    .unwrap_or_else(|| {
        std::env::temp_dir().join(format!(
            "pc-eval-pilot-data-{}-{seq}-{}-{}-seed{seed}",
            std::process::id(),
            sanitize_tag(&task.id),
            arm.as_str()
        ))
    });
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
    let mut injection_facts: Vec<PilotInjectionFact> = Vec::new();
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
                    seed_lessons_capped(&memory_store, &opts.frozen_lessons, "frozen", &mut notes)
                }
                PilotArm::Placebo if placebo_supplied => {
                    // pc24: placebo lessons are seeded forced +
                    // token-matched to the frozen pool, so the
                    // scope/probation gates cannot silently turn
                    // this arm into a second `off` (the pre-pc24
                    // large-pilot failure: 0 foreign inclusions).
                    // Budget, stale-scope and trigger gates still
                    // apply in the agent (see lessons "Force").
                    // pc26: the k<=2 seeding guardrail caps the
                    // seeded set at 2 per scope on top.
                    let matched =
                        token_matched_placebo_lessons(&opts.placebo_lessons, &opts.frozen_lessons);
                    let capped = capped_seed_lessons(&matched, PILOT_SEED_PER_SCOPE_CAP);
                    notes.push(format!(
                        "placebo force: seeded {} token-matched force lesson(s) \
                         (force=true; scope+probation bypassed, \
                         budget/stale/trigger still apply; pc26 seeding cap \
                         {PILOT_SEED_PER_SCOPE_CAP}/scope: {} matched)",
                        capped.len(),
                        matched.len()
                    ));
                    seed_lessons(&memory_store, &capped, "placebo", &mut notes)
                }
                PilotArm::Trace => {
                    // pc26: exactly ONE excerpt lesson for THIS
                    // task's family (family-keyed map — no pooled
                    // cross-family seeding), enforced unforced +
                    // capped at seeding even if the caller handed
                    // over a longer/forced lesson.
                    match taskbank_task_for_scorer(&task.scorer) {
                        Some(bank_task) => {
                            let family = bank_task.family;
                            match trace_lessons_by_family.get(family.as_str()) {
                                Some(lesson) => {
                                    let mut seeded = lesson.clone();
                                    seeded.force = false;
                                    seeded.text = trace_guidance_text(&seeded.text);
                                    if seeded.text.chars().count() > TRACE_EXCERPT_CHAR_CAP {
                                        seeded.text =
                                            take_chars(&seeded.text, TRACE_EXCERPT_CHAR_CAP);
                                        notes.push(format!(
                                            "trace: excerpt text capped at \
                                             {TRACE_EXCERPT_CHAR_CAP} chars at seeding"
                                        ));
                                    }
                                    notes.push(format!(
                                        "trace: seeded 1 excerpt lesson for family {} \
                                         (scope={:?} trigger=task_start \
                                         verified_outcome={} force=false; read-only)",
                                        family.as_str(),
                                        seeded.scope_glob,
                                        seeded.provenance.verified_outcome
                                    ));
                                    seed_lessons(&memory_store, &[seeded], "trace", &mut notes);
                                }
                                None => notes.push(format!(
                                    "trace: no excerpt for family {} (no verified train \
                                     episode) — trace arm runs against an empty \
                                     read-only store for this task",
                                    family.as_str()
                                )),
                            }
                        }
                        None => notes.push(format!(
                            "trace: task scorer {} resolves to no task-bank family \
                             — no excerpt seeded (empty read-only store)",
                            task.scorer
                        )),
                    }
                }
                PilotArm::Oracle => {
                    // pc26: exactly ONE hand-written lesson for
                    // THIS task's family, same seeding discipline
                    // as trace (per-task, read-only).
                    match taskbank_task_for_scorer(&task.scorer) {
                        Some(bank_task) => {
                            let family = bank_task.family;
                            notes.push(format!(
                                "oracle: seeded 1 hand-written lesson for family {} \
                                 (read-only)",
                                family.as_str()
                            ));
                            seed_lessons(
                                &memory_store,
                                &[oracle_lesson(family)],
                                "oracle",
                                &mut notes,
                            );
                        }
                        None => notes.push(format!(
                            "oracle: task scorer {} resolves to no task-bank family \
                             — no oracle lesson seeded (empty read-only store)",
                            task.scorer
                        )),
                    }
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
                // PROV-11: per-run deadline; a timeout is scored as
                // a failed run (traces preserved) instead of
                // hanging the budgeted pilot indefinitely.
                let turn_deadline = crate::scenario::turn_timeout();
                let outcome = tokio::time::timeout(
                    turn_deadline,
                    agent.run_turn(&mut history, task.prompt.clone(), &ctx),
                )
                .await;
                wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                traces = recorder.finish();
                let (s, p, note) = match &outcome {
                    Ok(Ok(out)) => {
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
                    Ok(Err(e)) => score_turn(
                        &resolved,
                        &root,
                        &history,
                        "",
                        &[],
                        false,
                        cfg.guardrails.max_repeats,
                        Some(e.to_string()),
                    ),
                    Err(_) => score_turn(
                        &resolved,
                        &root,
                        &history,
                        "",
                        &[],
                        false,
                        cfg.guardrails.max_repeats,
                        Some(format!("turn timeout after {}s", turn_deadline.as_secs())),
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
            injection_facts = injection_lesson_facts(&session_store, &session_id);
            (eligible, included) = injection_lesson_counts(&injection_facts);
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
    //
    // Cache split (additive pc28): the outcome usage carries read
    // and creation separately (`cache_read_input_tokens` /
    // `cache_creation_input_tokens`, gated by
    // `cache_turns_reported`), so both halves land on the record
    // (`cache_read_tokens` / `cache_creation_tokens`) beside the
    // combined `cache_tokens`. The Err-path fallback sums the
    // trace fields the same way. Turn decomposition + retry rate
    // (pc28) come from the trace records via `trace.rs`.
    let decomposition = turn_decomposition(&traces);
    let retry_rate = trace_retry_rate(&traces);
    let (prompt_tokens, completion_tokens, cache_tokens, cache_read_tokens, cache_creation_tokens) =
        match outcome_usage {
            Some(usage) if usage.turns_reported > 0 => {
                let trace_prompt = sum_token(&traces, |t| t.input_tokens);
                let trace_completion = sum_token(&traces, |t| t.output_tokens);
                let cache_reported = usage.cache_turns_reported > 0;
                (
                    (usage.prompt_tokens > 0 || trace_prompt.is_some())
                        .then_some(usage.prompt_tokens),
                    (usage.completion_tokens > 0 || trace_completion.is_some())
                        .then_some(usage.completion_tokens),
                    cache_reported.then_some(
                        usage
                            .cache_read_input_tokens
                            .saturating_add(usage.cache_creation_input_tokens),
                    ),
                    cache_reported.then_some(usage.cache_read_input_tokens),
                    cache_reported.then_some(usage.cache_creation_input_tokens),
                )
            }
            _ => (
                sum_token(&traces, |t| t.input_tokens),
                sum_token(&traces, |t| t.output_tokens),
                sum_token(&traces, |t| t.cached_input_tokens),
                sum_token(&traces, |t| t.cached_input_tokens),
                sum_token(&traces, |t| t.cache_creation_tokens),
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
        cache_read_tokens,
        cache_creation_tokens,
        wall_ms,
        config_hash,
        eligible_lessons: eligible,
        included_lessons: included,
        order_index,
        arm_order,
        note: (!notes.is_empty()).then(|| notes.join("; ")),
        efficiency: RecordEfficiency {
            cache_read_tokens,
            cache_creation_tokens,
            decomposition,
            retry_rate,
        },
        injections: injection_facts,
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
        // Wave 4 stats: McNemar discordant split + per-task diffs
        // for the task-clustered bootstrap.
        let mut arm_only = 0usize;
        let mut base_only = 0usize;
        let mut by_task: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        for (key, arm_ok) in &treatment {
            let Some(off_ok) = off.get(key) else {
                continue;
            };
            let diff = f64::from(*arm_ok) - f64::from(*off_ok);
            if diff != 0.0 {
                discordant += 1;
            }
            if *arm_ok && !*off_ok {
                arm_only += 1;
            } else if !*arm_ok && *off_ok {
                base_only += 1;
            }
            arm_passed += usize::from(*arm_ok);
            base_passed += usize::from(*off_ok);
            by_task.entry(key.0.clone()).or_default().push(diff);
            diffs.push(diff);
        }
        let pairs = diffs.len();
        let discriminant = u64::from(arm as u8);
        // PROV-21: degenerate data gets the widest honest bounds
        // (diffs lie in [-1, 1]), never a certainty-looking
        // [x, x] or [0, 0]; pairs == 0 additionally stamps a note.
        let (lo, hi) = if pairs < 2 {
            (-1.0, 1.0)
        } else {
            bootstrap_ci(&diffs, resamples, bootstrap_seed ^ (discriminant + 1))
        };
        let (cl_lo, cl_hi) = if by_task.len() < 2 {
            (-1.0, 1.0)
        } else {
            clustered_bootstrap_ci(&by_task, resamples, bootstrap_seed ^ (discriminant + 101))
        };
        if pairs == 0 {
            notes.push(format!(
                "paired delta {} vs off: no complete pairs (no data; CI is the full [-1, 1] range)",
                arm.as_str()
            ));
        }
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
            mcnemar_p_value: mcnemar_exact_p_value(arm_only, base_only),
            clustered_ci95_low: cl_lo,
            clustered_ci95_high: cl_hi,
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
/// must be pre-selected by the caller. pc26 adds `trace`
/// (exactly one family-keyed excerpt lesson per task, see
/// [`run_pilot_paired_budgeted_with_trace`]) and `oracle`
/// (exactly one hand-written family lesson per task); both are
/// opt-in arms and never part of [`PilotArm::all`].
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
    let empty_trace = TraceLessonsByFamily::new();
    run_pilot_paired_inner(tasks, opts, &empty_trace, tools, cfg, make_provider, 0, 0)
        .await
        .0
}

/// [`run_pilot_paired`] with family-keyed trace excerpt lessons
/// for the `trace` arm (pc26): `trace_lessons_by_family` maps a
/// task-bank family wire label to that family's single excerpt
/// lesson ([`trace_lesson_from_train_excerpt`]); a trace run
/// seeds exactly the lesson of its own task's family (or nothing,
/// honestly noted, when the family has none). Kept as a separate
/// parameter (not a [`PilotOpts`] field) so existing `PilotOpts`
/// literals keep compiling unchanged.
pub async fn run_pilot_paired_with_trace<F>(
    tasks: &[SuiteTask],
    opts: &PilotOpts,
    trace_lessons_by_family: &TraceLessonsByFamily,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    make_provider: F,
) -> PilotReport
where
    F: Fn(&SuiteTask, PilotArm, u64) -> Arc<dyn Provider>,
{
    run_pilot_paired_inner(
        tasks,
        opts,
        trace_lessons_by_family,
        tools,
        cfg,
        make_provider,
        0,
        0,
    )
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
    /// Cumulative tokens: `budget_used_before` (e.g. train-phase
    /// spend) plus every record produced here. Counts prompt +
    /// completion + cache read/creation (PROV-3). A record with
    /// an unreported prompt or completion side is unknown usage:
    /// under a cap it stops the pilot (`budget_exceeded`) instead
    /// of counting as 0 spend.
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
    let empty_trace = TraceLessonsByFamily::new();
    run_pilot_paired_inner(
        tasks,
        opts,
        &empty_trace,
        tools,
        cfg,
        make_provider,
        budget_tokens,
        budget_used_before,
    )
    .await
}

/// [`run_pilot_paired_budgeted`] plus the family-keyed trace
/// lessons (pc26; see [`run_pilot_paired_with_trace`] for why the
/// map travels as its own parameter). Budget semantics are
/// identical: the cap is checked after every run, train-phase
/// spend passed as `budget_used_before` counts from the start.
#[allow(clippy::too_many_arguments)]
pub async fn run_pilot_paired_budgeted_with_trace<F>(
    tasks: &[SuiteTask],
    opts: &PilotOpts,
    trace_lessons_by_family: &TraceLessonsByFamily,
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
        trace_lessons_by_family,
        tools,
        cfg,
        make_provider,
        budget_tokens,
        budget_used_before,
    )
    .await
}

/// Budget tokens of one pilot record (PROV-3): prompt plus
///   completion plus cache read/creation (reported cache sides;
///   unreported cache contributes 0). `None` when prompt or
///   completion is unreported — unknown usage, which a budgeted
///   pilot must treat as budget exceeded rather than 0 spend.
fn pilot_record_budget_tokens(record: &PilotRecord) -> Option<u64> {
    let prompt = record.prompt_tokens?;
    let completion = record.completion_tokens?;
    Some(
        prompt
            .saturating_add(completion)
            .saturating_add(effective_cache_read(record).unwrap_or(0))
            .saturating_add(effective_cache_creation(record).unwrap_or(0)),
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_pilot_paired_inner<F>(
    tasks: &[SuiteTask],
    opts: &PilotOpts,
    trace_lessons_by_family: &TraceLessonsByFamily,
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
    let mut budget_unknown_usage = false;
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
                    trace_lessons_by_family,
                    &tools,
                    &cfg,
                    &make_provider,
                    order_index,
                    arm_order.clone(),
                )
                .await;
                // PROV-3: unknown usage (a missing prompt/completion
                // side) fails closed under a cap; cache tokens count.
                match pilot_record_budget_tokens(&record) {
                    Some(n) => budget_used = budget_used.saturating_add(n),
                    None if budget_tokens > 0 => budget_unknown_usage = true,
                    None => {}
                }
                let stop_unknown = budget_unknown_usage;
                records.push(record);
                if stop_unknown || (budget_tokens > 0 && budget_used > budget_tokens) {
                    budget_exceeded = true;
                    break 'outer;
                }
            }
        }
    }
    let (deltas, mut notes) = paired_deltas(&records, &arms, resamples, opts.bootstrap_seed);
    if budget_exceeded {
        if budget_unknown_usage {
            notes.push(format!(
                "budget_exceeded: a record reported no prompt/completion usage \
                 (unknown spend, cap {budget_tokens}); pilot stopped early \
                 after {} record(s) with cumulative known tokens {budget_used}",
                records.len()
            ));
        } else {
            notes.push(format!(
                "budget_exceeded: cumulative prompt+completion+cache tokens {budget_used} \
                 exceeded cap {budget_tokens} after {} record(s); pilot stopped early",
                records.len()
            ));
        }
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
    if arms.contains(&PilotArm::Trace) {
        if trace_lessons_by_family.is_empty() {
            notes.push(
                "trace arm: no excerpt lessons supplied (empty family map) — every \
                 trace run is the honest empty read-only arm; see record notes"
                    .to_owned(),
            );
        } else {
            notes.push(format!(
                "trace arm: excerpt lessons for {} familie(s): {} \
                 (exactly 1 seeded per task of that family, read-only, \
                 force=false; tasks of other families run the honest \
                 empty trace arm — see record notes)",
                trace_lessons_by_family.len(),
                trace_lessons_by_family
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
    }
    let leading = leading_indicators(&records, &arms);
    let validity = pilot_validity(&records, &leading);
    let efficiency = efficiency_report(&records, None);
    let trace_excerpt_families: Vec<String> = if arms.contains(&PilotArm::Trace) {
        trace_lessons_by_family.keys().cloned().collect()
    } else {
        Vec::new()
    };
    (
        PilotReport {
            provider_label: opts.provider_label.clone(),
            arms,
            seeds: opts.seeds.clone(),
            order_seed: opts.order_seed,
            bootstrap_resamples: resamples,
            bootstrap_seed: opts.bootstrap_seed,
            leading_indicators: leading,
            validity,
            efficiency,
            records,
            deltas,
            placebo_placeholder,
            trace_excerpt_families,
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
    ///
    /// Never panics: a serialization failure on this plain-data
    /// value falls back to the empty JSON object.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&self.to_json()).unwrap_or_else(|_| "{}".to_owned())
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
        // Additive pc28 split: both halves land separately.
        assert_eq!(record.cache_read_tokens, Some(7), "{record:?}");
        assert_eq!(record.cache_creation_tokens, Some(3), "{record:?}");
        // PROV-3: budget counts prompt+completion+cache (100+20+7+3).
        assert_eq!(outcome.budget_used, 130, "{outcome:?}");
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
        assert_eq!(record.cache_read_tokens, None, "{record:?}");
        assert_eq!(record.cache_creation_tokens, None, "{record:?}");
        assert_eq!(outcome.budget_used, 0, "{outcome:?}");
        assert!(!outcome.budget_exceeded, "{outcome:?}");
    }

    #[tokio::test]
    async fn pilot_budget_unknown_usage_stops_the_pilot() {
        // PROV-3 regression: a usage-less provider under a cap must
        // stop after the first record (unknown spend), never run
        // the whole pilot at budget_used=0.
        let task = manifest_task();
        let factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            Arc::new(UsageFakeProvider::new(None, None))
        };
        let (report, outcome) = run_pilot_paired_budgeted(
            std::slice::from_ref(&task),
            &off_opts(vec![1, 2, 3]),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            factory,
            1_000_000,
            0,
        )
        .await;
        assert_eq!(report.records.len(), 1, "{:?}", report.records);
        assert!(outcome.budget_exceeded, "{outcome:?}");
        assert!(
            report.notes.iter().any(|n| n.contains("unknown spend")),
            "notes must disclose unknown-usage stop: {:?}",
            report.notes
        );
        // Helper semantics: missing side -> None; cache counts.
        let rec = efficiency_record(
            PilotArm::Off,
            1,
            true,
            (Some(100), Some(20), Some(7), Some(3)),
            1,
            10,
        );
        assert_eq!(pilot_record_budget_tokens(&rec), Some(130));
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
        // This provider reports no cache usage: 100+20.
        assert_eq!(outcome.budget_used, 120, "{outcome:?}");
        assert!(outcome.budget_exceeded, "{outcome:?}");
    }

    fn efficiency_record(
        arm: PilotArm,
        seed: u64,
        passed: bool,
        tokens: (Option<u64>, Option<u64>, Option<u64>, Option<u64>),
        steps: usize,
        wall_ms: u64,
    ) -> PilotRecord {
        let (prompt, completion, cache_read, cache_creation) = tokens;
        PilotRecord {
            task: "task-x".to_owned(),
            arm,
            seed,
            passed,
            score: f64::from(passed),
            steps,
            prompt_tokens: prompt,
            completion_tokens: completion,
            cache_tokens: match (cache_read, cache_creation) {
                (Some(r), Some(c)) => Some(r + c),
                (Some(r), None) => Some(r),
                (None, Some(c)) => Some(c),
                (None, None) => None,
            },
            cache_read_tokens: cache_read,
            cache_creation_tokens: cache_creation,
            wall_ms,
            config_hash: "cfg".to_owned(),
            eligible_lessons: 0,
            included_lessons: 0,
            order_index: 0,
            arm_order: PilotArm::all().to_vec(),
            note: None,
            efficiency: RecordEfficiency {
                cache_read_tokens: cache_read,
                cache_creation_tokens: cache_creation,
                ..RecordEfficiency::default()
            },
            injections: Vec::new(),
        }
    }

    #[test]
    fn efficiency_report_empty_input_is_empty() {
        assert!(efficiency_report(&[], None).is_empty());
    }

    #[test]
    fn efficiency_report_tokens_per_success_and_zero_success_none() {
        // 2 passed of 3: total (120+30) => 150/2 = 75 per success.
        let records = vec![
            efficiency_record(
                PilotArm::Off,
                1,
                true,
                (Some(100), Some(20), None, None),
                4,
                1_000,
            ),
            efficiency_record(
                PilotArm::Off,
                2,
                false,
                (Some(10), Some(5), None, None),
                2,
                500,
            ),
            efficiency_record(
                PilotArm::Off,
                3,
                true,
                (Some(10), Some(5), None, None),
                6,
                1_500,
            ),
            // Other arm, zero successes: tokens exist, per-success
            // cost must stay honest None (never total/max(1,0)).
            efficiency_record(
                PilotArm::Frozen,
                1,
                false,
                (Some(50), Some(10), None, None),
                3,
                700,
            ),
        ];
        let report = efficiency_report(&records, None);
        assert_eq!(report.len(), 2, "{report:?}");
        let off = report
            .iter()
            .find(|e| e.arm == PilotArm::Off)
            .expect("off row");
        assert_eq!(off.sessions, 3);
        assert_eq!(off.verified_successes, 2);
        assert_eq!(off.total_tokens, Some(150));
        assert_eq!(off.tokens_per_success, Some(75.0), "{off:?}");
        assert_eq!(off.cost_per_success_usd, None, "no price model: {off:?}");
        assert!((off.avg_steps - 4.0).abs() < 1e-12, "{off:?}");
        assert!((off.avg_wall_s - 1.0).abs() < 1e-12, "{off:?}");
        let frozen = report
            .iter()
            .find(|e| e.arm == PilotArm::Frozen)
            .expect("frozen row");
        assert_eq!(frozen.verified_successes, 0);
        assert_eq!(frozen.total_tokens, Some(60));
        assert_eq!(frozen.tokens_per_success, None, "{frozen:?}");
        assert_eq!(frozen.cost_per_success_usd, None, "{frozen:?}");
        // JSON-serializable (additive report stamping relies on it).
        // The derived `PilotArm` serde wire uses variant names.
        let json = serde_json::to_value(&report).expect("serializes");
        assert_eq!(json[0]["arm"], "Off");
        assert_eq!(json[0]["tokens_per_success"], 75.0);
        assert_eq!(json[1]["tokens_per_success"], serde_json::Value::Null);
    }

    #[test]
    fn efficiency_report_cost_per_success_only_with_prices() {
        let records = vec![
            efficiency_record(
                PilotArm::Off,
                1,
                true,
                (Some(1_000_000), Some(500_000), Some(200_000), Some(100_000)),
                1,
                10,
            ),
            efficiency_record(
                PilotArm::Off,
                2,
                true,
                // PROV-5: full cache coverage (reported zeros) so
                // the priced figure is not understated by a
                // silently-missing side.
                (Some(1_000_000), Some(500_000), Some(0), Some(0)),
                1,
                10,
            ),
        ];
        let prices = TokenPricesUsd {
            prompt_per_mtok: 3.0,
            completion_per_mtok: 15.0,
            cache_read_per_mtok: 0.3,
            cache_creation_per_mtok: 3.75,
        };
        let row = &efficiency_report(&records, Some(&prices))[0];
        // prompt 2M*3 + completion 1M*15 + read 0.2M*0.3 +
        // creation 0.1M*3.75 = 6 + 15 + 0.06 + 0.375 = 21.435 / 2.
        let expected = 21.435 / 2.0;
        let got = row.cost_per_success_usd.expect("priced");
        assert!(
            (got - expected).abs() < 1e-9,
            "got {got} want {expected}: {row:?}"
        );
        // Without a price model the dollar figure stays None even
        // though tokens are known.
        let row = &efficiency_report(&records, None)[0];
        assert_eq!(row.cost_per_success_usd, None, "{row:?}");
        assert_eq!(row.tokens_per_success, Some(3_000_000.0 / 2.0), "{row:?}");
    }

    #[test]
    fn efficiency_report_partial_coverage_and_bad_prices_yield_no_dollar_figure() {
        // PROV-5 regression: 1 of 2 records reporting tokens must
        // not produce a tiny-but-Some cost per success.
        let prices = TokenPricesUsd {
            prompt_per_mtok: 3.0,
            completion_per_mtok: 15.0,
            cache_read_per_mtok: 0.3,
            cache_creation_per_mtok: 3.75,
        };
        let records = vec![
            efficiency_record(
                PilotArm::Off,
                1,
                true,
                (Some(1_000_000), Some(500_000), None, None),
                1,
                10,
            ),
            efficiency_record(PilotArm::Off, 2, true, (None, None, None, None), 1, 10),
        ];
        let row = &efficiency_report(&records, Some(&prices))[0];
        assert_eq!(row.cost_per_success_usd, None, "{row:?}");
        assert_eq!(row.tokens_per_success, None, "{row:?}");
        assert_eq!(row.prompt_reporting_sessions, 1);
        // Invalid prices (negative/NaN) never produce a figure,
        // even under full coverage.
        let full = vec![
            efficiency_record(
                PilotArm::Off,
                1,
                true,
                (Some(100), Some(10), Some(0), Some(0)),
                1,
                10,
            ),
            efficiency_record(
                PilotArm::Off,
                2,
                true,
                (Some(100), Some(10), Some(0), Some(0)),
                1,
                10,
            ),
        ];
        let bad = TokenPricesUsd {
            prompt_per_mtok: -3.0,
            ..prices
        };
        assert_eq!(
            efficiency_report(&full, Some(&bad))[0].cost_per_success_usd,
            None
        );
        let nan = TokenPricesUsd {
            completion_per_mtok: f64::NAN,
            ..prices
        };
        assert_eq!(
            efficiency_report(&full, Some(&nan))[0].cost_per_success_usd,
            None
        );
    }

    #[test]
    fn efficiency_report_cache_share_none_and_present() {
        // No cache reporting anywhere: share None, counts None.
        let records = vec![efficiency_record(
            PilotArm::Off,
            1,
            true,
            (Some(100), Some(10), None, None),
            1,
            10,
        )];
        let row = &efficiency_report(&records, None)[0];
        assert_eq!(row.cache_read_tokens, None, "{row:?}");
        assert_eq!(row.cache_creation_tokens, None, "{row:?}");
        assert_eq!(row.cache_reporting_sessions, 0, "{row:?}");
        assert_eq!(row.cache_read_share, None, "{row:?}");

        // Reported: read 800 / (prompt 100 + read 800 + creation 50).
        let records = vec![efficiency_record(
            PilotArm::Off,
            1,
            true,
            (Some(100), Some(10), Some(800), Some(50)),
            1,
            10,
        )];
        let row = &efficiency_report(&records, None)[0];
        assert_eq!(row.cache_read_tokens, Some(800), "{row:?}");
        assert_eq!(row.cache_creation_tokens, Some(50), "{row:?}");
        assert_eq!(row.cache_reporting_sessions, 1, "{row:?}");
        let share = row.cache_read_share.expect("share present");
        assert!(
            (share - 800.0 / 950.0).abs() < 1e-12,
            "share {share}: {row:?}"
        );
    }

    #[test]
    fn efficiency_report_unreported_sides_stay_none() {
        // Provider reported nothing: every token figure None,
        // per-success None even with successes present.
        let records = vec![efficiency_record(
            PilotArm::Off,
            1,
            true,
            (None, None, None, None),
            2,
            100,
        )];
        let prices = TokenPricesUsd {
            prompt_per_mtok: 3.0,
            completion_per_mtok: 15.0,
            cache_read_per_mtok: 0.3,
            cache_creation_per_mtok: 3.75,
        };
        let row = &efficiency_report(&records, Some(&prices))[0];
        assert_eq!(row.total_tokens, None, "{row:?}");
        assert_eq!(row.prompt_tokens, None, "{row:?}");
        assert_eq!(row.completion_tokens, None, "{row:?}");
        assert_eq!(row.tokens_per_success, None, "{row:?}");
        assert_eq!(row.cost_per_success_usd, None, "{row:?}");
    }

    #[test]
    fn efficiency_report_cargo_share_from_tool_facts() {
        let decomp = |cargo: Option<u64>, tool: Option<u64>| TurnDecomposition {
            model_latency_ms: Some(10),
            tool_latency_ms: tool,
            cargo_tool_latency_ms: cargo,
            cargo_share_of_tool_time: None,
            tool_dispatches: 2,
            cargo_dispatches: 1,
        };
        let mut with_cargo = efficiency_record(
            PilotArm::Off,
            1,
            true,
            (Some(10), Some(1), None, None),
            2,
            100,
        );
        with_cargo.efficiency.decomposition = decomp(Some(900), Some(1_300));
        with_cargo.efficiency.retry_rate = Some(0.5);
        let mut classifiable_no_cargo = efficiency_record(
            PilotArm::Off,
            2,
            false,
            (Some(10), Some(1), None, None),
            2,
            100,
        );
        classifiable_no_cargo.efficiency.decomposition = decomp(Some(0), Some(700));
        // Pre-pc28 shape: tool time recorded, cargo unclassifiable.
        let mut unclassifiable = efficiency_record(
            PilotArm::Frozen,
            1,
            false,
            (Some(10), Some(1), None, None),
            2,
            100,
        );
        unclassifiable.efficiency.decomposition = decomp(None, Some(400));

        let report = efficiency_report(&[with_cargo, classifiable_no_cargo, unclassifiable], None);
        let off = report
            .iter()
            .find(|e| e.arm == PilotArm::Off)
            .expect("off row");
        // Pooled: (900 + 0) / (1300 + 700) = 0.45.
        let share = off.cargo_share_of_tool_time.expect("share pooled");
        assert!((share - 0.45).abs() < 1e-12, "share {share}: {off:?}");
        assert_eq!(off.cargo_share_unavailable_reason, None, "{off:?}");
        assert_eq!(off.tool_latency_ms, Some(2_000), "{off:?}");
        assert_eq!(off.model_latency_ms, Some(20), "{off:?}");
        assert_eq!(off.retry_rate, Some(0.5), "{off:?}");

        let frozen = report
            .iter()
            .find(|e| e.arm == PilotArm::Frozen)
            .expect("frozen row");
        assert_eq!(frozen.cargo_share_of_tool_time, None, "{frozen:?}");
        assert_eq!(
            frozen.cargo_share_unavailable_reason.as_deref(),
            Some(CARGO_SHARE_UNAVAILABLE_REASON),
            "{frozen:?}"
        );
        assert_eq!(frozen.retry_rate, None, "{frozen:?}");
    }

    #[test]
    fn pilot_report_json_carries_efficiency_per_arm() {
        // End-to-end additive stamping: a real (fake) pilot run's
        // report JSON gains the `efficiency` array; the off arm's
        // row reflects the outcome-reported tokens.
        // (Executed via the async test below pattern-wise; here we
        // stamp a hand-built report to pin the JSON shape cheaply.)
        let records = vec![efficiency_record(
            PilotArm::Off,
            1,
            true,
            (Some(100), Some(20), Some(7), Some(3)),
            2,
            250,
        )];
        let report = PilotReport {
            provider_label: "fake".to_owned(),
            arms: vec![PilotArm::Off],
            seeds: vec![1],
            order_seed: 42,
            bootstrap_resamples: 200,
            bootstrap_seed: 42,
            records,
            deltas: Vec::new(),
            leading_indicators: Vec::new(),
            validity: PilotValidity {
                placebo_inclusion_rate: None,
                placebo_gate_passed: false,
                leading_indicator_passed: false,
                token_coverage: 0.0,
                batch_valid: false,
            },
            efficiency: efficiency_report(
                &[efficiency_record(
                    PilotArm::Off,
                    1,
                    true,
                    (Some(100), Some(20), Some(7), Some(3)),
                    2,
                    250,
                )],
                None,
            ),
            placebo_placeholder: false,
            trace_excerpt_families: Vec::new(),
            notes: Vec::new(),
        };
        let json = report.to_json();
        let rows = json["efficiency"].as_array().expect("efficiency array");
        assert_eq!(rows.len(), 1, "{json}");
        assert_eq!(rows[0]["arm"], "off");
        assert_eq!(rows[0]["verified_successes"], 1);
        assert_eq!(rows[0]["tokens_per_success"], 120.0);
        assert_eq!(rows[0]["cost_per_success_usd"], serde_json::Value::Null);
        let share = rows[0]["cache_read_share"].as_f64().expect("share");
        assert!((share - 7.0 / 110.0).abs() < 1e-12, "share {share}");
        assert_eq!(
            report.efficiency_for(PilotArm::Off).map(|e| e.sessions),
            Some(1)
        );
        // Per-record efficiency block rides along (additive keys).
        assert_eq!(json["records"][0]["tokens"]["cache_read"], 7);
        assert_eq!(json["records"][0]["efficiency"]["cache_read_tokens"], 7);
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
            placebo[0].included_lessons <= 2,
            "pc26 seeding cap (2/scope) binds force lessons too: {:?}",
            placebo[0]
        );
    }

    // ---- pc26 trace-retrieval arm ----

    /// Replica of the agent's deterministic probation gate
    /// (FNV-1a over session_id + 0xFF + lesson_id, admitted iff
    /// even) so the fake-pilot test below can pick a trace lesson
    /// id that is admitted for its exact pilot session — the
    /// production gate itself is honoured, not bypassed (the
    /// trace lesson stays force=false, probation=true).
    fn probation_admitted_for_test(session_id: &str, lesson_id: &str) -> bool {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |byte: u8| {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        };
        for byte in session_id.bytes() {
            mix(byte);
        }
        mix(0xff);
        for byte in lesson_id.bytes() {
            mix(byte);
        }
        hash.is_multiple_of(2)
    }

    fn trace_test_history() -> Vec<Message> {
        use primecortex_types::Role;
        vec![
            Message {
                role: Role::User,
                content: vec![ContentPart::Text {
                    text: "make a new thing".to_owned(),
                }],
            },
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentPart::ToolCall {
                        id: "c1".to_owned(),
                        name: "fs.write".to_owned(),
                        arguments: serde_json::json!({
                            "path": "notes/new-thing.txt",
                            "content": "SECRET CONTENT SHOULD NOT APPEAR",
                        }),
                    },
                    ContentPart::ToolCall {
                        id: "c2".to_owned(),
                        name: "shell.run".to_owned(),
                        arguments: serde_json::json!({
                            "command": "wc -l notes/new-thing.txt",
                        }),
                    },
                ],
            },
            Message {
                role: Role::Tool,
                content: vec![
                    ContentPart::ToolResult {
                        tool_call_id: "c1".to_owned(),
                        name: "fs.write".to_owned(),
                        content: serde_json::json!("wrote notes/new-thing.txt\nsecond line"),
                        is_error: false,
                    },
                    ContentPart::ToolResult {
                        tool_call_id: "c2".to_owned(),
                        name: "shell.run".to_owned(),
                        content: serde_json::json!({"stdout": "3 notes/new-thing.txt"}),
                        is_error: false,
                    },
                ],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text {
                    text: "done prose should not appear".to_owned(),
                }],
            },
        ]
    }

    fn excerpt_candidate(
        task_id: &str,
        steps: usize,
        passed: bool,
        excerpt: &str,
    ) -> TrainEpisodeExcerpt {
        TrainEpisodeExcerpt {
            family: TaskFamily::Manifest.as_str().to_owned(),
            task_id: task_id.to_owned(),
            source_session: format!("train-{task_id}"),
            steps,
            passed,
            excerpt: excerpt.to_owned(),
            scope_glob: "*.txt".to_owned(),
        }
    }

    #[test]
    fn episode_excerpt_is_action_only_and_capped_at_600_chars() {
        let root = std::path::Path::new("/tmp/pc26-ws");
        let excerpt = episode_excerpt(&trace_test_history(), root);
        assert!(
            excerpt.text.chars().count() <= TRACE_EXCERPT_CHAR_CAP,
            "cap held: {} chars",
            excerpt.text.chars().count()
        );
        assert!(
            excerpt.text.contains("fs.write notes/new-thing.txt"),
            "tool + target path line: {}",
            excerpt.text
        );
        assert!(
            excerpt.text.contains("→ ok: wrote notes/new-thing.txt"),
            "result first line: {}",
            excerpt.text
        );
        assert!(
            excerpt.text.contains("shell.run")
                && excerpt.text.contains(": wc -l notes/new-thing.txt"),
            "command line: {}",
            excerpt.text
        );
        assert!(
            excerpt.text.contains("3 notes/new-thing.txt"),
            "shell result summary: {}",
            excerpt.text
        );
        assert!(
            !excerpt.text.contains("SECRET CONTENT"),
            "file contents are never dumped: {}",
            excerpt.text
        );
        assert!(
            !excerpt.text.contains("done prose"),
            "assistant prose stays out: {}",
            excerpt.text
        );
        assert_eq!(excerpt.scope_glob, "notes/**", "train scope derived");
        assert!(
            excerpt
                .target_paths
                .iter()
                .any(|p| p == "notes/new-thing.txt"),
            "{:?}",
            excerpt.target_paths
        );

        // Cap binds even when the episode is long.
        let mut long_history = trace_test_history();
        for i in 0..20 {
            long_history.push(Message {
                role: primecortex_types::Role::Assistant,
                content: vec![ContentPart::ToolCall {
                    id: format!("long-{i}"),
                    name: "fs.read".to_owned(),
                    arguments: serde_json::json!({"path": format!("dir/file-{i}.txt")}),
                }],
            });
        }
        let long = episode_excerpt(&long_history, root);
        assert_eq!(
            long.text.chars().count(),
            TRACE_EXCERPT_CHAR_CAP,
            "long episode truncates exactly at the cap"
        );

        // No tool calls: honest empty excerpt, no padding.
        let empty = episode_excerpt(&[], root);
        assert_eq!(empty.text, "");
        assert_eq!(empty.scope_glob, "");
    }

    #[test]
    fn best_verified_excerpt_picks_passed_episode_with_fewest_steps() {
        let candidates = vec![
            excerpt_candidate("task-slow-pass", 9, true, "fs.write a.txt → ok"),
            excerpt_candidate("task-fast-fail", 1, false, "fs.write b.txt → ok"),
            excerpt_candidate("task-fast-pass", 3, true, "fs.write c.txt → ok"),
        ];
        let best = best_verified_train_excerpt(&candidates).expect("best exists");
        assert_eq!(
            best.task_id, "task-fast-pass",
            "scorer pass + fewest steps wins"
        );
        assert_eq!(best.steps, 3);

        // No scorer-passed episode: honest None (never the failed one).
        let failed_only = vec![excerpt_candidate("task-fail", 1, false, "fs.write b.txt")];
        assert_eq!(best_verified_train_excerpt(&failed_only), None);
        // Passed but empty excerpt does not count as verified-usable.
        let empty_pass = vec![
            excerpt_candidate("task-empty", 1, true, "   "),
            excerpt_candidate("task-real", 5, true, "fs.write c.txt → ok"),
        ];
        assert_eq!(
            best_verified_train_excerpt(&empty_pass)
                .expect("real candidate")
                .task_id,
            "task-real"
        );
    }

    #[test]
    fn trace_lesson_builder_is_verified_unforced_task_start_and_capped() {
        let mut episode = excerpt_candidate("task-a", 3, true, &"x".repeat(1000));
        let lesson = trace_lesson_from_train_excerpt(&episode).expect("lesson built");
        assert_eq!(
            lesson.text.chars().count(),
            TRACE_EXCERPT_CHAR_CAP,
            "builder itself caps at 600"
        );
        assert!(lesson.provenance.verified_outcome, "verified outcome");
        assert!(!lesson.force, "force=false by construction");
        assert_eq!(lesson.trigger, LessonTrigger::TaskStart);
        assert_eq!(lesson.scope_glob, "*.txt", "train scope carried over");
        assert!(
            lesson.id.starts_with("trace-fam-manifest-"),
            "deterministic family-tagged id: {}",
            lesson.id
        );
        assert_eq!(
            trace_lesson_from_train_excerpt(&episode)
                .expect("rebuilt")
                .id,
            lesson.id,
            "same episode -> same deterministic id"
        );
        episode.excerpt = "fs.write other.txt → ok".to_owned();
        assert_ne!(
            trace_lesson_from_train_excerpt(&episode)
                .expect("other lesson")
                .id,
            lesson.id,
            "different excerpt -> different id"
        );
        episode.excerpt = "  ".to_owned();
        assert_eq!(
            trace_lesson_from_train_excerpt(&episode),
            None,
            "empty excerpt builds no lesson"
        );
    }

    #[test]
    fn capped_seed_lessons_keeps_at_most_two_per_scope() {
        let lessons = vec![
            foreign_lesson("global one", ""),
            foreign_lesson("global two", ""),
            foreign_lesson("global three", ""),
            foreign_lesson("sql one", "*.sql"),
            foreign_lesson("sql two", "*.sql"),
            foreign_lesson("sql three", "*.sql"),
        ];
        let capped = capped_seed_lessons(&lessons, PILOT_SEED_PER_SCOPE_CAP);
        assert_eq!(capped.len(), 4, "2 per scope kept");
        assert_eq!(capped[0].text, "global one", "input order preserved");
        assert_eq!(capped[1].text, "global two");
        assert_eq!(capped[2].text, "sql one");
        assert_eq!(
            capped_seed_lessons(&lessons, 0).len(),
            lessons.len(),
            "per_scope 0 = no cap"
        );
    }

    fn trace_test_tools() -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(primecortex_tools::builtins::ReadFileTool));
        reg.register(Arc::new(primecortex_tools::builtins::WriteFileTool));
        Arc::new(reg)
    }

    fn writing_factory() -> impl Fn(&SuiteTask, PilotArm, u64) -> Arc<dyn Provider> {
        |_task: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            use primecortex_provider::ToolCallRequest;
            let mut fake = FakeProvider::text_only("wrote the file");
            fake.tool_calls = vec![ToolCallRequest {
                id: "trace-test-write".to_owned(),
                name: "fs.write".to_owned(),
                arguments: serde_json::json!({
                    "path": "new-thing.txt",
                    "content": "hello",
                }),
            }];
            Arc::new(fake)
        }
    }

    #[tokio::test]
    async fn pilot_trace_arm_seeds_one_excerpt_lesson_and_injects() {
        // Fake pilot, trace arm (pc26): the family's excerpt
        // lesson is seeded (exactly one, force=false) and really
        // injects (included > 0) through the normal pipeline; its
        // config hash differs from the frozen (distilled) arm.
        let task = manifest_task();
        let family = TaskFamily::Manifest.as_str();
        let session_id = format!("pilot-{}-trace-seed1", sanitize_tag(&task.id));
        // The trace lesson is a probation lesson (force=false), so
        // injection depends on the agent's deterministic probation
        // gate for this exact session. Search excerpt variants for
        // the builder id the gate admits — the gate is honoured,
        // not bypassed (production ids stay the deterministic
        // builder ids; live runs disclose included counts as-is).
        let mut trace_lesson = None;
        for variant in 0..1000 {
            let episode = TrainEpisodeExcerpt {
                family: family.to_owned(),
                task_id: task.id.clone(),
                source_session: "pilot-train-fam-manifest".to_owned(),
                steps: 3,
                passed: true,
                excerpt: format!(
                    "fs.write notes/new-thing.txt → ok: wrote notes/new-thing.txt \
                     (variant {variant})"
                ),
                scope_glob: String::new(),
            };
            if let Some(lesson) = trace_lesson_from_train_excerpt(&episode)
                && probation_admitted_for_test(&session_id, &lesson.id)
            {
                trace_lesson = Some(lesson);
                break;
            }
        }
        let trace_lesson = trace_lesson.expect("an admitted excerpt variant exists quickly");
        assert!(!trace_lesson.force, "trace lesson is never forced");
        assert!(trace_lesson.provenance.verified_outcome);

        let mut trace_map = TraceLessonsByFamily::new();
        trace_map.insert(family.to_owned(), trace_lesson);

        let opts = PilotOpts {
            arms: vec![PilotArm::Off, PilotArm::Frozen, PilotArm::Trace],
            seeds: vec![1],
            bootstrap_resamples: 200,
            frozen_lessons: vec![foreign_lesson("DISTILLED frozen advice, distinct text", "")],
            placebo_lessons: Vec::new(),
            ..PilotOpts::default()
        };
        let report = run_pilot_paired_with_trace(
            std::slice::from_ref(&task),
            &opts,
            &trace_map,
            trace_test_tools(),
            AgentConfig::default(),
            writing_factory(),
        )
        .await;

        let trace = report.records_for_arm(PilotArm::Trace);
        assert_eq!(trace.len(), 1, "one trace record: {:?}", report.records);
        let trace_record = trace[0];
        assert!(
            trace_record.included_lessons >= 1,
            "excerpt lesson really injected (included>0): {trace_record:?}"
        );
        assert!(
            trace_record.included_lessons <= 2,
            "k<=2 guardrail: {trace_record:?}"
        );
        assert!(
            trace_record
                .note
                .as_deref()
                .is_some_and(|n| n.contains("trace: seeded 1 excerpt lesson")),
            "seeding disclosed in record note: {:?}",
            trace_record.note
        );
        let frozen = report.records_for_arm(PilotArm::Frozen);
        assert_eq!(frozen.len(), 1);
        assert!(
            !trace_record.config_hash.is_empty(),
            "trace trace carries a config hash"
        );
        assert_ne!(
            trace_record.config_hash, frozen[0].config_hash,
            "trace store snapshot hashes differently from frozen/distilled"
        );
        let delta = report
            .delta_for(PilotArm::Trace)
            .expect("trace paired delta computed");
        assert_eq!(delta.pairs, 1, "{delta:?}");
        assert_eq!(delta.baseline, PilotArm::Off);
        assert_eq!(
            report.trace_excerpt_families,
            vec![family.to_owned()],
            "report names the seeded excerpt families"
        );
        let json = report.to_json();
        assert_eq!(
            json["trace_excerpt_families"],
            serde_json::json!([family]),
            "{json}"
        );
        let indicator = report
            .leading_indicator_for(PilotArm::Trace)
            .expect("trace leading indicator");
        assert_eq!(indicator.with_included, 1, "{indicator:?}");
    }

    #[tokio::test]
    async fn pilot_trace_arm_without_excerpt_is_honest_empty() {
        // No verified train episode for the family: the trace arm
        // still runs (its own record), against an empty read-only
        // store, with the emptiness stated in record + report
        // notes — never a silent off twin.
        let task = manifest_task();
        let opts = PilotOpts {
            arms: vec![PilotArm::Trace],
            seeds: vec![1],
            bootstrap_resamples: 200,
            ..PilotOpts::default()
        };
        let factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
            Arc::new(UsageFakeProvider::new(Some(10), Some(5)))
        };
        let report = run_pilot_paired_with_trace(
            std::slice::from_ref(&task),
            &opts,
            &TraceLessonsByFamily::new(),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            factory,
        )
        .await;
        let trace = report.records_for_arm(PilotArm::Trace);
        assert_eq!(trace.len(), 1, "trace record exists: {:?}", report.records);
        assert_eq!(trace[0].included_lessons, 0, "{:?}", trace[0]);
        assert_eq!(trace[0].eligible_lessons, 0, "{:?}", trace[0]);
        assert!(
            trace[0]
                .note
                .as_deref()
                .is_some_and(|n| n.contains("trace: no excerpt for family fam-manifest")),
            "honest empty-trace note in the record: {:?}",
            trace[0].note
        );
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("trace arm: no excerpt lessons supplied")),
            "report-level disclosure: {:?}",
            report.notes
        );
        assert!(
            report.trace_excerpt_families.is_empty(),
            "no families seeded: {:?}",
            report.trace_excerpt_families
        );
    }

    fn validity_record(
        arm: PilotArm,
        task: &str,
        seed: u64,
        passed: bool,
        included: bool,
    ) -> PilotRecord {
        PilotRecord {
            task: task.to_owned(),
            arm,
            seed,
            passed,
            prompt_tokens: Some(100),
            included_lessons: usize::from(included),
            injections: vec![PilotInjectionFact {
                lesson_id: "lesson-x".to_owned(),
                included,
                kind: "lesson".to_owned(),
                step: 0,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn pilot_validity_gates_on_seeded_records() {
        // Wave 4 item 7: placebo never included -> invalid;
        // coverage < 1 -> invalid; all gates pass -> valid.
        let arms = vec![PilotArm::Off, PilotArm::Placebo, PilotArm::Frozen];
        let mk = |placebo_included: bool, coverage_full: bool| {
            let mut records = Vec::new();
            for arm in [PilotArm::Off, PilotArm::Frozen] {
                records.push(validity_record(arm, "task-a", 1, true, true));
            }
            for seed in 1..=5u64 {
                records.push(validity_record(
                    PilotArm::Placebo,
                    "task-a",
                    seed,
                    false,
                    placebo_included,
                ));
            }
            if !coverage_full {
                records[0].prompt_tokens = None;
            }
            let leading = leading_indicators(&records, &arms);
            pilot_validity(&records, &leading)
        };
        let never = mk(false, true);
        assert_eq!(never.placebo_inclusion_rate, Some(0.0));
        assert!(!never.placebo_gate_passed, "never-included placebo fails");
        assert!(
            !never.batch_valid,
            "batch invalid when placebo never included"
        );
        assert!(
            never.failed_gates().contains(&"placebo_inclusion"),
            "{never:?}"
        );

        let partial = mk(true, false);
        assert_eq!(partial.placebo_inclusion_rate, Some(1.0));
        assert!(partial.placebo_gate_passed);
        assert!(!partial.batch_valid, "coverage < 1 invalidates the batch");
        assert!(
            partial.failed_gates().contains(&"token_coverage"),
            "{partial:?}"
        );

        let good = mk(true, true);
        assert!(good.placebo_gate_passed && good.leading_indicator_passed);
        assert_eq!(good.token_coverage, 1.0);
        assert!(good.batch_valid, "all gates pass: {good:?}");
        assert!(good.failed_gates().is_empty(), "{good:?}");

        // No placebo records at all: rate None + gate failed.
        let no_placebo_records: Vec<PilotRecord> =
            vec![validity_record(PilotArm::Off, "task-a", 1, true, false)];
        let leading = leading_indicators(&no_placebo_records, &[PilotArm::Off]);
        let none_case = pilot_validity(&no_placebo_records, &leading);
        assert_eq!(none_case.placebo_inclusion_rate, None);
        assert!(!none_case.placebo_gate_passed && !none_case.batch_valid);
    }

    #[test]
    fn mcnemar_exact_values_hand_computed() {
        // b=9, c=1: n=10, p = 2*(C(10,0)+C(10,1))/1024 = 22/1024.
        let p = mcnemar_exact_p_value(9, 1);
        assert!((p - 22.0 / 1024.0).abs() < 1e-12, "p={p}");
        // Symmetric.
        assert!((mcnemar_exact_p_value(1, 9) - p).abs() < 1e-12);
        // No discordant pairs -> no evidence.
        assert_eq!(mcnemar_exact_p_value(0, 0), 1.0);
        // Balanced discordants cap at 1.0 (2*638/1024 > 1).
        assert_eq!(mcnemar_exact_p_value(5, 5), 1.0);
        // One-sided 3/0: p = 2*(1/8) = 0.25.
        assert!((mcnemar_exact_p_value(3, 0) - 0.25).abs() < 1e-12);
        // PROV-21 regression: balanced large-n must not underflow
        // to a false p=0.0 "highly significant".
        let balanced = mcnemar_exact_p_value(600, 600);
        assert!(
            balanced > 0.99,
            "balanced 600/600 p must be ~1, got {balanced}"
        );
        let balanced2 = mcnemar_exact_p_value(3000, 2900);
        assert!(
            balanced2 > 0.01 && balanced2 < 0.5,
            "near-balanced p sane: {balanced2}"
        );
        // Extreme one-sided really is tiny.
        let extreme = mcnemar_exact_p_value(2000, 0);
        assert!(extreme < 1e-100, "one-sided p tiny: {extreme}");
    }

    #[test]
    fn paired_delta_carries_mcnemar_and_clustered_ci() {
        // One task, seeds 1..=4: frozen passes all, off passes none
        // -> b=4, c=0, mean delta 1.0, single-task clustered CI is
        // the honest full range (PROV-21), McNemar p = 2/16 = 0.125.
        let mut records = Vec::new();
        for seed in 1..=4u64 {
            records.push(validity_record(
                PilotArm::Frozen,
                "task-a",
                seed,
                true,
                true,
            ));
            records.push(validity_record(PilotArm::Off, "task-a", seed, false, false));
        }
        let arms = vec![PilotArm::Off, PilotArm::Frozen];
        let (deltas, _notes) = paired_deltas(&records, &arms, 200, 42);
        assert_eq!(deltas.len(), 1);
        let d = &deltas[0];
        assert_eq!(d.discordant_pairs, 4);
        assert!((d.mcnemar_p_value - 0.125).abs() < 1e-12, "{d:?}");
        assert_eq!((d.clustered_ci95_low, d.clustered_ci95_high), (-1.0, 1.0));
        assert_eq!(d.mean_delta, 1.0);

        // Two tasks with opposite effects: clustered CI stays in
        // [-1, 1] and spans across the pooled mean honestly.
        let mut records2 = Vec::new();
        for seed in 1..=3u64 {
            records2.push(validity_record(
                PilotArm::Frozen,
                "task-a",
                seed,
                true,
                true,
            ));
            records2.push(validity_record(PilotArm::Off, "task-a", seed, false, false));
            records2.push(validity_record(
                PilotArm::Frozen,
                "task-b",
                seed,
                false,
                true,
            ));
            records2.push(validity_record(PilotArm::Off, "task-b", seed, true, false));
        }
        let (deltas2, _n2) = paired_deltas(&records2, &arms, 500, 7);
        let d2 = &deltas2[0];
        assert_eq!(d2.mean_delta, 0.0, "{d2:?}");
        assert_eq!(d2.mcnemar_p_value, 1.0, "3 vs 3 discordant: {d2:?}");
        assert!(
            d2.clustered_ci95_low <= d2.mean_delta && d2.mean_delta <= d2.clustered_ci95_high,
            "clustered CI brackets the mean: {d2:?}"
        );
        assert!(
            d2.clustered_ci95_low >= -1.0 && d2.clustered_ci95_high <= 1.0,
            "clustered CI within [-1, 1]: {d2:?}"
        );
    }
}
