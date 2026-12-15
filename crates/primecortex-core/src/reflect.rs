//! Episodic reflection buffer + reflector (Reflexion, arXiv:2303.11366;
//! Generative-Agents periodic reflection, Park et al.).
//!
//! - [`crate::session_store::SessionStore`] persists reflections in its
//!   `reflections` table
//!   `reflections` table (`session_id, trigger, text, evidence_ids,
//!   created_at`). Evidence ids cite the memory entries (or message
//!   indices) the reflection draws on.
//! - [`Reflector`] runs after a turn with a known outcome
//!   (`success`/`failure` from [`TurnSignal`]): it asks the Reviewer
//!   provider to write a short verbal reflection and stores it. The
//!   next turns inject recent reflections into the system prompt
//!   (token-capped, [`render_reflections`]).
//! - **Generative-agents trigger**: [`importance_sum_recent`] sums the
//!   importance of the newest N memory entries; when the sum crosses
//!   [`REFLECTION_IMPORTANCE_THRESHOLD`], a reflection over those
//!   entries is due (`memory reflect` CLI + library path). Importance
//!   is rated by the reflector at creation or by heuristic
//!   (failures high, successes medium — see `MemoryEntry`).
//!
//! Honest split: the *prompting* of the reflector is model-assisted
//! (free text from the configured Reviewer); the *triggering*
//! (outcome signal, importance sum, caps) is deterministic code.
//!
//! Costly successes (pc12): a VERIFIED success that was expensive
//! to reach — steps over the task-class p50 (absolute fallback
//! ≥ [`COSTLY_SUCCESS_FALLBACK_MIN_STEPS`] without history), a
//! recovered tool error, a user correction at turn start, or a
//! loop-guard nudge with a clean finish — distils through the same
//! Reflector path but persists as
//! [`ReflectionTrigger::CostlySuccess`]: the outcome stays
//! success-classified and marked, never pooled as `failure`.

use primecortex_types::{Message, PrimeCortexError, Result};
use std::sync::Arc;

/// Default importance-sum threshold for periodic reflection
/// (Generative Agents use ~150 cumulative importance points).
pub const REFLECTION_IMPORTANCE_THRESHOLD: i32 = 100;
/// Max reflections injected into one system prompt.
pub const MAX_REFLECTIONS_IN_PROMPT: usize = 3;
/// Char cap for the injected reflection block.
pub const MAX_REFLECTION_CHARS: usize = 4_000;
/// Reflection injection window in turns (Wave 4 item 11): only
/// reflections among the session's newest this-many reflections are
/// ever considered for injection. Reflection rows carry no turn
/// index (schema is `created_at` + autoincrement id), so the window
/// is measured in reflection-bearing turns — newest-first rank —
/// which is the honest bound the stored facts support: a reflection
/// older than this many newer reflections is never injected.
pub const REFLECTION_INJECTION_WINDOW_TURNS: usize = 20;
/// Max reflections injected per turn (Wave 4 item 11 dose rule,
/// mirroring the lesson dose): at most one reflection renders, and
/// it charges the dedicated lesson budget
/// (`LESSON_INJECTION_TURN_BUDGET_CHARS`), not the shared pool.
pub const MAX_REFLECTIONS_PER_TURN: usize = 1;
/// Absolute step threshold for the costly-success trigger when no
/// usable task-class history exists (pc12): a verified success with
/// at least this many model rounds distils even without a p50.
/// 15 sits well above a cheap read-edit-verify turn (2–5 rounds)
/// yet below the default step budget (25), so long-but-successful
/// episodes are caught without narrating every routine success.
pub const COSTLY_SUCCESS_FALLBACK_MIN_STEPS: usize = 15;
/// Hard `max_tokens` cap for reflector Reviewer calls (T9): reflection
/// is a short narrating call; unbounded output is never requested.
pub const MAX_REFLECTION_TOKENS: u32 = 400;
/// Minimum historical samples before a task-class median counts as
/// history at all: below this the fallback threshold above applies
/// instead of a 1–2-sample "median".
pub const COSTLY_SUCCESS_MIN_HISTORY_SAMPLES: usize = 3;

/// Why a verified success counts as *costly* (pc12 trigger (a)–(d)).
/// Stable names are persisted in `trigger_json` and must not be
/// renamed (older reflection rows parse by these strings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CostlySuccessReason {
    /// Steps exceeded the task-class p50 (or the absolute fallback
    /// without history).
    StepsOverP50,
    /// At least one tool error occurred mid-turn and the episode
    /// still finished cleanly (loop-guard nudges excluded — those
    /// are [`CostlySuccessReason::LoopGuardHit`]).
    RecoveredToolError,
    /// The user message opening the turn was a correction.
    UserCorrection,
    /// The loop guard nudged a repeated call, yet the turn later
    /// finished cleanly (guard-aborted turns are failures, not
    /// costly successes).
    LoopGuardHit,
}

impl CostlySuccessReason {
    /// Stable persisted name.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::StepsOverP50 => "steps_over_p50",
            Self::RecoveredToolError => "recovered_tool_error",
            Self::UserCorrection => "user_correction",
            Self::LoopGuardHit => "loop_guard_hit",
        }
    }

    /// Restore from [`CostlySuccessReason::as_str`]; `None` for
    /// unknown names (forward/newer rows degrade to fewer reasons,
    /// never a parse failure).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "steps_over_p50" => Some(Self::StepsOverP50),
            "recovered_tool_error" => Some(Self::RecoveredToolError),
            "user_correction" => Some(Self::UserCorrection),
            "loop_guard_hit" => Some(Self::LoopGuardHit),
            _ => None,
        }
    }
}

/// What triggered a reflection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReflectionTrigger {
    /// After a turn with a known outcome.
    TurnOutcome {
        /// `success` or `failure`.
        outcome: &'static str,
    },
    /// Importance sum over recent memories crossed the threshold.
    ImportanceSum {
        /// The summed importance that fired.
        sum: i32,
        /// How many newest entries were summed.
        window: usize,
    },
    /// Explicitly requested (`memory reflect` / `reflect` CLI).
    Manual,
    /// ACE reflector distilled lessons into the playbook.
    PlaybookDistill,
    /// End-of-episode distillation of a verified success that was
    /// expensive to reach (pc12): the outcome stays
    /// success-classified — this trigger only *marks* why it fired
    /// — and such episodes are never pooled as `failure`.
    CostlySuccess {
        /// Which costly signals fired (steps / recovered error /
        /// user correction / loop-guard hit).
        reasons: Vec<CostlySuccessReason>,
    },
}

impl ReflectionTrigger {
    /// Full trigger context as JSON (outcome / sum / window), so the
    /// read path can restore the trigger losslessly instead of only
    /// the label. Stored in the `evidence_json`-adjacent `trigger_json`
    /// column (additive).
    #[must_use]
    pub fn to_json(&self) -> String {
        match self {
            Self::TurnOutcome { outcome } => {
                serde_json::json!({ "kind": "turn_outcome", "outcome": outcome }).to_string()
            }
            Self::ImportanceSum { sum, window } => {
                serde_json::json!({ "kind": "importance_sum", "sum": sum, "window": window })
                    .to_string()
            }
            Self::Manual => serde_json::json!({ "kind": "manual" }).to_string(),
            Self::PlaybookDistill => serde_json::json!({ "kind": "playbook_distill" }).to_string(),
            Self::CostlySuccess { reasons } => serde_json::json!({
                "kind": "costly_success",
                "outcome": "success",
                "reasons": reasons.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
            })
            .to_string(),
        }
    }

    /// Restore from [`ReflectionTrigger::to_json`] output; falls back
    /// to the label-only parse for legacy rows.
    #[must_use]
    pub fn from_json(json: &str, label: &str) -> Self {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(json) {
            return match v.get("kind").and_then(|k| k.as_str()) {
                Some("turn_outcome") => Self::TurnOutcome {
                    outcome: match v.get("outcome").and_then(|o| o.as_str()) {
                        Some("success") => "success",
                        Some("neutral") => "neutral",
                        _ => "failure",
                    },
                },
                Some("importance_sum") => Self::ImportanceSum {
                    sum: v.get("sum").and_then(|s| s.as_i64()).unwrap_or(0) as i32,
                    window: v.get("window").and_then(|s| s.as_u64()).unwrap_or(0) as usize,
                },
                Some("playbook_distill") => Self::PlaybookDistill,
                Some("manual") => Self::Manual,
                Some("costly_success") => Self::CostlySuccess {
                    reasons: v
                        .get("reasons")
                        .and_then(|r| r.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_str().and_then(CostlySuccessReason::from_name))
                                .collect()
                        })
                        .unwrap_or_default(),
                },
                _ => Self::from_label(label),
            };
        }
        Self::from_label(label)
    }

    /// Label-only restore (legacy rows written before `trigger_json`).
    #[must_use]
    pub fn from_label(label: &str) -> Self {
        match label {
            "turn_outcome" => Self::TurnOutcome { outcome: "failure" },
            "importance_sum" => Self::ImportanceSum { sum: 0, window: 0 },
            "playbook_distill" => Self::PlaybookDistill,
            // Legacy costly rows without JSON: the marked trigger is
            // known, the individual reasons are not recoverable.
            "costly_success" => Self::CostlySuccess {
                reasons: Vec::new(),
            },
            _ => Self::Manual,
        }
    }

    /// Stable storage label.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::TurnOutcome { .. } => "turn_outcome",
            Self::ImportanceSum { .. } => "importance_sum",
            Self::Manual => "manual",
            Self::PlaybookDistill => "playbook_distill",
            Self::CostlySuccess { .. } => "costly_success",
        }
    }
}

/// One persisted reflection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reflection {
    /// Owning session id (string form; empty = global buffer).
    pub session_id: String,
    /// What triggered it.
    pub trigger: ReflectionTrigger,
    /// Verbal reflection text.
    pub text: String,
    /// Evidence ids (memory entry ids / message refs) it cites.
    pub evidence_ids: Vec<String>,
    /// Unix seconds of creation.
    pub created_at: i64,
}

/// Outcome signal for one finished turn (from eval/truth signal in
/// `AgentConfig::outcome_signal` callers, or explicit marking).
///
/// Success is deliberately hard to earn (Neon crosscheck): a turn is
/// `success` ONLY when it finished cleanly, saw no tool error, and
/// has positive evidence of substance — at least one executed tool
/// call or an explicit outcome signal. A clean text-only turn (the
/// normal chat case) is `neutral`: neither a success to pool nor a
/// failure to learn from — and it triggers NO reflection. Everything
/// not-clean (truncation, quiet stop, loop guard, steps exhausted,
/// cancelled) is `failure`.
pub fn turn_outcome_label(
    finished_cleanly: bool,
    cancelled: bool,
    steps_exhausted: bool,
    tool_errors: bool,
    tools_executed: usize,
    explicit_outcome: Option<bool>,
) -> &'static str {
    if cancelled || steps_exhausted {
        return "failure";
    }
    if explicit_outcome == Some(false) {
        return "failure";
    }
    if tool_errors {
        // Tool errors saw the turn fail partially: a clean finish
        // with tool errors is evidence-poor (neutral, but it DOES
        // trigger reflection via `reflection_needed`); a non-clean
        // finish is a plain failure.
        return if finished_cleanly {
            "neutral"
        } else {
            "failure"
        };
    }
    if finished_cleanly && (tools_executed > 0 || explicit_outcome == Some(true)) {
        "success"
    } else if finished_cleanly {
        "neutral"
    } else {
        "failure"
    }
}

/// Everything the post-turn learning path needs to know about one
/// finished turn: the honest outcome classification and whether a
/// reflection is due at all. Built by the agent loop at each turn
/// exit (clean finish, loop-guard abort, step exhaustion).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnSignal {
    /// Model stopped cleanly (canonical `stop` seen via `Done`).
    pub finished_cleanly: bool,
    /// Caller cancelled the turn (learning is skipped entirely).
    pub cancelled: bool,
    /// Turn ended by exhausting the step budget.
    pub steps_exhausted: bool,
    /// At least one tool result in this turn was an error (denied,
    /// blocked, malformed, nudged, or a failed dispatch).
    pub tool_errors: bool,
    /// Number of tools actually executed this turn (`tools_run` len).
    pub tools_executed: usize,
    /// Turn aborted by the loop guard.
    pub loop_guard_stopped: bool,
    /// Turn ended empty with nothing executed (quiet stop).
    pub quiet_stop: bool,
    /// Explicit caller outcome signal (`Some(true)` = verified
    /// success evidence, `Some(false)` = verified failure).
    pub explicit_outcome: Option<bool>,
    /// The user's message opening this turn was a correction
    /// (see [`is_user_correction`]): a real signal that the previous
    /// approach failed, counted as a reflection trigger for this
    /// turn's learning pass (its transcript tail includes the
    /// correction, so the reflection can still name the bad move).
    pub user_correction: bool,
    /// Model rounds this turn consumed (final `steps`). `0` for
    /// signals built without step accounting (legacy callers/tests).
    pub steps: usize,
    /// The loop guard nudged at least one repeated call this turn
    /// (≥ [`crate::agent::LOOP_GUARD_NUDGE_AT`] identical calls) but
    /// the turn did not abort from it.
    pub loop_guard_nudged: bool,
    /// At least one tool error OTHER than a loop-guard nudge
    /// occurred this turn (denied/blocked/malformed/failed dispatch).
    /// On a cleanly finished turn such an error by construction was
    /// recovered from — the episode continued and stopped cleanly.
    pub recovered_tool_error: bool,
    /// Task-class step median (p50) derived from session-store
    /// history by the post-turn learning pass; `None` = no usable
    /// history, so [`costly_success_reasons`] falls back to
    /// [`COSTLY_SUCCESS_FALLBACK_MIN_STEPS`].
    pub task_p50_steps: Option<usize>,
    /// Verification evidence for this turn (Wave 4 item 10,
    /// additive): `Some` only when a check actually passed (see
    /// [`derive_verification_evidence`]). This — never
    /// `tools_executed > 0` — is what [`Self::verified_success`]
    /// requires: executing tools is activity, not evidence the
    /// goal was reached. `None` = no evidence → not verified →
    /// nothing is learned as a success from the turn.
    pub verification: Option<VerificationEvidence>,
}

/// Evidence that a turn actually reached its goal (Wave 4 item 10),
/// derived from facts that exist — never from the model's own
/// say-so. Produced by [`derive_verification_evidence`] at signal
/// construction time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationEvidence {
    /// An explicit outcome signal from a checker/eval/feedback path
    /// (`explicit_outcome == Some(true)` at signal construction).
    CheckerPassed,
    /// A recognised test/build/check command (small allowlist in
    /// [`is_verification_call`]) exited 0 AFTER the turn's last
    /// mutating tool call.
    TestsPassedAfterLastMutation,
    /// An explicit user confirmation that the result is correct.
    /// Reserved: no caller produces this today (no user-confirm
    /// channel exists on the signal), kept so a future honest
    /// channel lands without an enum break.
    UserConfirmed,
}

impl TurnSignal {
    /// `success` / `neutral` / `failure` for this turn.
    #[must_use]
    pub fn label(&self) -> &'static str {
        turn_outcome_label(
            self.finished_cleanly,
            self.cancelled,
            self.steps_exhausted,
            self.tool_errors,
            self.tools_executed,
            self.explicit_outcome,
        )
    }

    /// Verified-success evidence for the costly-success trigger
    /// (pc12, Wave 4 item 10 semantics): clean finish, not
    /// cancelled / steps-exhausted / loop-guard-aborted / quiet, no
    /// explicit failure signal, and REAL verification evidence
    /// ([`Self::verification`] — an explicit checker outcome, or a
    /// recognised test/build/check command that exited 0 after the
    /// turn's last mutation). Running tools alone is NOT evidence
    /// (pre-Wave-4 `tools_executed > 0` counted any executed tool as
    /// substance — replaced because activity is not goal evidence).
    /// Tool errors DURING the turn do not disqualify — on a clean
    /// finish they were recovered from and are reported separately
    /// as costly reasons; an error *end state* is excluded by
    /// `finished_cleanly` itself. Never a model self-assessment.
    #[must_use]
    pub fn verified_success(&self) -> bool {
        self.finished_cleanly
            && !self.cancelled
            && !self.steps_exhausted
            && !self.loop_guard_stopped
            && !self.quiet_stop
            && self.explicit_outcome != Some(false)
            && self.verification.is_some()
    }
}

/// Whether a tool name segment marks a verification tool (LEARN-1):
/// the name split on non-alphanumeric boundaries must contain a
/// whole word (`test`/`tests`/`check`/`verify`/`lint` family), so
/// unrelated tools whose name merely CONTAINS those letters
/// (`latest_news` contains "test") never count as checks.
fn name_marks_verification_tool(lower_name: &str) -> bool {
    lower_name
        .split(|c: char| !c.is_alphanumeric())
        .any(|segment| {
            matches!(
                segment,
                "verify"
                    | "verified"
                    | "verification"
                    | "check"
                    | "checks"
                    | "checking"
                    | "test"
                    | "tests"
                    | "testing"
                    | "lint"
                    | "linting"
            )
        })
}

/// Pass signal a tool result envelope carries (LEARN-1; mirrors
/// the sub-trajectory miner's `subtraj_check_signal` rule so both
/// learning paths judge a check the same way): a JSON object with
/// `timed_out: true` fails regardless; a numeric `exit_code` passes
/// iff it is 0; a boolean `passed`/`success` field is the verdict.
/// `None` = the envelope carries no signal.
fn result_envelope_signal(content: &serde_json::Value) -> Option<bool> {
    fn object_signal(map: &serde_json::Map<String, serde_json::Value>) -> Option<bool> {
        if map.get("timed_out").and_then(|v| v.as_bool()) == Some(true) {
            return Some(false);
        }
        if let Some(code) = map.get("exit_code").and_then(|v| v.as_i64()) {
            return Some(code == 0);
        }
        for key in ["passed", "success"] {
            if let Some(verdict) = map.get(key).and_then(|v| v.as_bool()) {
                return Some(verdict);
            }
        }
        None
    }
    match content {
        serde_json::Value::Object(map) => object_signal(map),
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .and_then(|parsed| parsed.as_object().and_then(object_signal)),
        _ => None,
    }
}

/// Whether one tool call is a recognised verification (test/build/
/// check) dispatch (Wave 4 item 10 allowlist): shell-like tools
/// (`shell.run`/`code.exec`/`shell.*`) whose `command` parses to an
/// allowlisted check — `cargo test|check|clippy|build`, `pytest`/
/// `py.test`, `npm|pnpm|yarn|bun test`, `go test`, `make test|check`
/// (a leading `verify:` marker is stripped, mirroring the shell
/// tool's semantics) — plus non-shell tools whose name contains
/// `verify`/`check`/`test`/`lint` (the subtraj miner's name rule).
/// Exit status is judged by the caller from the result fact.
#[must_use]
pub fn is_verification_call(name: &str, arguments: &serde_json::Value) -> bool {
    let lower_name = name.to_ascii_lowercase();
    let shell_like =
        lower_name == "shell.run" || lower_name == "code.exec" || lower_name.starts_with("shell.");
    if shell_like {
        let command = arguments
            .get("command")
            .or_else(|| arguments.get("cmd"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        return command_is_verification(command);
    }
    name_marks_verification_tool(&lower_name)
}

/// Allowlist parse for shell command strings (see
/// [`is_verification_call`]): binary basename + subcommand shape.
fn command_is_verification(command: &str) -> bool {
    let stripped = command
        .trim()
        .strip_prefix("verify:")
        .map_or(command.trim(), str::trim_start);
    let mut tokens = stripped.split_whitespace();
    let Some(first) = tokens.next() else {
        return false;
    };
    let binary = first.rsplit('/').next().unwrap_or(first);
    let rest: Vec<&str> = tokens.collect();
    match binary {
        "cargo" => matches!(
            rest.first().copied(),
            Some("test" | "check" | "clippy" | "build")
        ),
        "pytest" | "py.test" => true,
        "npm" | "pnpm" | "yarn" | "bun" => rest.first().copied() == Some("test"),
        "go" => rest.first().copied() == Some("test"),
        "make" => rest.iter().any(|t| *t == "test" || *t == "check"),
        _ => false,
    }
}

/// Derive the turn's [`VerificationEvidence`] from facts that exist
/// (Wave 4 item 10), at signal-construction time:
///
/// - `explicit_outcome == Some(true)` (the caller/checker/eval
///   outcome channel) → [`VerificationEvidence::CheckerPassed`].
/// - Else scan the turn slice (last user message on, same slice as
///   [`render_episode_digest`]) pairing tool calls with their
///   results by id: a [`is_verification_call`] dispatch whose
///   result is NOT an error, positioned AFTER the last mutating
///   dispatch (`is_mutating(name)` — the caller passes the tool
///   definitions' `mutates` bits), →
///   [`VerificationEvidence::TestsPassedAfterLastMutation`]. A
///   passing check with no mutation at all also counts (nothing
///   was left unverified by a later edit).
/// - Otherwise `None`: tools ran but nothing was verified — the
///   turn is not a verified success and nothing is learned as one.
#[must_use]
pub fn derive_verification_evidence(
    history: &[Message],
    explicit_outcome: Option<bool>,
    is_mutating: &dyn Fn(&str) -> bool,
) -> Option<VerificationEvidence> {
    if explicit_outcome == Some(true) {
        return Some(VerificationEvidence::CheckerPassed);
    }
    let start = history
        .iter()
        .rposition(|m| m.role == primecortex_types::Role::User)
        .unwrap_or(0);
    // Pending calls by id: (is_mutating, is_verification, shell_like).
    let mut pending: std::collections::HashMap<String, (bool, bool, bool)> =
        std::collections::HashMap::new();
    let mut last_mutation: Option<usize> = None;
    let mut last_passing_check: Option<usize> = None;
    let mut seq = 0usize;
    for message in &history[start..] {
        for part in &message.content {
            match part {
                primecortex_types::ContentPart::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    let lower_name = name.to_ascii_lowercase();
                    let shell_like = lower_name == "shell.run"
                        || lower_name == "code.exec"
                        || lower_name.starts_with("shell.");
                    pending.insert(
                        id.clone(),
                        (
                            is_mutating(name),
                            is_verification_call(name, arguments),
                            shell_like,
                        ),
                    );
                }
                primecortex_types::ContentPart::ToolResult {
                    tool_call_id,
                    is_error,
                    content,
                    ..
                } => {
                    seq += 1;
                    if let Some((mutating, check, shell_like)) = pending.remove(tool_call_id) {
                        if mutating {
                            last_mutation = Some(seq);
                        }
                        // LEARN-1: `is_error == false` alone is NOT a
                        // pass — shell-run results always carry
                        // `is_error: false`, exit status lives in the
                        // envelope. Shell-like checks pass only on an
                        // explicit clean envelope signal; non-shell
                        // check tools keep the ok-counts rule unless
                        // their envelope carries an explicit verdict.
                        let passed = if *is_error {
                            false
                        } else if shell_like {
                            result_envelope_signal(content) == Some(true)
                        } else {
                            result_envelope_signal(content).unwrap_or(true)
                        };
                        if check && passed {
                            last_passing_check = Some(seq);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    match (last_passing_check, last_mutation) {
        (Some(_check_seq), None) => Some(VerificationEvidence::TestsPassedAfterLastMutation),
        (Some(check_seq), Some(mut_seq)) if check_seq > mut_seq => {
            Some(VerificationEvidence::TestsPassedAfterLastMutation)
        }
        _ => None,
    }
}

/// Task-class step median (p50) over historical per-session samples:
/// the upper median (odd counts: the middle value; even counts: the
/// higher of the two middle values — conservative, i.e. harder to
/// exceed). Returns `None` below
/// [`COSTLY_SUCCESS_MIN_HISTORY_SAMPLES`] usable (>0) samples, where
/// a median would be noise and the absolute fallback applies.
#[must_use]
pub fn task_p50_steps(samples: &[usize]) -> Option<usize> {
    let mut usable: Vec<usize> = samples.iter().copied().filter(|&n| n > 0).collect();
    if usable.len() < COSTLY_SUCCESS_MIN_HISTORY_SAMPLES {
        return None;
    }
    usable.sort_unstable();
    Some(usable[usable.len() / 2])
}

/// Why this turn is a *costly success* (pc12 triggers (a)–(d)), in
/// stable order; empty when the turn is not a verified success or
/// carries none of the costly signals. A cheap clean success (few
/// steps, no errors, no correction, no nudge) yields an empty vec,
/// as does every cancelled turn.
#[must_use]
pub fn costly_success_reasons(signal: &TurnSignal) -> Vec<CostlySuccessReason> {
    if !signal.verified_success() {
        return Vec::new();
    }
    let mut reasons = Vec::new();
    let steps_costly = match signal.task_p50_steps {
        // With history: strictly over the task-class p50.
        Some(p50) => signal.steps > p50,
        // Without usable history: the absolute floor.
        None => signal.steps >= COSTLY_SUCCESS_FALLBACK_MIN_STEPS,
    };
    if steps_costly {
        reasons.push(CostlySuccessReason::StepsOverP50);
    }
    if signal.recovered_tool_error {
        reasons.push(CostlySuccessReason::RecoveredToolError);
    }
    if signal.user_correction {
        reasons.push(CostlySuccessReason::UserCorrection);
    }
    if signal.loop_guard_nudged {
        reasons.push(CostlySuccessReason::LoopGuardHit);
    }
    reasons
}

/// Whether this turn is a verified success that was expensive to
/// reach and should distil end-of-episode (see
/// [`costly_success_reasons`]).
#[must_use]
pub fn is_costly_success(signal: &TurnSignal) -> bool {
    !costly_success_reasons(signal).is_empty()
}

/// Verified-signal gate for post-turn reflection (T9/E13): only
/// real, checkable signals justify a Reviewer call and a persisted
/// reflection — a tool error that was later recovered (clean finish
/// after an error), a user correction at turn start, or a failed
/// check (explicit failure signal / non-clean failure finish).
/// Quiet stops, loop-guard repeats and step exhaustion alone are
/// NOT verified signals: persisting a narrative about them taught
/// the loop from unverified outcomes.
#[must_use]
pub fn has_verified_reflection_signal(signal: &TurnSignal) -> bool {
    if signal.cancelled {
        return false;
    }
    signal.user_correction
        || signal.explicit_outcome == Some(false)
        || (signal.tool_errors && (signal.finished_cleanly || signal.label() == "failure"))
}

/// Whether a post-turn reflection is due for this signal: the
/// verified-signal gate ([`has_verified_reflection_signal`]) — a
/// recovered tool error on a verified success (costly success), a
/// user correction, a failed check (explicit failure), or a failure
/// finish carrying tool errors. Cancelled turns never fire; a cheap
/// clean turn never fires. A costly success via steps-over-p50 alone
/// (no error/correction) does NOT persist a reflection — it is
/// measured by the holdout report instead (T9: no narrative from
/// unverified outcomes).
#[must_use]
pub fn reflection_needed(signal: &TurnSignal) -> bool {
    has_verified_reflection_signal(signal)
}

/// Whether a user message OPENS with a correction marker (`nein`,
/// `falsch`, `stop`, `wrong`, `no`, `nicht so` — case-insensitive,
/// leading punctuation/whitespace ignored). Such a message means
/// the previous approach failed: the agent counts it as a
/// reflection trigger for the (still to be written) reflection of
/// the turn it opens, whose transcript tail contains the corrected
/// exchange. Keep this token list small and explicit — over-firing
/// here costs a Reviewer call per turn.
#[must_use]
pub fn is_user_correction(text: &str) -> bool {
    let normalized = text
        .trim_start()
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    if let Some(rest) = normalized.strip_prefix("nicht so") {
        // Word boundary after the two-word marker.
        return rest.is_empty() || rest.starts_with(|c: char| !c.is_alphanumeric());
    }
    let first = normalized
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or_default();
    matches!(first, "nein" | "falsch" | "stop" | "wrong" | "no")
}

/// Sum of effective importance over the newest `window` entries.
/// The Generative-Agents reflection trigger input.
#[must_use]
pub fn importance_sum_recent(entries: &[primecortex_types::MemoryEntry], window: usize) -> i32 {
    let mut sorted: Vec<i32> = entries.iter().map(|e| e.effective_importance()).collect();
    // Entries arrive newest-first from the store; take the window as-is
    // (callers pass store order). Sum without re-sorting by importance.
    sorted.truncate(window);
    sorted.iter().sum()
}

/// Whether a periodic reflection is due for `entries`
/// (importance sum over the newest `window` crosses `threshold`).
#[must_use]
pub fn reflection_due(
    entries: &[primecortex_types::MemoryEntry],
    window: usize,
    threshold: i32,
) -> Option<(i32, usize)> {
    let sum = importance_sum_recent(entries, window);
    if sum >= threshold && threshold > 0 {
        Some((sum, window.min(entries.len())))
    } else {
        None
    }
}

/// Whether a stored reflection may be injected into a later prompt
/// (Wave 4 item 11): only reflections whose trigger came from
/// verified evidence or an explicit failure signal at write time.
/// Both eligible kinds are only persistable through the outcome
/// pass's verified-signal gates — `CostlySuccess` fires solely on
/// evidence-backed `verified_success()` turns (item 10), and a
/// `TurnOutcome{outcome: "failure"}` reflection is written only
/// when `reflection_needed` held (explicit failure signal, user
/// correction, or a tool-error turn). `Manual`, `ImportanceSum`,
/// `PlaybookDistill` and success-outcome reflections carry no such
/// evidence and never inject.
#[must_use]
pub fn reflection_trigger_eligible(trigger: &ReflectionTrigger) -> bool {
    match trigger {
        ReflectionTrigger::CostlySuccess { .. } => true,
        ReflectionTrigger::TurnOutcome { outcome } => *outcome == "failure",
        ReflectionTrigger::ImportanceSum { .. }
        | ReflectionTrigger::Manual
        | ReflectionTrigger::PlaybookDistill => false,
    }
}

/// Render recent reflections as a prompt section (newest last,
/// capped at [`MAX_REFLECTION_CHARS`]; the agent injects it into the
/// transient dynamic user suffix, not the stable system prompt).
/// Empty input → empty string.
#[must_use]
pub fn render_reflections(reflections: &[Reflection]) -> String {
    if reflections.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n## Reflections from earlier turns\n");
    let take = reflections.len().min(MAX_REFLECTIONS_IN_PROMPT);
    for reflection in &reflections[reflections.len() - take..] {
        out.push_str(&format!(
            "- [{}] {}\n",
            reflection.trigger.label(),
            reflection.text
        ));
        if out.len() >= MAX_REFLECTION_CHARS {
            break;
        }
    }
    if out.len() > MAX_REFLECTION_CHARS {
        // LEARN-5: char-boundary safe cap — byte-index truncate()
        // panics when the cap lands mid-char on multibyte text.
        out = out.chars().take(MAX_REFLECTION_CHARS).collect();
    }
    out
}

/// The reflector: writes verbal reflections via a provider and
/// persists them. Provider failure, empty output, or a fake
/// provider persists NOTHING (T9: no heuristic templates or fake
/// text are ever stored as reflections).
pub struct Reflector {
    provider: Arc<dyn primecortex_provider::Provider>,
    /// Reasoning effort for Reviewer calls. Empty (the default) =
    /// provider default — deliberately NOT a hardcoded `max`:
    /// reflection is a cheap narrating call and must not burn the
    /// main turn's reasoning budget. Callers pass their configured
    /// Reviewer effort via [`Reflector::with_reasoning_effort`].
    reasoning_effort: String,
}

impl Reflector {
    /// Build from a resolved provider (the CLI resolves the Reviewer
    /// role through routing; tests inject a fake).
    #[must_use]
    pub fn new(provider: Arc<dyn primecortex_provider::Provider>) -> Self {
        Self {
            provider,
            reasoning_effort: String::new(),
        }
    }

    /// Set the reasoning effort sent on Reviewer calls (empty =
    /// provider default). Returns `self` for chaining.
    #[must_use]
    pub fn with_reasoning_effort(mut self, reasoning_effort: impl Into<String>) -> Self {
        self.reasoning_effort = reasoning_effort.into();
        self
    }

    /// Reflect on one finished turn: prompt the provider with the
    /// turn's transcript tail + outcome, store the result.
    pub async fn reflect_on_turn(
        &self,
        store: &crate::session_store::SessionStore,
        session_id: &str,
        outcome: &str,
        history: &[Message],
        evidence_ids: Vec<String>,
    ) -> Result<Reflection> {
        let trigger = ReflectionTrigger::TurnOutcome {
            outcome: match outcome {
                "success" => "success",
                "neutral" => "neutral",
                _ => "failure",
            },
        };
        self.reflect_on_turn_with_trigger(
            store,
            session_id,
            outcome,
            trigger,
            history,
            evidence_ids,
        )
        .await
    }

    /// Distil one COSTLY SUCCESS (pc12): same Reflector path as
    /// [`Reflector::reflect_on_turn`], but the persisted trigger is
    /// [`ReflectionTrigger::CostlySuccess`] with `reasons` and the
    /// prompt outcome stays honestly success-classified:
    /// `success (costly: <reasons>)`. Never stored as a failure.
    pub async fn reflect_costly_success_on_turn(
        &self,
        store: &crate::session_store::SessionStore,
        session_id: &str,
        reasons: &[CostlySuccessReason],
        history: &[Message],
        evidence_ids: Vec<String>,
    ) -> Result<Reflection> {
        let joined = reasons
            .iter()
            .map(|r| r.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let outcome = format!("success (costly: {joined})");
        let trigger = ReflectionTrigger::CostlySuccess {
            reasons: reasons.to_vec(),
        };
        self.reflect_on_turn_with_trigger(
            store,
            session_id,
            &outcome,
            trigger,
            history,
            evidence_ids,
        )
        .await
    }

    /// Shared turn-reflection body: prompt the provider with the
    /// transcript tail + `outcome` label, fall back to a
    /// deterministic template, persist under the explicit `trigger`.
    async fn reflect_on_turn_with_trigger(
        &self,
        store: &crate::session_store::SessionStore,
        session_id: &str,
        outcome: &str,
        trigger: ReflectionTrigger,
        history: &[Message],
        evidence_ids: Vec<String>,
    ) -> Result<Reflection> {
        let is_costly = matches!(trigger, ReflectionTrigger::CostlySuccess { .. });
        let tail = if is_costly {
            let digest = render_episode_digest(history);
            if digest.trim().is_empty() {
                render_tail(history, 6)
            } else {
                digest
            }
        } else {
            render_tail(history, 6)
        };
        let system_prompt = if is_costly {
            "You extract ONE concrete, falsifiable engineering lesson from a costly-success \
             coding episode. State exact file paths, symbol/config names, CLI commands or \
             invariants that save steps next time (at most 2 sentences). NEVER output vague \
             advice like 'read files carefully' or 'verify before finishing'. Output only \
             the lesson text."
        } else {
            "You write short episodic reflections (Reflexion style). \
             In at most 3 sentences, name what worked, what failed, \
             and the concrete adjustment for next time. Output only \
             the reflection text."
        };
        if self.provider.slug() == "fake" {
            return Err(reflection_error(
                "reflector provider is the deterministic fake; nothing persisted",
            ));
        }
        let req = primecortex_provider::CompletionRequest {
            system: system_prompt.to_owned(),
            messages: vec![Message::user(format!(
                "Outcome: {outcome}\nTranscript tail:\n{tail}"
            ))],
            tools: Vec::new(),
            reasoning_effort: self.reasoning_effort.clone(),
            max_tokens: Some(MAX_REFLECTION_TOKENS),
            response_format: None,
        };
        let text = match self.provider.stream(req).await {
            Ok(mut stream) => {
                use futures::StreamExt as _;
                let mut acc = String::new();
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => acc.push_str(&t),
                        Ok(_) => {}
                        Err(_) => {
                            acc.clear();
                            break;
                        }
                    }
                }
                acc
            }
            Err(_) => String::new(),
        };
        if text.trim().is_empty() {
            // Provider failure / empty reply: persist NOTHING (T9).
            // A labelled heuristic template is not a reflection and
            // must never reach the store or a distilled lesson.
            return Err(reflection_error(
                "reflector provider returned no text; nothing persisted",
            ));
        }
        let text: String = text.trim().chars().take(2_000).collect();
        let reflection = Reflection {
            session_id: session_id.to_owned(),
            trigger,
            text,
            evidence_ids,
            created_at: chrono::Utc::now().timestamp(),
        };
        store.add_reflection(&reflection)?;
        Ok(reflection)
    }

    /// Reflect over recent memories when the importance trigger fires
    /// (or unconditionally for `manual`). Returns the reflection when
    /// one was written.
    pub async fn reflect_on_memories(
        &self,
        store: &crate::session_store::SessionStore,
        memory: &primecortex_memory::MemoryStore,
        session_id: &str,
        trigger: ReflectionTrigger,
        window: usize,
    ) -> Result<Option<Reflection>> {
        let recent = memory.recent_entries(window)?;
        if recent.is_empty() {
            return Ok(None);
        }
        let mut body = String::new();
        let mut evidence = Vec::new();
        for entry in &recent {
            body.push_str(&format!(
                "- (importance {}) {}\n",
                entry.effective_importance(),
                entry.text
            ));
            evidence.push(entry.id.to_string());
        }
        if self.provider.slug() == "fake" {
            return Ok(None);
        }
        let req = primecortex_provider::CompletionRequest {
            system: "You write short episodic reflections (Generative Agents style) over \
                     recent memories. Name the 2-3 most important patterns and what to \
                     do differently. Output only the reflection text."
                .to_owned(),
            messages: vec![Message::user(format!("Recent memories:\n{body}"))],
            tools: Vec::new(),
            reasoning_effort: self.reasoning_effort.clone(),
            max_tokens: Some(MAX_REFLECTION_TOKENS),
            response_format: None,
        };
        let text = match self.provider.stream(req).await {
            Ok(mut stream) => {
                use futures::StreamExt as _;
                let mut acc = String::new();
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => acc.push_str(&t),
                        Ok(_) => {}
                        Err(_) => {
                            acc.clear();
                            break;
                        }
                    }
                }
                acc
            }
            Err(_) => String::new(),
        };
        if text.trim().is_empty() {
            // Provider failure/empty: persist nothing (T9).
            return Ok(None);
        }
        let text: String = text.trim().chars().take(2_000).collect();
        let reflection = Reflection {
            session_id: session_id.to_owned(),
            trigger,
            text,
            evidence_ids: evidence,
            created_at: chrono::Utc::now().timestamp(),
        };
        store.add_reflection(&reflection)?;
        Ok(Some(reflection))
    }

    /// Distil ONE concrete, verifiable mechanism rule from the full episode
    /// digest (goal + tool errors + edits + passing checks), gated through
    /// [`primecortex_memory::lessons::check_lesson_specificity`]. Returns `None`
    /// when the model reports no actionable rule or produces vague prose.
    pub async fn distill_mechanism_lesson(
        &self,
        history: &[Message],
        outcome: &str,
    ) -> Option<DistilledMechanism> {
        let digest = render_episode_digest(history);
        if digest.trim().is_empty() {
            return None;
        }
        let schema = serde_json::json!({
            "type": "json_schema",
            "json_schema": {
                "name": "distilled_mechanism_lesson",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": {
                        "rule": { "type": "string" },
                        "trigger": { "type": "string", "enum": ["first_touch", "on_failure", "task_start"] },
                        "scope_hint": { "type": ["string", "null"] },
                        "error_hint": { "type": ["string", "null"] }
                    },
                    "required": ["rule", "trigger", "scope_hint", "error_hint"],
                    "additionalProperties": false
                }
            }
        });
        let req = primecortex_provider::CompletionRequest {
            system: "You extract ONE concrete, reusable repository/tool convention or invariant \
                     from a coding episode. State exact file names, config keys, syntax/attributes, \
                     CLI flags, or verification rules (e.g. 'When adding a file under benches/, \
                     append its stem to manifest.txt'). NEVER output generic advice like 'read \
                     files carefully' or 'run tests'. If no concrete convention was uncovered, set \
                     `rule` to an empty string."
                .to_owned(),
            messages: vec![Message::user(format!(
                "Outcome: {outcome}\nEpisode digest:\n{digest}"
            ))],
            tools: Vec::new(),
            reasoning_effort: self.reasoning_effort.clone(),
            max_tokens: Some(400),
            response_format: Some(schema),
        };
        let mut raw = String::new();
        if let Ok(mut stream) = self.provider.stream(req).await {
            use futures::StreamExt as _;
            while let Some(event) = stream.next().await {
                match event {
                    Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => raw.push_str(&t),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
        }
        parse_distilled_mechanism(&raw)
    }
}

/// Concrete mechanism rule extracted by [`Reflector::distill_mechanism_lesson`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistilledMechanism {
    /// Actionable invariant / rule text (already specificity-checked).
    pub rule: String,
    /// `first_touch` | `on_failure` | `task_start`.
    pub trigger: String,
    /// Optional path/glob hint.
    pub scope_hint: Option<String>,
    /// Optional raw error substring to normalize as `error_signature`.
    pub error_hint: Option<String>,
}

fn parse_distilled_mechanism(raw: &str) -> Option<DistilledMechanism> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let json_slice = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .map(|s| s.trim().trim_end_matches("```").trim())
        .unwrap_or(trimmed);
    let parsed: serde_json::Value = serde_json::from_str(json_slice).ok()?;
    let rule = parsed.get("rule")?.as_str()?.trim();
    if rule.is_empty() {
        return None;
    }
    let trigger = parsed
        .get("trigger")
        .and_then(|v| v.as_str())
        .unwrap_or("first_touch")
        .trim()
        .to_owned();
    let scope_hint = parsed
        .get("scope_hint")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let error_hint = parsed
        .get("error_hint")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let verdict = primecortex_memory::lessons::check_lesson_specificity(
        rule,
        scope_hint.as_deref().unwrap_or(""),
        error_hint.as_deref(),
    );
    if !verdict.passed {
        return None;
    }
    Some(DistilledMechanism {
        rule: rule.chars().take(500).collect(),
        trigger,
        scope_hint,
        error_hint,
    })
}

/// Compact full-episode digest (user goal + tool calls/results + errors + edits),
/// avoiding the blind spot of `render_tail(history, 6)` where early failures
/// and key file paths get truncated away.
#[must_use]
pub fn render_episode_digest(history: &[Message]) -> String {
    let start = history
        .iter()
        .rposition(|m| m.role == primecortex_types::Role::User)
        .unwrap_or(0);
    let slice = &history[start..];
    let mut out = String::new();
    for msg in slice {
        match msg.role {
            primecortex_types::Role::User => {
                let txt: String = msg.plain_text().chars().take(600).collect();
                if !txt.is_empty() {
                    out.push_str(&format!("[user] {txt}\n"));
                }
            }
            primecortex_types::Role::Assistant => {
                for part in &msg.content {
                    match part {
                        primecortex_types::ContentPart::ToolCall {
                            name, arguments, ..
                        } => {
                            let arg_preview: String =
                                arguments.to_string().chars().take(220).collect();
                            out.push_str(&format!("[call] {name} {arg_preview}\n"));
                        }
                        primecortex_types::ContentPart::Text { text }
                            if !text.trim().is_empty() =>
                        {
                            let preview: String = text.trim().chars().take(240).collect();
                            out.push_str(&format!("[assistant] {preview}\n"));
                        }
                        _ => {}
                    }
                }
            }
            primecortex_types::Role::Tool => {
                for part in &msg.content {
                    if let primecortex_types::ContentPart::ToolResult {
                        name,
                        content,
                        is_error,
                        ..
                    } = part
                    {
                        let snippet: String = content.to_string().chars().take(280).collect();
                        let tag = if *is_error { "ERR" } else { "OK" };
                        out.push_str(&format!("[tool:{tag}] {name}: {snippet}\n"));
                    }
                }
            }
            primecortex_types::Role::System => {}
        }
        if out.chars().count() >= 3_600 {
            break;
        }
    }
    out.chars().take(3_600).collect()
}

fn render_tail(history: &[Message], max_messages: usize) -> String {
    let start = history.len().saturating_sub(max_messages);
    let mut out = String::new();
    for message in &history[start..] {
        let role = match message.role {
            primecortex_types::Role::User => "user",
            primecortex_types::Role::Assistant => "assistant",
            primecortex_types::Role::System => "system",
            primecortex_types::Role::Tool => "tool",
        };
        let text: String = message.plain_text().chars().take(500).collect();
        if !text.is_empty() {
            out.push_str(&format!("[{role}] {text}\n"));
        }
    }
    out
}

///-injection helper on the session store (kept here so the SQL lives
/// next to the reflection semantics; delegates to `SessionStore`).
pub fn recent_reflections_for_prompt(
    store: &crate::session_store::SessionStore,
    session_id: &str,
) -> Result<Vec<Reflection>> {
    store.list_reflections(session_id, MAX_REFLECTIONS_IN_PROMPT * 2)
}

/// Error helper mirroring the crate taxonomy (no unwrap in library code).
pub fn reflection_error(message: impl Into<String>) -> PrimeCortexError {
    PrimeCortexError::Storage(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;

    /// Non-fake scripted reviewer for reflector tests (slug != "fake"
    /// so the T9 fake guard does not skip persistence).
    struct ScriptedReviewer {
        reply: String,
        fail: bool,
        captured: std::sync::Arc<std::sync::Mutex<Vec<primecortex_provider::CompletionRequest>>>,
    }

    impl ScriptedReviewer {
        fn new(reply: &str) -> Arc<Self> {
            Arc::new(Self {
                reply: reply.to_owned(),
                fail: false,
                captured: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            })
        }
        fn failing() -> Arc<Self> {
            Arc::new(Self {
                reply: String::new(),
                fail: true,
                captured: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            })
        }
    }

    #[async_trait::async_trait]
    impl primecortex_provider::Provider for ScriptedReviewer {
        fn slug(&self) -> &str {
            "scripted-reviewer"
        }
        fn default_model(&self) -> &str {
            "scripted-model"
        }
        async fn stream(
            &self,
            req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            self.captured.lock().expect("capture lock").push(req);
            if self.fail {
                return Err(PrimeCortexError::Storage("scripted failure".into()));
            }
            let events = vec![
                Ok(primecortex_provider::ProviderEvent::TextDelta(
                    self.reply.clone(),
                )),
                Ok(primecortex_provider::ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
    use primecortex_types::{MemoryEntry, MemoryKind};

    #[tokio::test]
    async fn fake_reflector_writes_text_and_next_turn_sees_it() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let session = primecortex_types::Session::new_draft("fake", "fake-model", "/tmp");
        store.save(&session, &[Message::user("hi")]).expect("save");
        let reflector = Reflector::new(ScriptedReviewer::new(
            "Reproduce races before patching; blind fixes failed twice.",
        ) as Arc<dyn primecortex_provider::Provider>);
        let history = vec![
            Message::user("fix the flaky test"),
            Message {
                role: primecortex_types::Role::Assistant,
                content: vec![primecortex_types::ContentPart::Text {
                    text: "patched blindly".to_owned(),
                }],
            },
        ];
        let reflection = reflector
            .reflect_on_turn(
                &store,
                &session.id.to_string(),
                "failure",
                &history,
                vec!["mem-1".to_owned()],
            )
            .await
            .expect("reflect");
        assert!(
            reflection.text.contains("Reproduce races"),
            "{}",
            reflection.text
        );
        assert_eq!(reflection.evidence_ids, vec!["mem-1".to_owned()]);

        let listed = store
            .list_reflections(&session.id.to_string(), 10)
            .expect("list");
        assert_eq!(listed.len(), 1);
        let section = render_reflections(&listed);
        assert!(section.contains("Reproduce races"), "{section}");
        assert!(section.contains("turn_outcome"), "{section}");
    }

    #[test]
    fn importance_threshold_triggers_reflection_with_evidence() {
        let mut entries = Vec::new();
        for i in 0..12 {
            let mut e = MemoryEntry::new(MemoryKind::Lesson, format!("lesson {i}"));
            e.importance = Some(9);
            e.last_used_at = 1_700_000_000 - i;
            entries.push(e);
        }
        // 12 * 9 = 108 >= 100 over a window of 12.
        let due = reflection_due(&entries, 12, REFLECTION_IMPORTANCE_THRESHOLD);
        assert_eq!(due, Some((108, 12)));
        assert_eq!(importance_sum_recent(&entries, 12), 108);
        // Below threshold: no reflection due.
        assert_eq!(
            reflection_due(&entries, 5, REFLECTION_IMPORTANCE_THRESHOLD),
            None
        );
    }

    #[tokio::test]
    async fn memory_reflection_cites_evidence_ids() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let memory = primecortex_memory::MemoryStore::in_memory().expect("memory");
        let mut e = MemoryEntry::new(MemoryKind::Lesson, "always run clippy first");
        e.importance = Some(9);
        let kept = memory.upsert(&e).expect("upsert");
        let reflector = Reflector::new(ScriptedReviewer::new(
            "Clippy-first is the dominant pattern; keep it.",
        ) as Arc<dyn primecortex_provider::Provider>);
        let reflection = reflector
            .reflect_on_memories(
                &store,
                &memory,
                "s-mem",
                ReflectionTrigger::ImportanceSum {
                    sum: 108,
                    window: 12,
                },
                12,
            )
            .await
            .expect("reflect")
            .expect("some reflection");
        assert_eq!(reflection.evidence_ids, vec![kept]);
        assert!(
            reflection.text.contains("Clippy-first"),
            "{}",
            reflection.text
        );
    }
    #[test]
    fn trigger_json_round_trips_losslessly() {
        let outcome = ReflectionTrigger::TurnOutcome { outcome: "success" };
        assert_eq!(
            ReflectionTrigger::from_json(&outcome.to_json(), outcome.label()),
            outcome
        );
        let neutral = ReflectionTrigger::TurnOutcome { outcome: "neutral" };
        assert_eq!(
            ReflectionTrigger::from_json(&neutral.to_json(), neutral.label()),
            neutral
        );
        let sum = ReflectionTrigger::ImportanceSum {
            sum: 108,
            window: 12,
        };
        assert_eq!(
            ReflectionTrigger::from_json(&sum.to_json(), sum.label()),
            sum
        );
        // Legacy rows (no JSON) fall back to the label parse.
        assert_eq!(
            ReflectionTrigger::from_json("{}", "importance_sum"),
            ReflectionTrigger::ImportanceSum { sum: 0, window: 0 }
        );
        assert_eq!(
            ReflectionTrigger::from_label("manual"),
            ReflectionTrigger::Manual
        );
    }

    #[test]
    fn outcome_label_success_needs_evidence_neutral_is_default_clean() {
        // Clean text-only turn: no executed tool, no explicit signal.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 0, None),
            "neutral"
        );
        // Clean + executed tool -> success.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 2, None),
            "success"
        );
        // Clean + explicit signal -> success without tools.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 0, Some(true)),
            "success"
        );
        // Explicit failure signal wins over everything clean.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 3, Some(false)),
            "failure"
        );
        // Tool errors block success even with executed tools.
        assert_eq!(
            turn_outcome_label(true, false, false, true, 3, Some(true)),
            "neutral"
        );
        // Not clean / cancelled / exhausted -> failure.
        assert_eq!(
            turn_outcome_label(false, false, false, false, 5, Some(true)),
            "failure"
        );
        assert_eq!(
            turn_outcome_label(true, true, false, false, 5, Some(true)),
            "failure"
        );
        assert_eq!(
            turn_outcome_label(true, false, true, false, 5, None),
            "failure"
        );
    }

    #[test]
    fn reflection_needed_only_on_real_signal() {
        let clean_text = TurnSignal {
            finished_cleanly: true,
            ..Default::default()
        };
        assert!(!reflection_needed(&clean_text), "normal chat: no reflect");
        let clean_tool_success = TurnSignal {
            finished_cleanly: true,
            tools_executed: 2,
            ..Default::default()
        };
        assert_eq!(clean_tool_success.label(), "success");
        assert!(
            !reflection_needed(&clean_tool_success),
            "success is recorded, not narrated"
        );
        let tool_error = TurnSignal {
            finished_cleanly: true,
            tool_errors: true,
            tools_executed: 1,
            ..Default::default()
        };
        assert!(reflection_needed(&tool_error));
        let quiet = TurnSignal {
            quiet_stop: true,
            ..Default::default()
        };
        assert!(
            !reflection_needed(&quiet),
            "quiet stop alone is unverified (T9)"
        );
        let loop_guard = TurnSignal {
            loop_guard_stopped: true,
            ..Default::default()
        };
        assert!(
            !reflection_needed(&loop_guard),
            "loop-guard repeat alone is unverified (T9)"
        );
        let correction = TurnSignal {
            finished_cleanly: true,
            tools_executed: 1,
            user_correction: true,
            ..Default::default()
        };
        assert!(
            reflection_needed(&correction),
            "user correction is a signal even on a success turn"
        );
        let failure = TurnSignal::default();
        assert_eq!(failure.label(), "failure");
        assert!(
            !reflection_needed(&failure),
            "failure finish without tool errors / failed check is unverified (T9)"
        );
        let checked_failure = TurnSignal {
            explicit_outcome: Some(false),
            ..Default::default()
        };
        assert!(reflection_needed(&checked_failure), "failed check fires");
    }

    fn verified_signal() -> TurnSignal {
        TurnSignal {
            finished_cleanly: true,
            tools_executed: 2,
            steps: 3,
            // Wave 4 item 10: verified means evidence-backed, not
            // merely tool-running (fixture names the evidence).
            verification: Some(VerificationEvidence::TestsPassedAfterLastMutation),
            ..Default::default()
        }
    }

    #[test]
    fn costly_success_each_trigger_a_to_d_fires() {
        // (a) steps over the fallback floor (no history): 15 fires.
        let a = TurnSignal {
            steps: 15,
            ..verified_signal()
        };
        assert_eq!(
            costly_success_reasons(&a),
            vec![CostlySuccessReason::StepsOverP50],
            "(a) fallback steps>=15"
        );
        assert!(
            !reflection_needed(&a),
            "steps-over-p50 alone no longer narrates (T9 verified-signal gate)"
        );
        // (b) recovered tool error on a clean finish.
        let b = TurnSignal {
            tool_errors: true,
            recovered_tool_error: true,
            ..verified_signal()
        };
        assert_eq!(
            costly_success_reasons(&b),
            vec![CostlySuccessReason::RecoveredToolError],
            "(b) recovered tool error"
        );
        // The legacy label for (b) stays neutral (tool errors block
        // the plain success label) — the costly trigger is what
        // marks this episode, distinctly from failure.
        assert_eq!(b.label(), "neutral");
        assert!(b.verified_success());
        // (c) user correction at turn start on a verified success.
        let c = TurnSignal {
            user_correction: true,
            ..verified_signal()
        };
        assert_eq!(
            costly_success_reasons(&c),
            vec![CostlySuccessReason::UserCorrection],
            "(c) user correction"
        );
        // (d) loop-guard nudge, clean finish.
        let d = TurnSignal {
            tool_errors: true,
            loop_guard_nudged: true,
            ..verified_signal()
        };
        assert_eq!(
            costly_success_reasons(&d),
            vec![CostlySuccessReason::LoopGuardHit],
            "(d) loop-guard hit but clean finish"
        );
        // All four at once: stable (a)-(d) order.
        let all = TurnSignal {
            steps: 20,
            tool_errors: true,
            recovered_tool_error: true,
            user_correction: true,
            loop_guard_nudged: true,
            ..verified_signal()
        };
        assert_eq!(
            costly_success_reasons(&all),
            vec![
                CostlySuccessReason::StepsOverP50,
                CostlySuccessReason::RecoveredToolError,
                CostlySuccessReason::UserCorrection,
                CostlySuccessReason::LoopGuardHit,
            ]
        );
        assert!(is_costly_success(&all));
    }

    #[test]
    fn costly_success_cheap_clean_and_unverified_do_not_fire() {
        // Cheap clean success: few steps, no errors/correction/nudge.
        let cheap = verified_signal();
        assert_eq!(cheap.label(), "success");
        assert!(cheap.verified_success());
        assert!(costly_success_reasons(&cheap).is_empty());
        assert!(!reflection_needed(&cheap), "cheap success is not narrated");
        // Just under the fallback floor stays cheap.
        let under = TurnSignal {
            steps: COSTLY_SUCCESS_FALLBACK_MIN_STEPS - 1,
            ..verified_signal()
        };
        assert!(costly_success_reasons(&under).is_empty());
        // No substance evidence (clean text only): even 99 steps are
        // not a *verified* success, so nothing costly fires.
        let text_only = TurnSignal {
            finished_cleanly: true,
            tools_executed: 0,
            steps: 99,
            recovered_tool_error: true,
            user_correction: true,
            loop_guard_nudged: true,
            ..Default::default()
        };
        assert!(!text_only.verified_success());
        assert!(costly_success_reasons(&text_only).is_empty());
        // Loop-guard ABORT (not a nudge with clean finish) is a
        // failure end state, never a costly success.
        let aborted = TurnSignal {
            loop_guard_stopped: true,
            loop_guard_nudged: true,
            steps: 20,
            tools_executed: 2,
            ..Default::default()
        };
        assert!(costly_success_reasons(&aborted).is_empty());
        // Quiet stop: no substance, never costly.
        let quiet = TurnSignal {
            finished_cleanly: true,
            quiet_stop: true,
            tools_executed: 2,
            steps: 20,
            ..Default::default()
        };
        assert!(costly_success_reasons(&quiet).is_empty());
        // Explicit failure signal disqualifies despite clean finish.
        let explicit_fail = TurnSignal {
            explicit_outcome: Some(false),
            steps: 20,
            ..verified_signal()
        };
        assert!(costly_success_reasons(&explicit_fail).is_empty());
    }

    fn call_msg(id: &str, name: &str, arguments: serde_json::Value) -> Message {
        Message {
            role: primecortex_types::Role::Assistant,
            content: vec![primecortex_types::ContentPart::ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
            }],
        }
    }

    fn result_msg(id: &str, name: &str, is_error: bool) -> Message {
        // Shell-like results carry a real exit envelope (the actual
        // shell tool always returns ok-shaped output; exit status is
        // in the payload — LEARN-1), so fixtures mirror that shape.
        let content = if name == "shell.run" || name == "code.exec" || name.starts_with("shell.") {
            serde_json::json!({
                "exit_code": if is_error { 101 } else { 0 },
                "timed_out": false,
            })
        } else {
            serde_json::json!("ok")
        };
        Message {
            role: primecortex_types::Role::Tool,
            content: vec![primecortex_types::ContentPart::ToolResult {
                tool_call_id: id.to_owned(),
                name: name.to_owned(),
                content,
                is_error,
            }],
        }
    }

    fn mutating(name: &str) -> bool {
        name == "fs.edit" || name == "fs.write"
    }

    // Wave 4 item 10: running tools is not verification. (This test
    // is the old-code proof: under the pre-existing
    // `tools_executed > 0` arm it asserted false against a rule
    // that returned true — verified by reverting the arm locally.)
    #[test]
    fn tools_ran_without_check_is_not_verified() {
        let history = vec![
            Message::user("fix the widget"),
            call_msg(
                "c1",
                "fs.read",
                serde_json::json!({"path": "src/widget.rs"}),
            ),
            result_msg("c1", "fs.read", false),
            call_msg(
                "c2",
                "fs.edit",
                serde_json::json!({"path": "src/widget.rs"}),
            ),
            result_msg("c2", "fs.edit", false),
        ];
        assert_eq!(
            derive_verification_evidence(&history, None, &mutating),
            None,
            "edit ran but no check passed"
        );
        let signal = TurnSignal {
            finished_cleanly: true,
            tools_executed: 2,
            verification: derive_verification_evidence(&history, None, &mutating),
            ..Default::default()
        };
        assert!(
            !signal.verified_success(),
            "tools ran, no check -> not verified"
        );
    }

    #[test]
    fn passing_test_after_last_edit_verifies_turn() {
        let history = vec![
            Message::user("fix the widget"),
            call_msg(
                "c1",
                "fs.edit",
                serde_json::json!({"path": "src/widget.rs"}),
            ),
            result_msg("c1", "fs.edit", false),
            call_msg(
                "c2",
                "shell.run",
                serde_json::json!({"command": "cargo test"}),
            ),
            result_msg("c2", "shell.run", false),
        ];
        assert_eq!(
            derive_verification_evidence(&history, None, &mutating),
            Some(VerificationEvidence::TestsPassedAfterLastMutation)
        );
        let signal = TurnSignal {
            finished_cleanly: true,
            tools_executed: 2,
            verification: derive_verification_evidence(&history, None, &mutating),
            ..Default::default()
        };
        assert!(signal.verified_success());
    }

    #[test]
    fn passing_test_before_last_edit_does_not_verify() {
        let history = vec![
            Message::user("fix the widget"),
            call_msg(
                "c1",
                "shell.run",
                serde_json::json!({"command": "cargo test"}),
            ),
            result_msg("c1", "shell.run", false),
            call_msg(
                "c2",
                "fs.edit",
                serde_json::json!({"path": "src/widget.rs"}),
            ),
            result_msg("c2", "fs.edit", false),
        ];
        assert_eq!(
            derive_verification_evidence(&history, None, &mutating),
            None,
            "the passing check predates the last mutation"
        );
    }

    #[test]
    fn failing_test_after_edit_does_not_verify() {
        let history = vec![
            Message::user("fix the widget"),
            call_msg(
                "c1",
                "fs.edit",
                serde_json::json!({"path": "src/widget.rs"}),
            ),
            result_msg("c1", "fs.edit", false),
            call_msg(
                "c2",
                "shell.run",
                serde_json::json!({"command": "cargo test"}),
            ),
            result_msg("c2", "shell.run", true),
        ];
        assert_eq!(
            derive_verification_evidence(&history, None, &mutating),
            None,
            "error exit is not a passing check"
        );
    }

    fn result_msg_content(
        id: &str,
        name: &str,
        is_error: bool,
        content: serde_json::Value,
    ) -> Message {
        Message {
            role: primecortex_types::Role::Tool,
            content: vec![primecortex_types::ContentPart::ToolResult {
                tool_call_id: id.to_owned(),
                name: name.to_owned(),
                content,
                is_error,
            }],
        }
    }

    // LEARN-1: shell.run always returns is_error=false; a non-zero
    // exit_code (or a timeout) in the envelope must NOT count as a
    // passing check.
    #[test]
    fn shell_failing_exit_code_is_not_verification() {
        for content in [
            serde_json::json!({"exit_code": 101, "timed_out": false, "stdout": "FAILED"}),
            serde_json::json!({"exit_code": 0, "timed_out": true}),
        ] {
            let history = vec![
                Message::user("fix the widget"),
                call_msg(
                    "c1",
                    "fs.edit",
                    serde_json::json!({"path": "src/widget.rs"}),
                ),
                result_msg("c1", "fs.edit", false),
                call_msg(
                    "c2",
                    "shell.run",
                    serde_json::json!({"command": "cargo test"}),
                ),
                result_msg_content("c2", "shell.run", false, content),
            ];
            assert_eq!(
                derive_verification_evidence(&history, None, &mutating),
                None,
                "shell envelope without a clean exit must not verify"
            );
        }
        // Clean exit still verifies (pin the passing shape).
        let history = vec![
            Message::user("fix the widget"),
            call_msg(
                "c1",
                "fs.edit",
                serde_json::json!({"path": "src/widget.rs"}),
            ),
            result_msg("c1", "fs.edit", false),
            call_msg(
                "c2",
                "shell.run",
                serde_json::json!({"command": "cargo test"}),
            ),
            result_msg_content(
                "c2",
                "shell.run",
                false,
                serde_json::json!({"exit_code": 0, "timed_out": false}),
            ),
        ];
        assert_eq!(
            derive_verification_evidence(&history, None, &mutating),
            Some(VerificationEvidence::TestsPassedAfterLastMutation)
        );
    }

    // LEARN-1 amplifier: name-substring check detection must not
    // match unrelated tools ("latest_news" contains "test").
    #[test]
    fn check_name_substring_does_not_match_unrelated_tools() {
        assert!(!is_verification_call(
            "latest_news",
            &serde_json::json!({"query": "cargo test news"})
        ));
        assert!(is_verification_call(
            "run_tests",
            &serde_json::json!({"path": "x"})
        ));
    }

    // LEARN-5: multibyte reflection text must not panic the
    // byte-truncation in render_reflections.
    #[test]
    fn render_reflections_multibyte_text_does_not_panic() {
        let reflections = vec![Reflection {
            session_id: "s1".to_owned(),
            trigger: ReflectionTrigger::Manual,
            text: "😀".repeat(1_500),
            evidence_ids: Vec::new(),
            created_at: 1_700_000_000,
        }];
        let rendered = render_reflections(&reflections);
        assert!(rendered.chars().count() <= MAX_REFLECTION_CHARS);
        assert!(rendered.contains("Reflections from earlier turns"));
    }

    #[test]
    fn explicit_checker_outcome_verifies_without_tools() {
        let history = vec![Message::user("check the release")];
        assert_eq!(
            derive_verification_evidence(&history, Some(true), &mutating),
            Some(VerificationEvidence::CheckerPassed)
        );
        let signal = TurnSignal {
            finished_cleanly: true,
            tools_executed: 0,
            explicit_outcome: Some(true),
            verification: derive_verification_evidence(&history, Some(true), &mutating),
            ..Default::default()
        };
        assert!(signal.verified_success());
        // Allowlist shape pins (cargo subcommands, verify: marker).
        assert!(is_verification_call(
            "shell.run",
            &serde_json::json!({"command": "verify: cargo clippy -- -D warnings"})
        ));
        assert!(!is_verification_call(
            "shell.run",
            &serde_json::json!({"command": "cargo publish"})
        ));
        assert!(!is_verification_call(
            "fs.read",
            &serde_json::json!({"path": "src/widget.rs"})
        ));
    }

    #[test]
    fn costly_success_cancel_never_fires() {
        let cancelled = TurnSignal {
            cancelled: true,
            steps: 99,
            tool_errors: true,
            recovered_tool_error: true,
            user_correction: true,
            loop_guard_nudged: true,
            ..verified_signal()
        };
        assert!(!cancelled.verified_success());
        assert!(costly_success_reasons(&cancelled).is_empty());
        assert!(!is_costly_success(&cancelled));
        assert!(!reflection_needed(&cancelled), "cancel fires never");
    }

    #[test]
    fn costly_success_p50_median_and_threshold() {
        // Median needs >=3 usable samples; upper median for even n.
        assert_eq!(task_p50_steps(&[]), None);
        assert_eq!(task_p50_steps(&[7, 9]), None);
        assert_eq!(task_p50_steps(&[0, 0, 5]), None);
        assert_eq!(task_p50_steps(&[4, 8, 6]), Some(6));
        assert_eq!(task_p50_steps(&[1, 2, 3, 100]), Some(3));
        // With history: strictly over p50 fires, at p50 does not.
        let over = TurnSignal {
            steps: 11,
            task_p50_steps: Some(10),
            ..verified_signal()
        };
        assert_eq!(
            costly_success_reasons(&over),
            vec![CostlySuccessReason::StepsOverP50]
        );
        let at = TurnSignal {
            steps: 10,
            task_p50_steps: Some(10),
            ..verified_signal()
        };
        assert!(
            costly_success_reasons(&at).is_empty(),
            "at p50 is not over p50"
        );
    }

    #[test]
    fn costly_success_trigger_json_round_trips() {
        let trigger = ReflectionTrigger::CostlySuccess {
            reasons: vec![
                CostlySuccessReason::StepsOverP50,
                CostlySuccessReason::RecoveredToolError,
            ],
        };
        assert_eq!(trigger.label(), "costly_success");
        assert_eq!(
            ReflectionTrigger::from_json(&trigger.to_json(), trigger.label()),
            trigger
        );
        // Unknown reason names degrade away, never fail the parse.
        let degraded = ReflectionTrigger::from_json(
            r#"{"kind":"costly_success","outcome":"success","reasons":["loop_guard_hit","from_the_future"]}"#,
            "costly_success",
        );
        assert_eq!(
            degraded,
            ReflectionTrigger::CostlySuccess {
                reasons: vec![CostlySuccessReason::LoopGuardHit]
            }
        );
        // Legacy label-only rows keep the marked trigger.
        assert_eq!(
            ReflectionTrigger::from_label("costly_success"),
            ReflectionTrigger::CostlySuccess {
                reasons: Vec::new()
            }
        );
        // A costly trigger is never a failure turn-outcome.
        assert_ne!(
            trigger,
            ReflectionTrigger::TurnOutcome { outcome: "failure" }
        );
    }

    #[tokio::test]
    async fn costly_success_reflection_persists_marked_trigger_not_failure() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let reflector = Reflector::new(ScriptedReviewer::new(
            "Recovered by switching tools after the denied call; next time check the registry first.",
        ) as Arc<dyn primecortex_provider::Provider>);
        let history = vec![Message::user("fix it")];
        let reflection = reflector
            .reflect_costly_success_on_turn(
                &store,
                "s-costly",
                &[
                    CostlySuccessReason::RecoveredToolError,
                    CostlySuccessReason::UserCorrection,
                ],
                &history,
                Vec::new(),
            )
            .await
            .expect("reflect");
        let expected = ReflectionTrigger::CostlySuccess {
            reasons: vec![
                CostlySuccessReason::RecoveredToolError,
                CostlySuccessReason::UserCorrection,
            ],
        };
        assert_eq!(reflection.trigger, expected);
        assert_ne!(
            reflection.trigger,
            ReflectionTrigger::TurnOutcome { outcome: "failure" },
            "costly success must never be stored as failure"
        );
        // Store round-trip (trigger_json) restores the same trigger.
        let listed = store.list_reflections("s-costly", 10).expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].trigger, expected);
        assert!(listed[0].text.contains("Recovered by switching tools"));
    }

    #[test]
    fn user_correction_prefix_detection() {
        for yes in [
            "nein, so nicht",
            "Falsch gemacht",
            "stop that",
            "wrong approach",
            "no, use the other file",
            "nicht so, bitte anders",
            "  Nein!",
        ] {
            assert!(is_user_correction(yes), "{yes}");
        }
        for no in [
            "fix the parser",
            "nobody panic",    // "no" must be a whole first word
            "nichtsdestotroh", // "nicht so" needs its word boundary
            "stopover in Berlin",
            "",
        ] {
            assert!(!is_user_correction(no), "{no}");
        }
    }

    /// Provider that records the reasoning effort of its request.
    struct EffortCapture(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl primecortex_provider::Provider for EffortCapture {
        fn slug(&self) -> &str {
            "effort-cap"
        }
        fn default_model(&self) -> &str {
            "effort-model"
        }
        async fn stream(
            &self,
            req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            self.0
                .lock()
                .expect("lock")
                .push(req.reasoning_effort.clone());
            Ok(Box::pin(futures::stream::iter(vec![Ok(
                primecortex_provider::ProviderEvent::TextDelta("drei Saetze.".to_owned()),
            )])))
        }
    }

    #[tokio::test]
    async fn reflector_effort_defaults_empty_not_max() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let history = vec![Message::user("hi")];
        let cap = Arc::new(EffortCapture(std::sync::Mutex::new(Vec::new())));
        let reflector = Reflector::new(cap.clone());
        let _ = reflector
            .reflect_on_turn(&store, "s", "failure", &history, Vec::new())
            .await
            .expect("reflect");
        let reflector = Reflector::new(cap.clone()).with_reasoning_effort("low".to_owned());
        let _ = reflector
            .reflect_on_turn(&store, "s", "failure", &history, Vec::new())
            .await
            .expect("reflect");
        let seen = cap.0.lock().expect("lock").clone();
        assert_eq!(seen, vec![String::new(), "low".to_owned()]);
    }

    #[tokio::test]
    async fn fake_or_failing_reviewer_persists_nothing() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let history = vec![Message::user("fix it")];
        // Fake provider: guarded, nothing persisted.
        let fake = Reflector::new(Arc::new(FakeProvider::text_only("fake reflection text")));
        let res = fake
            .reflect_on_turn(&store, "s-fake", "failure", &history, Vec::new())
            .await;
        assert!(res.is_err(), "fake reviewer must be refused");
        assert_eq!(
            store.list_reflections("s-fake", 10).expect("list").len(),
            0,
            "fake text never persisted"
        );
        // Failing provider: nothing persisted (no heuristic template).
        let failing = Reflector::new(ScriptedReviewer::failing());
        let res = failing
            .reflect_on_turn(&store, "s-fail", "failure", &history, Vec::new())
            .await;
        assert!(res.is_err(), "provider failure must error, not template");
        assert_eq!(store.list_reflections("s-fail", 10).expect("list").len(), 0);
        // Empty reply: nothing persisted.
        let empty = Reflector::new(ScriptedReviewer::new(""));
        let res = empty
            .reflect_on_turn(&store, "s-empty", "failure", &history, Vec::new())
            .await;
        assert!(res.is_err());
        assert_eq!(
            store.list_reflections("s-empty", 10).expect("list").len(),
            0
        );
    }

    #[tokio::test]
    async fn reflector_call_caps_max_tokens() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let reviewer = ScriptedReviewer::new("one concrete lesson text");
        let captured = Arc::clone(&reviewer.captured);
        let reflector = Reflector::new(reviewer as Arc<dyn primecortex_provider::Provider>);
        let history = vec![Message::user("fix it")];
        reflector
            .reflect_on_turn(&store, "s-cap", "failure", &history, Vec::new())
            .await
            .expect("reflect");
        let reqs = captured.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].max_tokens, Some(MAX_REFLECTION_TOKENS));
    }

    #[test]
    fn reflection_needed_only_on_verified_signals() {
        let base = TurnSignal {
            finished_cleanly: true,
            tools_executed: 1,
            ..TurnSignal::default()
        };
        // Cheap clean success: no reflection.
        assert!(!reflection_needed(&base));
        // Recovered tool error on verified success: reflection.
        let recovered = TurnSignal {
            recovered_tool_error: true,
            tool_errors: true,
            ..base
        };
        assert!(reflection_needed(&recovered));
        // User correction: reflection.
        assert!(reflection_needed(&TurnSignal {
            user_correction: true,
            ..base
        }));
        // Failed check (explicit failure): reflection.
        assert!(reflection_needed(&TurnSignal {
            explicit_outcome: Some(false),
            ..base
        }));
        // Quiet stop alone: NO reflection (unverified outcome).
        assert!(!reflection_needed(&TurnSignal {
            quiet_stop: true,
            finished_cleanly: false,
            tools_executed: 0,
            ..TurnSignal::default()
        }));
        // Steps-over-p50 alone (costly but no error/correction): none.
        assert!(!reflection_needed(&TurnSignal { steps: 40, ..base }));
        // Cancelled: never.
        assert!(!reflection_needed(&TurnSignal {
            cancelled: true,
            user_correction: true,
            ..base
        }));
    }
}
