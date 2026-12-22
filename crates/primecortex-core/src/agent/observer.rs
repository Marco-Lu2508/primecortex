//! Approval seams ([`Approver`], [`AsyncApprover`]) and per-turn observer
//! facts/traits ([`TurnObserver`], [`ModelStepFacts`], [`ToolCallFacts`]).

use async_trait::async_trait;
use std::sync::Arc;

/// Human approval callback: returns true to allow a gated tool call.
///
/// Synchronous seam for in-process embedding (CLI prompts). Async hosts
/// use [`AsyncApprover`] instead; see [`Agent::with_async_approver`].
pub type Approver = Arc<dyn Fn(&str, &serde_json::Value) -> bool + Send + Sync>;

/// Async approval seam: asked before a `requires_approval` tool runs.
///
/// The session id is part of the question so one host bridge can serve
/// many sessions (Dirigent multiplexes one agent process per session,
/// but the bridge stays correct if that ever changes). Implementors
/// must be cancellation-friendly: the future is dropped when the turn
/// token fires, which hosts treat as "not approved".
#[async_trait]
pub trait AsyncApprover: Send + Sync {
    /// Decide whether `tool` with `arguments` may run in `session_id`.
    async fn approve(&self, session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool;

    /// Persist an "always allow this exact call" decision made
    /// through this approver's own UI (default: no-op — most hosts
    /// cannot save approvals). Implementations that offer an
    /// always/always-allow choice override this to append an
    /// exact-args `Allow` rule to the operator (data-dir) ruleset
    /// and save it; the rule then matches ONLY the identical
    /// `(tool, arguments)` call (see
    /// `PolicyRule::exact_args_for`). Called by the approver
    /// itself at answer time, never by the turn loop, so a plain
    /// one-time "yes" never becomes a saved rule.
    fn remember_approval(&self, _tool: &str, _arguments: &serde_json::Value) {}
}

/// Shared async approver handle.
pub type SharedAsyncApprover = Arc<dyn AsyncApprover>;

/// Facts about one finished main-loop model step (additive
/// per-turn trace emission, Opus masterplan Phase 1.2).
///
/// Delivered via [`TurnObserver::on_model_step_finished`]. Token
/// fields are `None` when the provider reported none on this step's
/// `Done` event — they are never estimated from text lengths.
/// `latency_ms` is harness-measured wall time from provider dispatch
/// to stream end.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelStepFacts {
    /// 0-based model-step index within the turn.
    pub step: usize,
    /// Prompt (input) tokens reported on this step's `Done` event.
    pub input_tokens: Option<u32>,
    /// Completion (output) tokens reported on this step's `Done`.
    pub output_tokens: Option<u32>,
    /// Prompt-cache read tokens reported for this step
    /// (`cache_read_input_tokens` on the Anthropic wire), when the
    /// provider reported cache usage for the step; `None` otherwise
    /// (today every wire except Anthropic). Never estimated.
    pub cache_read_tokens: Option<u32>,
    /// Prompt-cache creation tokens reported for this step
    /// (`cache_creation_input_tokens` on the Anthropic wire; additive
    /// pc28 field beside `cache_read_tokens`, from the same
    /// `CacheUsage` event the loop already observes). `None` when the
    /// step reported no cache usage — the honest denominator input
    /// for the cache-read share (`read / (prompt + read + creation)`),
    /// never estimated.
    pub cache_creation_tokens: Option<u32>,
    /// Reasoning tokens reported for this step (subset of
    /// `output_tokens`, from the `ReasoningUsage` event the loop
    /// observes); `None` when the wire reported none. Lets hosts
    /// show "thought (N tokens, no plain text)" for encrypted-only
    /// reasoning instead of an absent thinking block.
    pub reasoning_tokens: Option<u32>,
    /// Canonical finish reason (`""` when the stream ended without
    /// a `Done` event — never silently upgraded to `stop`).
    pub finish_reason: String,
    /// Wall-clock milliseconds from dispatch to stream end.
    pub latency_ms: u64,
    /// Canonical config hash of the turn this step belongs to
    /// (Opus Runde 3: [`compute_config_hash`] over the offered
    /// toolset, lesson-store mode + turn-start snapshot hash,
    /// budgets, stall thresholds, keepalive/verify bits and the
    /// frozen p50 override). Identical on every step of the turn;
    /// `""` only on hand-built facts that predate the field.
    pub config_hash: String,
    /// Provider slug that actually served this step (D7): the
    /// `ServedBy` tag when a fallback/pool wrapper emitted one,
    /// else the agent provider's own slug. `""` only on
    /// hand-built facts that predate the field. Cost/ledger
    /// attribution prices THIS provider/model, never a failed
    /// primary that shares the wrapper's slug.
    pub served_provider: String,
    /// Model id that actually served this step (D7), paired with
    /// [`Self::served_provider`]; `""` on hand-built facts.
    pub served_model: String,
}

/// Facts about one finished tool dispatch (additive per-turn trace
/// emission, Opus masterplan Phase 1.2). Delivered via
/// [`TurnObserver::on_tool_call_timed`], complementing the existing
/// `on_tool_started` / `on_tool_finished` boundary callbacks.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallFacts {
    /// Tool name.
    pub name: String,
    /// Whether the result fed to the model was an error.
    pub is_error: bool,
    /// Wall-clock dispatch latency in milliseconds.
    pub latency_ms: u64,
    /// Byte length of the JSON-serialized result content.
    pub bytes_returned: usize,
    /// Shell command text for shell-like dispatches (`shell.run` /
    /// `code.exec` `command` argument; `""` for every other tool and
    /// when the argument is absent or not a string — additive
    /// efficiency instrumentation, pc28: the tool *name* alone
    /// cannot say whether the dispatch ran cargo, so the trace
    /// carries the command the provider asked for. Never derived
    /// from the tool output, and redacted before it leaves the loop
    /// (spec T7B items 4/9): credentials inside a command line never
    /// reach tracing/observer sinks in clear text.)
    pub command: String,
    /// Target path for fs-family dispatches (`fs.read` / `fs.write` /
    /// `fs.edit` / `fs.mkdir` / `fs.ls` `path` argument, `file` when
    /// `path` is absent — Wave 4 acted-on instrumentation, additive;
    /// verified arg names in `builtins/fs.rs` + `write.rs` + `edit.rs`,
    /// all `path`; `fs.mkdir` does not exist as a tool today and is
    /// covered by name so a future tool fills it). `\"\"` for every
    /// other tool and when the argument is absent/not a string.
    /// Redacted by the same rule that redacts `command` before it
    /// leaves the loop, so a credential-shaped path segment never
    /// reaches tracing/observer sinks in clear text.
    pub target_path: String,
}

/// Facts about one finished independent-review pass (W6 T45),
/// delivered via [`TurnObserver::on_review_finished`]; skipped
/// reviews ride `TurnOutcome::review` instead.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewFacts {
    /// `ok` or `issues` (malformed replies count as `ok`).
    pub verdict: String,
    /// Findings (empty unless `verdict == "issues"`).
    pub issues: Vec<super::critic::ReviewIssue>,
    /// Provider-reported critic tokens (total + prompt/completion halves).
    pub tokens: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Whether the diff section was truncated to the budget.
    pub truncated: bool,
    /// Critic failure cause (`provider_error`/`cancelled`); `""` clean.
    pub skipped_reason: String,
}

/// Live events of one turn, for transports that stream to a host.
///
/// Synchronous callbacks (called with the turn in flight); keep them
/// cheap and non-blocking. The ACP layer turns these into
/// `session/update` notifications.
pub trait TurnObserver: Send + Sync {
    /// One assistant text delta arrived from the provider.
    fn on_text_delta(&self, delta: &str);
    /// A tool call is about to be dispatched (approved or allowed).
    fn on_tool_started(&self, tool: &str, arguments: &serde_json::Value);
    /// A tool call finished; `is_error` mirrors the result fed to the model.
    fn on_tool_finished(&self, tool: &str, is_error: bool);
    /// One streamed thinking/reasoning delta arrived. Default no-op so
    /// existing hosts (ACP) are unaffected; the TUI opts in for display.
    fn on_thinking_delta(&self, _delta: &str) {}
    /// One step reported a reasoning-token count (subset of its
    /// output tokens). Default no-op; the web UI shows an honest
    /// note when a turn reasoned without streaming thinking text.
    fn on_reasoning_usage(&self, _reasoning_tokens: u32) {}
    /// One Self-Refine feedback arrived (round is 1-based). Default
    /// no-op; the web UI shows it in the transcript. `continue_` is
    /// the parsed stop-condition verdict.
    fn on_self_refine_feedback(&self, _round: usize, _feedback: &str, _continue_: bool) {}
    /// Loop-guard nudge/abort for one identical tool call: `count`
    /// is the per-turn occurrence count of this (name, arguments)
    /// signature (>= [`LOOP_GUARD_NUDGE_AT`]). Default no-op.
    fn on_loop_guard(&self, _tool: &str, _count: usize) {}
    /// Stall detection event (Masterplan 2.6): `reason` is
    /// `"no_progress_steps"` or `"repeated_error"`; `aborted` is
    /// `true` for the honest stall abort, `false` for the single
    /// replan nudge that precedes it. Default no-op.
    fn on_stall_detected(&self, _reason: &str, _aborted: bool) {}
    /// Stall shadow fact (Opus Runde 3): in shadow mode a stall
    /// trigger that WOULD have nudged (`would_abort == false`) or
    /// aborted (`would_abort == true`) is reported here instead of
    /// acting — no nudge text, no abort, the turn continues.
    /// `reason` is `"no_progress_steps"` or `"repeated_error"`.
    /// Fires once per trigger step; active mode never fires this
    /// (it fires [`TurnObserver::on_stall_detected`] instead).
    /// Default no-op.
    fn on_stall_shadow(&self, _reason: &str, _would_abort: bool) {}
    /// The turn was classified as a quiet stop (empty text, no tool
    /// calls, normal end). Default no-op.
    fn on_quiet_stop(&self) {}
    /// One main-loop model step finished (additive trace emission).
    /// Default no-op so existing hosts are unaffected. Honest scope:
    /// Self-Refine sub-calls (`collect_model_text`) and steps that
    /// never dispatched (cancelled before the provider call, or a
    /// provider open error) emit no step facts.
    fn on_model_step_finished(&self, _facts: &ModelStepFacts) {}
    /// Optional compact tool output preview after `on_tool_finished`.
    fn on_tool_result(&self, _tool: &str, _is_error: bool, _output_preview: &str) {}
    /// Live mid-turn user steering message injected before a step.
    fn on_steer_applied(&self, _text: &str) {}
    /// One tool dispatch finished with timing/size facts (additive
    /// trace emission; complements `on_tool_finished`). Default
    /// no-op. Fires for every dispatch through the central observed
    /// dispatch path, including paging tools and cancellations.
    fn on_tool_call_timed(&self, _facts: &ToolCallFacts) {}
    /// One fresh-context review pass finished (W6 T45): the
    /// critic verdict (`ok`/`issues`), issue count and token
    /// spend. Default no-op; trace recorders append the `review`
    /// trace event from it. Fires once per critic round that ran.
    fn on_review_finished(&self, _facts: &ReviewFacts) {}
}

/// Hard cap on Self-Refine rounds per turn (`--self-refine N` is
/// clamped to this; keeps a misconfigured loop from burning budget).
pub const MAX_SELF_REFINE_ROUNDS: usize = 8;

/// Stop-condition marker: feedback containing this (case-insensitive)
/// means the answer is final — no further refine round runs.
pub(super) const SELF_REFINE_STOP_MARKER: &str = "no further changes needed";

/// Whether Self-Refine feedback asks for another round. Absence of
/// the stop marker means "continue" (Hermes convention: the loop
/// stops on an explicit final verdict, not on silence).
#[must_use]
pub fn self_refine_continues(feedback: &str) -> bool {
    !feedback.to_lowercase().contains(SELF_REFINE_STOP_MARKER)
}
