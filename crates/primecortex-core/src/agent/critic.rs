//! Fresh-context independent review at final-answer acceptance
//! (W6 T45): a single no-tools critic call with the same model,
//! fed only the original task, unified diffs of the files the
//! turn changed, and the executed commands with exit codes and
//! trailing output. The agent's prose, claims and confidence
//! never reach the critic, so a confident wrong answer cannot
//! talk it out of a real defect (arXiv 2611.05662).

use serde::{Deserialize, Serialize};

/// Review gate at final-answer acceptance: `off` never runs the
/// critic, `on` runs it on every workspace-changing clean finish,
/// `auto` (default) skips the cheap cases below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewMode {
    /// Never run the critic.
    Off,
    /// Run unless a verification command passed after the last
    /// edit, or the change is a single new output file.
    #[default]
    Auto,
    /// Run on every workspace-changing clean finish.
    On,
}

impl ReviewMode {
    /// Stable lowercase label (`off|auto|on`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::On => "on",
        }
    }

    /// Parse `off|auto|on` (trimmed, case-insensitive); anything
    /// else is `None` (the caller keeps its default).
    #[must_use]
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value?.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "on" => Some(Self::On),
            _ => None,
        }
    }
}

/// One critic finding: a file, what is wrong with it, and the
/// evidence (a diff hunk or command outcome) behind the claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewIssue {
    /// Changed file the problem sits in (`""` when the critic
    /// leaves it blank — kept, not invented).
    #[serde(default)]
    pub file: String,
    /// What is wrong.
    #[serde(default)]
    pub problem: String,
    /// Diff hunk or command evidence for the problem.
    #[serde(default)]
    pub evidence: String,
}

/// Parsed critic verdict. `Ok` covers a clean verdict AND every
/// malformed reply (logged by the caller) — a broken critic can
/// never block or loop a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewVerdict {
    /// No issues (or the reply did not parse into issues).
    Ok,
    /// Up to three concrete issues.
    Issues(Vec<ReviewIssue>),
}

/// Why the critic did not run: the `skipped_reason` of the
/// `review` trace event and the outcome's review field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTrace {
    /// `ok`, `issues`, `off`, `no_change`, `verified`, `answer_only`,
    /// `not_clean`, `cancelled`, `malformed` or `provider_error`.
    pub verdict: String,
    /// Findings when `verdict == "issues"` (empty otherwise).
    pub issues: Vec<ReviewIssue>,
    /// Provider-reported critic-call tokens (prompt + completion);
    /// `0` when the critic did not run or reported none.
    pub tokens: u64,
    /// Prompt-token half of [`Self::tokens`] (bench rows sum the
    /// split, so the critic's spend lands in the right column).
    pub prompt_tokens: u64,
    /// Completion-token half of [`Self::tokens`].
    pub completion_tokens: u64,
    /// Whether the diff section was truncated to the token budget.
    pub truncated: bool,
    /// Skip cause; `""` when the critic ran.
    pub skipped_reason: String,
}

impl Default for ReviewTrace {
    /// The pristine trace of a turn that never reviewed.
    fn default() -> Self {
        Self {
            verdict: "off".to_owned(),
            issues: Vec::new(),
            tokens: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            truncated: false,
            skipped_reason: "off".to_owned(),
        }
    }
}

impl ReviewTrace {
    /// JSON shape carried by the `review` trace event and the
    /// session export (`trace_event` in the critic module).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "verdict": self.verdict,
            "issues": self.issues.iter().map(|i| serde_json::json!({
                "file": i.file, "problem": i.problem, "evidence": i.evidence,
            })).collect::<Vec<_>>(),
            "tokens": self.tokens,
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "truncated": self.truncated,
            "skipped_reason": self.skipped_reason,
        })
    }
}

/// Default critic-input budget in estimated tokens (chars/4, the
/// same estimator the compaction budget uses): the diff section
/// is cut at this size and the truncation is recorded.
pub const DEFAULT_REVIEW_DIFF_TOKEN_BUDGET: usize = 6_000;
/// Max issues kept from one critic reply (spec: ≤ 3).
pub const MAX_REVIEW_ISSUES: usize = 3;
/// Hard cap on review rounds per turn (`--review-rounds` clamps).
pub const MAX_REVIEW_ROUNDS: usize = 2;
/// Trailing output lines kept per executed command.
pub const REVIEW_COMMAND_TAIL_LINES: usize = 20;

/// System prompt of the fresh-context critic call. Fixed text:
/// it never mentions the solver, its answers, or any claim.
pub const CRITIC_SYSTEM_PROMPT: &str = "You are an independent reviewer. You are given a task, the files \
changed while attempting it (as unified diffs or full new contents), and the commands \
that were executed with their exit codes and output. The author's own explanation is \
deliberately not included: judge only the artifacts and the evidence. Reply with one \
JSON object and nothing else: {\"verdict\":\"ok\",\"issues\":[]} when the changes satisfy \
the task, or {\"verdict\":\"issues\",\"issues\":[{\"file\":\"...\",\"problem\":\"...\",\
\"evidence\":\"...\"}]} with at most 3 issues otherwise. An issue needs concrete \
evidence from the diffs or the command results; do not invent problems, and do not \
flag style preferences. You do not see which files the author read, nor what the user told \
them in earlier chats: a value, option or input whose origin you cannot see is not an \
issue. When a named input does not exist and the obvious match was used instead, that is \
not an issue either.";

/// One changed file handed to the critic.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangedFile {
    /// Workspace-relative path.
    pub path: String,
    /// Unified diff against the turn-start content, or the full
    /// content for a newly created file.
    pub diff: String,
    /// Whether the file was newly created by this turn.
    pub created: bool,
}

/// One executed shell-like command handed to the critic.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutedCommand {
    /// Command text as dispatched.
    pub command: String,
    /// Exit code from the result envelope (`None` when the tool
    /// reported none — never guessed).
    pub exit_code: Option<i64>,
    /// stdout (falling back to stderr-bearing text), last lines.
    pub tail: String,
}

/// The facts the trigger rule and the critic request are built
/// from — everything derived from the turn slice, never from the
/// model's prose.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnChangeFacts {
    /// Files changed by fs.write/fs.edit/fs.delete/fs.move calls.
    pub fs_changed: Vec<String>,
    /// Files created by this turn (fs.write on a path that did
    /// not exist at turn start).
    pub fs_created: Vec<String>,
    /// Shell-like commands with exit codes and tails.
    pub commands: Vec<ExecutedCommand>,
    /// Other steps that failed, with the reason: they explain why the
    /// work took another way than the task names.
    pub failed_steps: Vec<String>,
    /// Whether any executed tool result was an error.
    pub any_tool_error: bool,
}

/// Outcome of [`review_decision`].
#[derive(Debug, Clone, PartialEq)]
pub enum ReviewDecision {
    /// Run the critic.
    Run,
    /// Skip with this reason (`off|no_change|verified|answer_only|
    /// not_clean|cancelled`).
    Skip(&'static str),
}

/// The exact trigger rule (W6 T45 §2), evaluated at a clean
/// final-answer acceptance:
///
/// - `off`: never.
/// - `on`: whenever the turn changed the workspace.
/// - `auto`: unless (a) a verification command passed after the
///   last edit ([`crate::reflect::TurnSignal::verification`] —
///   [`crate::reflect::VerificationEvidence::TestsPassedAfterLastMutation`]
///   or a checker pass), or (b) the change is limited to the
///   requested output file of a pure answer task: exactly one
///   newly created file, no other edits, no shell commands.
///
/// A turn that changed nothing never runs (no critic cost for
/// pure-answer turns); a turn that did not finish cleanly (or
/// was cancelled) is never reviewed either — there is no final
/// answer to accept.
#[must_use]
pub fn review_decision(
    mode: ReviewMode,
    facts: &TurnChangeFacts,
    verification: Option<crate::reflect::VerificationEvidence>,
    finished_cleanly: bool,
    cancelled: bool,
) -> ReviewDecision {
    if cancelled {
        return ReviewDecision::Skip("cancelled");
    }
    if mode == ReviewMode::Off {
        return ReviewDecision::Skip("off");
    }
    if !finished_cleanly {
        return ReviewDecision::Skip("not_clean");
    }
    if facts.fs_changed.is_empty() && facts.commands.is_empty() {
        return ReviewDecision::Skip("no_change");
    }
    if mode == ReviewMode::Auto {
        if verification.is_some() {
            return ReviewDecision::Skip("verified");
        }
        let answer_only = facts.fs_changed.len() == 1
            && facts.fs_created.len() == 1
            && facts.commands.is_empty()
            && !facts.any_tool_error;
        if answer_only {
            return ReviewDecision::Skip("answer_only");
        }
    }
    ReviewDecision::Run
}

/// Estimated-token truncation (chars/4 on a char boundary): cuts
/// `text` down to roughly `budget_tokens` estimated tokens and
/// reports whether anything was dropped.
#[must_use]
pub fn truncate_to_token_budget(text: &str, budget_tokens: usize) -> (String, bool) {
    let max_chars = budget_tokens.saturating_mul(4);
    if text.chars().count() <= max_chars {
        return (text.to_owned(), false);
    }
    let kept: String = text.chars().take(max_chars).collect();
    (
        format!("{kept}\n[review diff truncated at ~{budget_tokens} tokens]"),
        true,
    )
}

pub use super::critic_request::{
    build_critic_request, has_json_object, parse_critic_verdict, render_revision_note, trace_event,
};
