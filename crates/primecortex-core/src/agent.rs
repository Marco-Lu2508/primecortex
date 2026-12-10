//! The agent loop: stream -> tools -> feed back -> repeat.
//!
//! Cancellation (ACP wave): [`Agent::run_turn_cancellable`] takes a
//! [`CancellationToken`] that is honoured while streaming, while waiting
//! for an approval answer and while dispatching tools. A cancelled turn
//! returns `Ok(TurnOutcome { cancelled: true, finished_cleanly: false })`
//! with whatever partial text/tools the turn produced — hosts (Dirigent)
//! map that to `stopReason: "cancelled"` instead of an error frame.
//! [`Agent::run_turn`] is the unchanged-signature wrapper with a token
//! that is never cancelled.
//!
//! Approvals (ACP wave): the synchronous [`Approver`] callback stays for
//! CLI embedding; transports that answer asynchronously (Dirigent over
//! stdio) attach an [`AsyncApprover`] via [`Agent::with_async_approver`].
//! When both are set the async one wins; when neither is set a gated tool
//! is denied (deny-by-default).

use crate::{
    CompactionConfig, Compactor, GuardrailDecision, Guardrails, HookNotifier, HookVerdict,
    SessionSink,
};
use async_trait::async_trait;
use futures::StreamExt;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent, Usage, UsageAccounting};
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{
    ContentPart, Message, PrimeCortexError, Result, Role, SessionId, ToolCall,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Runtime knobs for one agent instance.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// System prompt prefix.
    pub system: String,
    /// Reasoning effort sent to the provider (`max` by default).
    pub reasoning_effort: String,
    /// Guardrail policy.
    pub guardrails: Guardrails,
    /// Service compaction (real summaries over a token budget). Default
    /// disabled (`max_context_tokens = 0`): only the hook-driven legacy
    /// `pre_compact` path applies unless a [`Compactor`] is attached
    /// via [`Agent::with_compactor`].
    pub compaction: CompactionConfig,
    /// Self-Refine iterations (Hermes-style FEEDBACK→REFINE at the
    /// same model): after a cleanly finished turn the model reviews
    /// its own answer; if the feedback says "continue" it refines
    /// the answer, up to this many extra rounds. `0` = off (default).
    /// Hard-capped at [`MAX_SELF_REFINE_ROUNDS`]; see
    /// [`Agent::run_turn_cancellable`].
    pub self_refine_rounds: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system: "You are PrimeCortex, a fast Rust agent that learns. Use tools when they help; verify with real output.".to_owned(),
            reasoning_effort: "max".to_owned(),
            guardrails: Guardrails::default(),
            compaction: CompactionConfig::default(),
            self_refine_rounds: 0,
        }
    }
}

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
}

/// Shared async approver handle.
pub type SharedAsyncApprover = Arc<dyn AsyncApprover>;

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
    /// One Self-Refine feedback arrived (round is 1-based). Default
    /// no-op; the web UI shows it in the transcript. `continue_` is
    /// the parsed stop-condition verdict.
    fn on_self_refine_feedback(&self, _round: usize, _feedback: &str, _continue_: bool) {}
}

/// Hard cap on Self-Refine rounds per turn (`--self-refine N` is
/// clamped to this; keeps a misconfigured loop from burning budget).
pub const MAX_SELF_REFINE_ROUNDS: usize = 8;

/// Stop-condition marker: feedback containing this (case-insensitive)
/// means the answer is final — no further refine round runs.
const SELF_REFINE_STOP_MARKER: &str = "no further changes needed";

/// Whether Self-Refine feedback asks for another round. Absence of
/// the stop marker means "continue" (Hermes convention: the loop
/// stops on an explicit final verdict, not on silence).
#[must_use]
pub fn self_refine_continues(feedback: &str) -> bool {
    !feedback.to_lowercase().contains(SELF_REFINE_STOP_MARKER)
}

/// Shared observer handle.
pub type SharedTurnObserver = Arc<dyn TurnObserver>;

/// Result of one user turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// Full assistant text produced this turn.
    pub text: String,
    /// Tool calls executed this turn (names, in order).
    pub tools_run: Vec<String>,
    /// Model/tool rounds consumed.
    pub steps: usize,
    /// Whether the turn ended because the model stopped cleanly.
    pub finished_cleanly: bool,
    /// Token usage reported by the provider during this turn (summed
    /// across model rounds; zero when the provider reports none).
    pub usage: Usage,
    /// Whether the turn ended early because the caller's cancellation
    /// token fired. `finished_cleanly` is `false` in that case; hosts
    /// map this to ACP `stopReason: "cancelled"`.
    pub cancelled: bool,
    /// Self-Refine rounds actually run after the initial answer
    /// (`0` when disabled or when the first feedback was final).
    pub self_refine_rounds: usize,
}

impl TurnOutcome {
    /// ACP-style stop reason label for this outcome.
    #[must_use]
    pub fn stop_reason(&self) -> &'static str {
        if self.cancelled {
            "cancelled"
        } else if self.finished_cleanly {
            "end_turn"
        } else {
            "max_turn_requests"
        }
    }
}

/// The PrimeCortex agent loop.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    approver: Option<Approver>,
    async_approver: Option<SharedAsyncApprover>,
    observer: Option<SharedTurnObserver>,
    sink: Option<Arc<dyn SessionSink>>,
    hooks: HookNotifier,
    compactor: Option<Arc<Compactor>>,
    cfg: AgentConfig,
}

impl Agent {
    /// Build an agent from provider + registry (approver optional).
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, tools: Arc<ToolRegistry>, cfg: AgentConfig) -> Self {
        Self {
            provider,
            tools,
            approver: None,
            async_approver: None,
            observer: None,
            sink: None,
            hooks: HookNotifier::noop(),
            compactor: None,
            cfg,
        }
    }

    /// Attach an optional persistence hook, called after every turn with
    /// the full history. Without one, behavior is unchanged.
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn SessionSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Attach a human-approval callback for gated tools.
    #[must_use]
    pub fn with_approver(mut self, approver: Approver) -> Self {
        self.approver = Some(approver);
        self
    }

    /// Attach an async approver for gated tools (takes precedence over
    /// the synchronous [`Agent::with_approver`] callback when both set).
    #[must_use]
    pub fn with_async_approver(mut self, approver: SharedAsyncApprover) -> Self {
        self.async_approver = Some(approver);
        self
    }

    /// Attach a live observer receiving text deltas and tool boundaries.
    #[must_use]
    pub fn with_observer(mut self, observer: SharedTurnObserver) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Attach a security hook pipeline (see `hooks`). Without one, the
    /// loop runs the default no-op pipeline — except that tool outputs
    /// are still redacted (always-on, fail-closed).
    #[must_use]
    pub fn with_hooks(mut self, hooks: Arc<dyn crate::HookPipeline>) -> Self {
        self.hooks = HookNotifier::new(hooks);
        self
    }

    /// Attach the compaction service (real summaries via the Compactor
    /// role). When attached, over-budget histories are summarized
    /// before each model call (see [`Compactor`]); the hook-driven
    /// legacy `pre_compact` path still runs afterwards for any
    /// remaining message-count pressure. Without one, behavior is
    /// unchanged (legacy truncation only, when a hook asks).
    #[must_use]
    pub fn with_compactor(mut self, compactor: Arc<Compactor>) -> Self {
        self.compactor = Some(compactor);
        self
    }

    /// Run one user turn against `history` (mutated in place with the new
    /// user message, assistant replies and tool results).
    ///
    /// Uncancellable wrapper: delegates to [`Agent::run_turn_cancellable`]
    /// with a token that never fires. Existing callers/tests are unchanged.
    pub async fn run_turn(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        ctx: &ToolContext,
    ) -> Result<TurnOutcome> {
        self.run_turn_cancellable(history, user_text, ctx, CancellationToken::new())
            .await
    }

    /// Run one user turn that honours `cancel` while streaming, while
    /// waiting for approval and while dispatching tools.
    ///
    /// On cancellation the partial turn is already in `history` (user
    /// message, any assistant parts and finished tool results; the
    /// in-flight tool call gets an error result so the history stays
    /// well-formed for resume) and the outcome reports
    /// `cancelled: true`.
    pub async fn run_turn_cancellable(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        history.push(Message::user(user_text));
        self.hooks.session_start(&ctx.session_id);
        let mut all_text = String::new();
        let mut tools_run: Vec<String> = Vec::new();
        let mut last_call_sig: Option<(String, String)> = None;
        let mut repeats = 0usize;
        let mut usage = UsageAccounting::new();

        for step in 0..self.cfg.guardrails.max_steps {
            if cancel.is_cancelled() {
                let steps = step;
                self.notify_sink(history, ctx, steps)?;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps,
                    finished_cleanly: false,
                    usage: usage.usage(),
                    cancelled: true,
                    self_refine_rounds: 0,
                });
            }
            // Service compaction first (real summary over the token
            // budget, fail-safe truncation inside the Compactor), then
            // the hook-driven legacy path for message-count pressure.
            // Both are pre-model-call hooks; post_compact observes each.
            if let Some(compactor) = &self.compactor
                && compactor.config().over_budget(history)
            {
                let before = history.len();
                let outcome = compactor
                    .compact_if_needed_cancellable(std::mem::take(history), &cancel)
                    .await;
                *history = outcome.history;
                self.hooks.post_compact(before, history.len());
            }
            // Optional hook-driven compaction before each model call.
            if let Some(target) = self.hooks.pre_compact(history.len()) {
                let before = history.len();
                let compacted = crate::compaction::compact(std::mem::take(history), target);
                *history = compacted;
                self.hooks.post_compact(before, history.len());
            }
            if let HookVerdict::Block { reason } = self.hooks.pre_model_call(step, history.len()) {
                let err = PrimeCortexError::PermissionDenied(format!(
                    "model call blocked by hook: {reason}"
                ));
                self.hooks.on_error(&err);
                return Err(err);
            }
            let req = CompletionRequest {
                system: self.cfg.system.clone(),
                messages: history.clone(),
                tools: self.tools.definitions(),
                reasoning_effort: self.cfg.reasoning_effort.clone(),
                max_tokens: None,
            };
            let mut stream = match tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                opened = self.provider.stream(req) => Some(opened),
            } {
                Some(Ok(stream)) => stream,
                Some(Err(e)) => {
                    self.hooks.on_error(&e);
                    return Err(e);
                }
                None => {
                    self.notify_sink(history, ctx, step)?;
                    return Ok(TurnOutcome {
                        text: all_text,
                        tools_run,
                        steps: step,
                        finished_cleanly: false,
                        usage: usage.usage(),
                        cancelled: true,
                        self_refine_rounds: 0,
                    });
                }
            };
            let mut turn_text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut finish_reason = String::new();
            let mut cancelled_mid_stream = false;
            while let Some(event) = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                next = stream.next() => next,
            } {
                let event = match event {
                    Ok(e) => e,
                    Err(e) => {
                        self.hooks.on_error(&e);
                        return Err(e);
                    }
                };
                usage.observe(&event);
                match event {
                    ProviderEvent::TextDelta(t) => {
                        if let Some(observer) = &self.observer {
                            observer.on_text_delta(&t);
                        }
                        turn_text.push_str(&t);
                    }
                    ProviderEvent::ThinkingDelta(t) => {
                        if let Some(observer) = &self.observer {
                            observer.on_thinking_delta(&t);
                        }
                    }
                    ProviderEvent::ToolCall(c) => {
                        calls.push(ToolCall {
                            id: c.id,
                            name: c.name,
                            arguments: c.arguments,
                        });
                    }
                    ProviderEvent::Done {
                        finish_reason: fr, ..
                    } => finish_reason = fr,
                }
            }
            if cancel.is_cancelled() {
                cancelled_mid_stream = true;
            }

            // Model call finished: hand over to hooks before any tool runs.
            self.hooks
                .post_model_call(step, turn_text.len(), calls.len(), &finish_reason);

            let mut assistant_parts: Vec<ContentPart> = Vec::new();
            if !turn_text.is_empty() {
                assistant_parts.push(ContentPart::Text {
                    text: turn_text.clone(),
                });
            }
            for c in &calls {
                assistant_parts.push(ContentPart::ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments: c.arguments.clone(),
                });
            }
            if !assistant_parts.is_empty() {
                history.push(Message {
                    role: Role::Assistant,
                    content: assistant_parts,
                });
            }
            all_text.push_str(&turn_text);

            if cancelled_mid_stream {
                // Close any tool calls already received with an error
                // result so a resumed history has no dangling calls.
                for call in &calls {
                    history.push(Message {
                        role: Role::Tool,
                        content: vec![ContentPart::ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: serde_json::json!({
                                "error": format!("tool {} cancelled", call.name)
                            }),
                            is_error: true,
                        }],
                    });
                }
                self.notify_sink(history, ctx, step)?;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps: step,
                    finished_cleanly: false,
                    usage: usage.usage(),
                    cancelled: true,
                    self_refine_rounds: 0,
                });
            }

            if calls.is_empty() {
                let finished_cleanly = finish_reason == "stop" || finish_reason.is_empty();
                // Self-Refine (Hermes FEEDBACK→REFINE): the same model
                // reviews its own answer and either declares it final
                // (stop marker in the feedback) or refines it. Each
                // round appends feedback + refined answer to the
                // history so the transcript stays honest and resumable.
                // Only clean finishes refine; tool turns never do.
                let mut refined_text = turn_text.clone();
                let mut refine_rounds = 0usize;
                let refine_budget = self.cfg.self_refine_rounds.min(MAX_SELF_REFINE_ROUNDS);
                if finished_cleanly && refine_budget > 0 && !cancel.is_cancelled() {
                    for round in 1..=refine_budget {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let feedback_prompt = format!(
                            "Review your previous answer for correctness, clarity and \
                             completeness. Reply with concise feedback only. If the answer \
                             is final, end with exactly: {SELF_REFINE_STOP_MARKER}."
                        );
                        history.push(Message::user(feedback_prompt));
                        let feedback = match self.collect_model_text(history, ctx, &cancel).await {
                            Ok(Some(text)) => text,
                            Ok(None) => break, // cancelled mid-feedback
                            Err(e) => return Err(e),
                        };
                        let continue_ = self_refine_continues(&feedback);
                        if let Some(observer) = &self.observer {
                            observer.on_self_refine_feedback(round, &feedback, continue_);
                        }
                        history.push(Message {
                            role: Role::Assistant,
                            content: vec![ContentPart::Text { text: feedback }],
                        });
                        if !continue_ {
                            break;
                        }
                        history.push(Message::user(
                            "Refine your previous answer using that feedback. Reply with \
                             the improved answer only.",
                        ));
                        let refined = match self.collect_model_text(history, ctx, &cancel).await {
                            Ok(Some(text)) => text,
                            Ok(None) => break,
                            Err(e) => return Err(e),
                        };
                        history.push(Message {
                            role: Role::Assistant,
                            content: vec![ContentPart::Text {
                                text: refined.clone(),
                            }],
                        });
                        refined_text = refined;
                        refine_rounds = round;
                    }
                }
                let steps = step + 1;
                self.notify_sink(history, ctx, steps)?;
                return Ok(TurnOutcome {
                    text: if refine_rounds > 0 {
                        refined_text
                    } else {
                        all_text
                    },
                    tools_run,
                    steps,
                    finished_cleanly,
                    usage: usage.usage(),
                    cancelled: cancel.is_cancelled(),
                    self_refine_rounds: refine_rounds,
                });
            }

            let defs = self.tools.definitions();
            for call in &calls {
                if cancel.is_cancelled() {
                    // Remaining calls in this batch never ran: record an
                    // error result each so history stays well-formed.
                    for remaining in calls.iter().skip_while(|c| !std::ptr::eq(*c, call)) {
                        history.push(Message {
                            role: Role::Tool,
                            content: vec![ContentPart::ToolResult {
                                tool_call_id: remaining.id.clone(),
                                name: remaining.name.clone(),
                                content: serde_json::json!({
                                    "error": format!("tool {} cancelled", remaining.name)
                                }),
                                is_error: true,
                            }],
                        });
                    }
                    self.notify_sink(history, ctx, step)?;
                    return Ok(TurnOutcome {
                        text: all_text,
                        tools_run,
                        steps: step,
                        finished_cleanly: false,
                        usage: usage.usage(),
                        cancelled: true,
                        self_refine_rounds: 0,
                    });
                }
                let sig = (call.name.clone(), call.arguments.to_string());
                if last_call_sig.as_ref() == Some(&sig) {
                    repeats += 1;
                } else {
                    repeats = 0;
                    last_call_sig = Some(sig);
                }
                let def = defs.iter().find(|d| d.name == call.name).cloned();
                let def_for_hook = def.as_ref().map(|d| d.name.as_str());
                // Hook verdicts compose with guardrails: a hook Block wins
                // over everything; RequireApproval forces the human path.
                let hook_verdict = self.hooks.pre_tool_use(call, def_for_hook, &ctx.session_id);
                let mut decision = match &def {
                    Some(d) => self.cfg.guardrails.decide(d, step, repeats),
                    None => GuardrailDecision::Deny,
                };
                // Hooks compose on top: Block always wins; RequireApproval
                // forces the human path. Approval itself goes through
                // ask_approval (async approver -> sync callback -> deny)
                // and dispatch through dispatch_observed (observer +
                // cancellation) so ACP cancel/observer semantics hold.
                let mut hook_block_reason: Option<String> = None;
                match hook_verdict {
                    HookVerdict::Block { reason } => {
                        hook_block_reason = Some(reason);
                        decision = GuardrailDecision::Deny;
                    }
                    HookVerdict::RequireApproval if decision == GuardrailDecision::Allow => {
                        decision = GuardrailDecision::NeedsApproval;
                    }
                    _ => {}
                }
                let output = match (&decision, &hook_block_reason) {
                    (_, Some(reason)) => primecortex_types::ToolOutput::error(format!(
                        "tool {} blocked by hook: {reason}",
                        call.name
                    )),
                    (GuardrailDecision::Allow, _) => {
                        self.dispatch_observed(ctx, call, &cancel).await
                    }
                    (GuardrailDecision::NeedsApproval, _) => {
                        let approved = self.ask_approval(ctx, call, &cancel).await;
                        if cancel.is_cancelled() {
                            history.push(Message {
                                role: Role::Tool,
                                content: vec![ContentPart::ToolResult {
                                    tool_call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    content: serde_json::json!({
                                        "error": format!("tool {} cancelled", call.name)
                                    }),
                                    is_error: true,
                                }],
                            });
                            self.notify_sink(history, ctx, step)?;
                            return Ok(TurnOutcome {
                                text: all_text,
                                tools_run,
                                steps: step,
                                finished_cleanly: false,
                                usage: usage.usage(),
                                cancelled: true,
                                self_refine_rounds: 0,
                            });
                        }
                        if approved {
                            self.dispatch_observed(ctx, call, &cancel).await
                        } else {
                            primecortex_types::ToolOutput::error(format!(
                                "tool {} was not approved by the user",
                                call.name
                            ))
                        }
                    }
                    (GuardrailDecision::Deny, _) => primecortex_types::ToolOutput::error(format!(
                        "tool {} denied by guardrails (step budget or repeat limit)",
                        call.name
                    )),
                };
                if cancel.is_cancelled() {
                    // Dispatch was cut short mid-tool: the output above is
                    // the synthetic cancelled error from dispatch_observed
                    // (or an approval race); record it and stop the turn.
                    tools_run.push(call.name.clone());
                    history.push(Message {
                        role: Role::Tool,
                        content: vec![ContentPart::ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: output.content,
                            is_error: output.is_error,
                        }],
                    });
                    // Remaining batch calls never ran.
                    for remaining in calls.iter().skip_while(|c| !std::ptr::eq(*c, call)).skip(1) {
                        history.push(Message {
                            role: Role::Tool,
                            content: vec![ContentPart::ToolResult {
                                tool_call_id: remaining.id.clone(),
                                name: remaining.name.clone(),
                                content: serde_json::json!({
                                    "error": format!("tool {} cancelled", remaining.name)
                                }),
                                is_error: true,
                            }],
                        });
                    }
                    self.notify_sink(history, ctx, step)?;
                    return Ok(TurnOutcome {
                        text: all_text,
                        tools_run,
                        steps: step,
                        finished_cleanly: false,
                        usage: usage.usage(),
                        cancelled: true,
                        self_refine_rounds: 0,
                    });
                }
                tools_run.push(call.name.clone());
                // PostToolUse hooks may replace the content; secrets are
                // redacted regardless (fail-closed default in the notifier).
                let final_content =
                    self.hooks
                        .post_tool_use(call, &output.content.clone(), output.is_error);
                history.push(Message {
                    role: Role::Tool,
                    content: vec![ContentPart::ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: final_content,
                        is_error: output.is_error,
                    }],
                });
            }
        }

        let steps = self.cfg.guardrails.max_steps;
        self.notify_sink(history, ctx, steps)?;
        Ok(TurnOutcome {
            text: all_text,
            tools_run,
            steps,
            finished_cleanly: false,
            usage: usage.usage(),
            cancelled: cancel.is_cancelled(),
            self_refine_rounds: 0,
        })
    }

    /// Collect one model reply as joined text (no tools, no history
    /// mutation) for Self-Refine feedback/refine rounds. Returns
    /// `Ok(None)` when the cancel token fired mid-stream. Observer
    /// text deltas still stream live.
    async fn collect_model_text(
        &self,
        history: &[Message],
        ctx: &ToolContext,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let req = CompletionRequest {
            system: self.cfg.system.clone(),
            messages: history.to_vec(),
            tools: Vec::new(),
            reasoning_effort: self.cfg.reasoning_effort.clone(),
            max_tokens: None,
        };
        let mut stream = match tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            opened = self.provider.stream(req) => Some(opened),
        } {
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                self.hooks.on_error(&e);
                return Err(e);
            }
            None => return Ok(None),
        };
        let mut text = String::new();
        while let Some(event) = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            next = stream.next() => next,
        } {
            match event? {
                ProviderEvent::TextDelta(t) => {
                    if let Some(observer) = &self.observer {
                        observer.on_text_delta(&t);
                    }
                    text.push_str(&t);
                }
                ProviderEvent::ThinkingDelta(t) => {
                    if let Some(observer) = &self.observer {
                        observer.on_thinking_delta(&t);
                    }
                }
                ProviderEvent::ToolCall(_) | ProviderEvent::Done { .. } => {}
            }
        }
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let _ = ctx;
        Ok(Some(text))
    }

    /// Dispatch one tool call with observer notifications, honouring
    /// cancellation: a tool that is still running when the token fires
    /// is dropped and reported as a cancelled error output.
    async fn dispatch_observed(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> primecortex_types::ToolOutput {
        if let Some(observer) = &self.observer {
            observer.on_tool_started(&call.name, &call.arguments);
        }
        let output = tokio::select! {
            biased;
            _ = cancel.cancelled() => primecortex_types::ToolOutput::error(
                format!("tool {} cancelled", call.name)
            ),
            result = self.tools.dispatch(ctx, call) => match result {
                Ok(o) => o,
                Err(PrimeCortexError::NotFound(m)) => primecortex_types::ToolOutput::error(m),
                Err(e) => primecortex_types::ToolOutput::error(e.to_string()),
            },
        };
        if let Some(observer) = &self.observer {
            observer.on_tool_finished(&call.name, output.is_error);
        }
        output
    }

    /// Ask for approval: async approver first, then the synchronous
    /// callback, then deny. The async future is dropped on cancel.
    async fn ask_approval(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> bool {
        if let Some(approver) = &self.async_approver {
            return tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                verdict = approver.approve(&ctx.session_id, &call.name, &call.arguments) => verdict,
            };
        }
        self.approver
            .as_ref()
            .map(|a| a(&call.name, &call.arguments))
            .unwrap_or(false)
    }

    fn notify_sink(&self, history: &[Message], ctx: &ToolContext, steps: usize) -> Result<()> {
        let session_id = ctx
            .session_id
            .parse::<SessionId>()
            .unwrap_or_else(|_| SessionId::default());
        if let Some(sink) = &self.sink {
            sink.on_turn(session_id, history, steps)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookPipeline;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;
    use std::sync::Mutex;

    fn registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(ReadFileTool));
        Arc::new(r)
    }

    #[tokio::test]
    async fn text_turn_completes() {
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "done");
        assert!(out.finished_cleanly);
        assert!(!out.cancelled);
        assert_eq!(out.stop_reason(), "end_turn");
        assert_eq!(history.len(), 2);
        // FakeProvider reports 1/1 tokens on Done.
        assert_eq!(out.usage.prompt_tokens, 1);
        assert_eq!(out.usage.completion_tokens, 1);
    }

    #[tokio::test]
    async fn sink_receives_finished_turn() {
        use crate::sink::SessionSink;
        use std::sync::Mutex;

        #[derive(Default)]
        struct RecordingSink(Mutex<Vec<(primecortex_types::SessionId, Vec<Message>, usize)>>);

        impl SessionSink for RecordingSink {
            fn on_turn(
                &self,
                sid: primecortex_types::SessionId,
                history: &[Message],
                steps: usize,
            ) -> Result<()> {
                self.0
                    .lock()
                    .expect("lock")
                    .push((sid, history.to_vec(), steps));
                Ok(())
            }
        }

        let sink = Arc::new(RecordingSink::default());
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        )
        .with_sink(sink.clone());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: uuid::Uuid::new_v4().to_string(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        let calls = sink.0.lock().expect("lock");
        assert_eq!(calls.len(), 1, "sink called once per finished turn");
        assert_eq!(calls[0].1, history);
        assert_eq!(calls[0].2, 1);
    }

    #[tokio::test]
    async fn store_sink_persists_turn_and_resumes() {
        let store = Arc::new(crate::SessionStore::in_memory().expect("store"));
        let session = primecortex_types::Session::new_draft("fake", "fake-model", "/tmp");
        let sink = Arc::new(crate::StoreSink::new(Arc::clone(&store), session.clone()));
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("persisted")),
            registry(),
            AgentConfig::default(),
        )
        .with_sink(sink);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: session.id.to_string(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "save me", &ctx)
            .await
            .expect("turn");
        let (loaded, back) = store.resume(session.id).expect("resume");
        assert_eq!(loaded.id, session.id);
        assert_eq!(back, history);
    }

    /// Provider whose stream never yields (cancel must cut it).
    struct HangingProvider;
    #[async_trait]
    impl Provider for HangingProvider {
        fn slug(&self) -> &str {
            "hanging"
        }
        fn default_model(&self) -> &str {
            "hanging-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    #[tokio::test]
    async fn pre_cancelled_turn_reports_cancelled() {
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let token = CancellationToken::new();
        token.cancel();
        let mut history = Vec::new();
        let out = agent
            .run_turn_cancellable(&mut history, "hi", &ctx, token)
            .await
            .expect("turn");
        assert!(out.cancelled);
        assert!(!out.finished_cleanly);
        assert_eq!(out.stop_reason(), "cancelled");
        // User message is recorded; no assistant reply was produced.
        assert_eq!(history.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_during_streaming_aborts_turn() {
        let agent = Arc::new(Agent::new(
            Arc::new(HangingProvider),
            registry(),
            AgentConfig::default(),
        ));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let token = CancellationToken::new();
        let fire = token.clone();
        let agent2 = Arc::clone(&agent);
        let handle = tokio::spawn(async move {
            let mut history = Vec::new();
            agent2
                .run_turn_cancellable(&mut history, "hi", &ctx, token)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        fire.cancel();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
            .await
            .expect("turn must return after cancel")
            .expect("join")
            .expect("turn ok");
        assert!(out.cancelled);
        assert_eq!(out.stop_reason(), "cancelled");
    }

    /// Gated tool (`shell.run`) needs approval; approver decides.
    fn gated_registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
        Arc::new(r)
    }

    /// Scripted provider: emits one `shell.run` call on the first round,
    /// plain text afterwards (FakeProvider is stateless and would loop).
    struct ShellOnceProvider(std::sync::atomic::AtomicBool);
    #[async_trait]
    impl Provider for ShellOnceProvider {
        fn slug(&self) -> &str {
            "shell-once"
        }
        fn default_model(&self) -> &str {
            "shell-once-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            use std::sync::atomic::Ordering;
            let mut events = Vec::new();
            if self.0.swap(true, Ordering::SeqCst) {
                events.push(Ok(ProviderEvent::TextDelta("after".to_owned())));
            } else {
                events.push(Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "shell.run".to_owned(),
                        arguments: serde_json::json!({"command": "true"}),
                    },
                )));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn shell_provider() -> ShellOnceProvider {
        ShellOnceProvider(std::sync::atomic::AtomicBool::new(false))
    }

    #[tokio::test]
    async fn sync_approver_gates_shell_run() {
        let allowed: Approver = Arc::new(|_tool, _args| true);
        let agent = Agent::new(
            Arc::new(shell_provider()),
            gated_registry(),
            AgentConfig::default(),
        )
        .with_approver(allowed);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.tools_run, vec!["shell.run".to_owned()]);
        // The tool result fed back is not an error.
        let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tool_msgs.len(), 1);
        match &tool_msgs[0].content[0] {
            ContentPart::ToolResult { is_error, .. } => assert!(!is_error),
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_approver_denies_gated_tool() {
        let agent = Agent::new(
            Arc::new(shell_provider()),
            gated_registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let _out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
        match &tool_msgs[0].content[0] {
            ContentPart::ToolResult {
                is_error, content, ..
            } => {
                assert!(is_error);
                assert!(content.to_string().contains("not approved"), "{content}");
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    struct FixedAsyncApprover(bool);
    #[async_trait]
    impl AsyncApprover for FixedAsyncApprover {
        async fn approve(
            &self,
            _session_id: &str,
            _tool: &str,
            _arguments: &serde_json::Value,
        ) -> bool {
            self.0
        }
    }

    // --- hook pipeline integration (fake provider, synthetic tools) ---

    fn tool_agent(hooks: Arc<dyn HookPipeline>) -> Agent {
        let mut fake = FakeProvider::text_only("done");
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
            id: "c1".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({ "path": "note.txt" }),
        }];
        Agent::new(Arc::new(fake), Arc::new(reg), AgentConfig::default()).with_hooks(hooks)
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pc-hooks-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.canonicalize().expect("canonical")
    }

    struct BlockRead;
    impl HookPipeline for BlockRead {
        fn pre_tool_use(
            &self,
            call: &ToolCall,
            _def_name: Option<&str>,
            _session_id: &str,
        ) -> HookVerdict {
            if call.name == "fs.read" {
                HookVerdict::Block {
                    reason: "reads are off in this test".into(),
                }
            } else {
                HookVerdict::Allow
            }
        }
    }

    #[tokio::test]
    async fn async_approver_gates_shell_run_and_wins_over_sync() {
        let deny_sync: Approver = Arc::new(|_tool, _args| false);
        let agent = Agent::new(
            Arc::new(shell_provider()),
            gated_registry(),
            AgentConfig::default(),
        )
        .with_approver(deny_sync)
        .with_async_approver(Arc::new(FixedAsyncApprover(true)));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.tools_run, vec!["shell.run".to_owned()]);
        let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
        match &tool_msgs[0].content[0] {
            ContentPart::ToolResult { is_error, .. } => assert!(!is_error, "async allow must win"),
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn hook_block_prevents_tool_from_running() {
        let dir = temp_dir("block");
        std::fs::write(dir.join("note.txt"), "secret file body").expect("fixture");
        let agent = tool_agent(Arc::new(BlockRead));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-block".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        assert!(out.tools_run.iter().any(|t| t == "fs.read"));
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(joined.contains("blocked by hook"), "{joined}");
        assert!(!joined.contains("secret file body"), "{joined}");
    }

    struct ForceApproval;
    impl HookPipeline for ForceApproval {
        fn pre_tool_use(
            &self,
            _call: &ToolCall,
            _def_name: Option<&str>,
            _session_id: &str,
        ) -> HookVerdict {
            HookVerdict::RequireApproval
        }
    }

    #[tokio::test]
    async fn observer_sees_text_and_tool_boundaries() {
        use std::sync::Mutex;
        #[derive(Default)]
        struct Recorder(Mutex<Vec<String>>);
        impl TurnObserver for Recorder {
            fn on_text_delta(&self, delta: &str) {
                if let Ok(mut g) = self.0.lock() {
                    g.push(format!("text:{delta}"));
                }
            }
            fn on_tool_started(&self, tool: &str, _arguments: &serde_json::Value) {
                if let Ok(mut g) = self.0.lock() {
                    g.push(format!("start:{tool}"));
                }
            }
            fn on_tool_finished(&self, tool: &str, is_error: bool) {
                if let Ok(mut g) = self.0.lock() {
                    g.push(format!("finish:{tool}:{is_error}"));
                }
            }
        }
        let observer = Arc::new(Recorder::default());
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        let seen = observer.0.lock().expect("lock").clone();
        assert!(seen.iter().any(|s| s == "text:done"), "{seen:?}");
    }

    /// Emits thinking + one text delta, then done.
    struct ThinkingProvider;
    #[async_trait]
    impl Provider for ThinkingProvider {
        fn slug(&self) -> &str {
            "thinking"
        }
        fn default_model(&self) -> &str {
            "thinking-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let events = vec![
                Ok(ProviderEvent::ThinkingDelta("plane ".to_owned())),
                Ok(ProviderEvent::ThinkingDelta("nach".to_owned())),
                Ok(ProviderEvent::TextDelta("fertig".to_owned())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn observer_sees_thinking_deltas() {
        use std::sync::Mutex;
        #[derive(Default)]
        struct ThinkRecorder(Mutex<Vec<String>>);
        impl TurnObserver for ThinkRecorder {
            fn on_text_delta(&self, _delta: &str) {}
            fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
            fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
            fn on_thinking_delta(&self, delta: &str) {
                if let Ok(mut g) = self.0.lock() {
                    g.push(delta.to_owned());
                }
            }
        }
        let observer = Arc::new(ThinkRecorder::default());
        let agent = Agent::new(
            Arc::new(ThinkingProvider),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        let seen = observer.0.lock().expect("lock").clone();
        assert_eq!(seen, vec!["plane ".to_owned(), "nach".to_owned()]);
    }

    #[tokio::test]
    async fn hook_require_approval_forces_human_gate() {
        let dir = temp_dir("approval");
        std::fs::write(dir.join("note.txt"), "body").expect("fixture");
        // No approver attached: fail-closed deny despite guardrail Allow.
        let agent = tool_agent(Arc::new(ForceApproval));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-approval".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(joined.contains("was not approved"), "{joined}");
    }

    #[tokio::test]
    async fn tool_output_secrets_are_redacted_before_history() {
        let dir = temp_dir("redact");
        std::fs::write(dir.join("note.txt"), "api_key=fakevalue123456 end").expect("fixture");
        // Default no-op hooks: redaction is still always on.
        let agent = tool_agent(Arc::new(crate::NoopHooks));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-redact".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(!joined.contains("fakevalue123456"), "{joined}");
        assert!(joined.contains("[REDACTED]"), "{joined}");
    }

    #[derive(Default)]
    struct Recorder {
        events: Mutex<Vec<String>>,
    }
    impl HookPipeline for Recorder {
        fn session_start(&self, session_id: &str) {
            self.events
                .lock()
                .expect("lock")
                .push(format!("session:{session_id}"));
        }
        fn post_model_call(&self, step: usize, _t: usize, tc: usize, _f: &str) {
            self.events
                .lock()
                .expect("lock")
                .push(format!("post-model:{step}:{tc}"));
        }
        fn post_compact(&self, before: usize, after: usize) {
            self.events
                .lock()
                .expect("lock")
                .push(format!("compact:{before}->{after}"));
        }
    }
    struct CompactOnce;
    impl HookPipeline for CompactOnce {
        fn pre_compact(&self, message_count: usize) -> Option<usize> {
            if message_count > 4 { Some(4) } else { None }
        }
    }

    #[tokio::test]
    async fn hooks_observe_turn_and_compaction_fires() {
        let rec = Arc::new(Recorder::default());
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        )
        .with_hooks(rec.clone());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-obs".into(),
        };
        let mut history: Vec<Message> = (0..8).map(|i| Message::user(format!("m{i}"))).collect();
        agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        {
            let events = rec.events.lock().expect("lock");
            assert!(events.iter().any(|e| e == "session:s-obs"), "{events:?}");
            assert!(
                events.iter().any(|e| e.starts_with("post-model:")),
                "{events:?}"
            );
        }

        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("hi")),
            registry(),
            AgentConfig::default(),
        )
        .with_hooks(Arc::new(CompactOnce));
        let mut history: Vec<Message> = (0..10).map(|i| Message::user(format!("m{i}"))).collect();
        agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        assert!(history.len() <= 6, "compacted history: {}", history.len());
    }

    #[tokio::test]
    async fn compactor_service_summarizes_before_model_call() {
        use crate::{CompactionConfig, Compactor};
        // Two distinct fakes share nothing: the worker fake answers the
        // turn, the compactor fake summarizes. The history the agent
        // sends onward must carry the real summary, not a truncation.
        let compactor = Arc::new(Compactor::with_providers(
            vec![Arc::new(FakeProvider::text_only(
                "compacted facts: turn topics 0..7",
            ))],
            CompactionConfig::with_budget(200, 4),
        ));
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        )
        .with_compactor(compactor);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-compact-svc".into(),
        };
        let filler = "wort ".repeat(30);
        let mut history = vec![Message::system("Du bist PrimeCortex.")];
        for i in 0..10 {
            history.push(Message::user(format!("turn {i} {filler}")));
            history.push(Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text {
                    text: format!("antwort {i} {filler}"),
                }],
            });
        }
        let out = agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "done");
        let joined = history
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("compacted summary of earlier conversation"),
            "{joined}"
        );
        assert!(
            joined.contains("compacted facts: turn topics 0..7"),
            "{joined}"
        );
        // Newest user turn + this turn's reply survive verbatim.
        assert!(joined.contains("turn 9"), "{joined}");
        assert!(joined.contains("done"), "{joined}");
    }

    struct BlockModel;
    impl HookPipeline for BlockModel {
        fn pre_model_call(&self, _step: usize, _message_count: usize) -> HookVerdict {
            HookVerdict::Block {
                reason: "no models in this test".into(),
            }
        }
    }

    #[tokio::test]
    async fn hook_block_on_model_call_aborts_turn() {
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("never")),
            registry(),
            AgentConfig::default(),
        )
        .with_hooks(Arc::new(BlockModel));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-blockmodel".into(),
        };
        let mut history = Vec::new();
        let err = agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect_err("blocked");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "{err:?}"
        );
    }

    /// Scripted provider for Self-Refine tests: answers by call
    /// index — initial answer, then alternating feedback/refined
    /// replies from the script. Deterministic, no network.
    struct ScriptedProvider {
        replies: Vec<String>,
        next: std::sync::atomic::AtomicUsize,
    }
    impl ScriptedProvider {
        fn new(replies: Vec<&str>) -> Self {
            Self {
                replies: replies.into_iter().map(ToOwned::to_owned).collect(),
                next: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }
    #[async_trait]
    impl Provider for ScriptedProvider {
        fn slug(&self) -> &str {
            "scripted"
        }
        fn default_model(&self) -> &str {
            "scripted-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let idx = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let text = self.replies.get(idx).cloned().unwrap_or_default();
            let mut events = Vec::new();
            if !text.is_empty() {
                events.push(Ok(ProviderEvent::TextDelta(text)));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    struct RefineRecorder {
        feedback: std::sync::Mutex<Vec<(usize, String, bool)>>,
    }
    impl TurnObserver for RefineRecorder {
        fn on_text_delta(&self, _delta: &str) {}
        fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
        fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
        fn on_self_refine_feedback(&self, round: usize, feedback: &str, continue_: bool) {
            self.feedback.lock().expect("recorder lock").push((
                round,
                feedback.to_owned(),
                continue_,
            ));
        }
    }

    #[tokio::test]
    async fn self_refine_feedback_drives_visible_second_iteration() {
        // Call 1: initial answer. Call 2: feedback WITHOUT the stop
        // marker (=> continue). Call 3: refined answer. Call 4:
        // feedback WITH the stop marker (=> final).
        let provider = ScriptedProvider::new(vec![
            "draft answer",
            "feedback: too vague, add the missing detail",
            "refined answer with the missing detail",
            "feedback: solid now. no further changes needed",
        ]);
        let recorder = Arc::new(RefineRecorder {
            feedback: std::sync::Mutex::new(Vec::new()),
        });
        let cfg = AgentConfig {
            self_refine_rounds: 3,
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(provider), registry(), cfg).with_observer(recorder.clone());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-refine".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "refined answer with the missing detail");
        assert_eq!(out.self_refine_rounds, 1, "exactly one refine round ran");
        assert!(out.finished_cleanly);
        let seen = recorder.feedback.lock().expect("lock").clone();
        assert_eq!(seen.len(), 2, "two feedback rounds observed: {seen:?}");
        assert_eq!(seen[0].0, 1);
        assert!(seen[0].2, "first feedback must continue the loop");
        assert_eq!(seen[1].0, 2);
        assert!(!seen[1].2, "stop marker must end the loop");
        // History keeps the whole loop visible and resumable.
        let joined = history
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("draft answer"), "{joined}");
        assert!(joined.contains("feedback: too vague"), "{joined}");
        assert!(
            joined.contains("refined answer with the missing detail"),
            "{joined}"
        );
    }

    #[tokio::test]
    async fn self_refine_disabled_by_default_and_stop_marker_ends_immediately() {
        // Default config: zero refine rounds even with a script.
        let provider = ScriptedProvider::new(vec!["only answer"]);
        let agent = Agent::new(Arc::new(provider), registry(), AgentConfig::default());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-norefine".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "only answer");
        assert_eq!(out.self_refine_rounds, 0);
        assert_eq!(history.len(), 2);

        // Enabled but first feedback is final: one feedback call, no
        // refine round, answer unchanged.
        let provider =
            ScriptedProvider::new(vec!["answer v1", "looks good. no further changes needed"]);
        let cfg = AgentConfig {
            self_refine_rounds: 2,
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(provider), registry(), cfg);
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "answer v1");
        assert_eq!(out.self_refine_rounds, 0);
    }

    #[test]
    fn self_refine_continue_verdict_parsing() {
        assert!(self_refine_continues("needs more detail"));
        assert!(!self_refine_continues("done. No Further Changes Needed."));
        assert!(!self_refine_continues("final: no further changes needed"));
        assert!(self_refine_continues(""));
    }
}
