//! Tool dispatch plumbing: checkpoints, approvals, effect ledger,
//! observed dispatch and tool-result finishing.

use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{Message, ToolCall};
use tokio_util::sync::CancellationToken;

use std::sync::Arc;

use super::*;

/// Tool-result text for an approval denial nobody could ask about
/// (no approver wired: headless `run`, bench). It states the reason
/// once and instructs the model not to retry the tool, which keeps
/// a headless turn from looping on the same gated call until the
/// stall guard fires. The turn loop caches tools denied this way
/// for the rest of the turn and replays this exact text.
pub(super) const HEADLESS_APPROVAL_DENIAL_TEXT: &str = "denied: no interactive approver \
    in this run (headless); do not retry this tool — use other tools or finish and \
    say what needs approval";

/// Shell command text for tracing facts, redacted (spec T7B items
/// 4/9): observer/tracing facts must never carry a credential that
/// happens to sit inside a `shell.run`/`code.exec` command line.
/// Non-shell tools and missing/non-string arguments stay empty.
fn redacted_shell_command(call: &ToolCall) -> String {
    if matches!(call.name.as_str(), "shell.run" | "code.exec") {
        crate::redact::redact_str(
            call.arguments
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        )
    } else {
        String::new()
    }
}

/// Fs-family target paths whose tool names carry a `target_path`
/// trace fact (Wave 4 acted-on instrumentation). Argument names
/// verified in the builtins: `fs.read`/`fs.write`/`fs.edit`/`fs.ls`
/// all take `path` (`fs.rs`, `write.rs`, `edit.rs`); `fs.mkdir` does
/// not exist as a tool today and is included by name so a future
/// tool fills the fact without a loop change.
const TARGET_PATH_TOOL_NAMES: [&str; 5] = ["fs.read", "fs.write", "fs.edit", "fs.mkdir", "fs.ls"];

/// Target path for tracing facts, redacted by the same rule as
/// [`redacted_shell_command`]: the `path` argument (`file` fallback)
/// for fs-family tools, `\"\"` otherwise / when absent or non-string.
fn redacted_target_path(call: &ToolCall) -> String {
    if TARGET_PATH_TOOL_NAMES.contains(&call.name.as_str()) {
        let raw = call
            .arguments
            .get("path")
            .or_else(|| call.arguments.get("file"))
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        crate::redact::redact_str(raw)
    } else {
        String::new()
    }
}

/// Speculative read-only tool dispatch launched during `stream.next()` so
/// disk/network reads overlap with the tail of LLM streaming.
pub(super) async fn dispatch_tool_speculative(
    tools: Arc<ToolRegistry>,
    observer: Option<SharedTurnObserver>,
    ctx: ToolContext,
    call: ToolCall,
    cancel: CancellationToken,
) -> (primecortex_types::ToolOutput, std::time::Duration) {
    if let Some(obs) = &observer {
        obs.on_tool_started(&call.name, &call.arguments);
    }
    let started = std::time::Instant::now();
    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => primecortex_types::ToolOutput::error(
            format!("tool {} cancelled", call.name)
        ),
        result = tools.dispatch(&ctx, &call) => match result {
            Ok(o) => o,
            Err(PrimeCortexError::NotFound(m)) => primecortex_types::ToolOutput::error(m),
            Err(e) => primecortex_types::ToolOutput::error(e.to_string()),
        },
    };
    if let Some(obs) = &observer {
        obs.on_tool_finished(&call.name, output.is_error);
        // Observer preview only AFTER redaction (item 4): the raw
        // tool output may carry credentials the post-tool hook has
        // not masked yet on this path.
        let preview: String = crate::redact::redact_str(&output.content.to_string())
            .chars()
            .take(600)
            .collect();
        obs.on_tool_result(&call.name, output.is_error, &preview);
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let bytes_returned = serde_json::to_vec(&output.content).map_or(0, |v| v.len());
        obs.on_tool_call_timed(&ToolCallFacts {
            name: call.name.clone(),
            is_error: output.is_error,
            latency_ms,
            bytes_returned,
            command: redacted_shell_command(&call),
            target_path: redacted_target_path(&call),
        });
    }
    (output, started.elapsed())
}

impl Agent {
    /// Snapshot affected paths before a mutating dispatch.
    ///
    /// Spec T7B item 3 — fail-closed: the snapshot runs in
    /// `spawn_blocking` (never on the async loop) and its outcome
    /// gates the tool. `Ok(true)` = snapshotted (or nothing to
    /// snapshot / checkpoints off — the operator opt-out);
    /// `Ok(false)` = the turn was cancelled while snapshotting;
    /// `Err(message)` = the snapshot failed and the mutating call
    /// must NOT run (callers turn it into an honest tool error).
    /// Honest scope: only `fs.write`/`fs.edit`/`fs.delete`/`fs.move`/
    /// `git.commit` paths
    /// are snapshotted (see [`crate::checkpoint::affected_paths`]);
    /// shell/code/MCP mutations are NOT covered by checkpoints.
    pub(super) async fn snapshot_before_dispatch(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        mutates: bool,
        cancel: &CancellationToken,
    ) -> std::result::Result<bool, String> {
        if !self.cfg.checkpoints || !mutates {
            return Ok(true);
        }
        let paths = crate::checkpoint::affected_paths(&call.name, &call.arguments);
        if paths.is_empty() {
            return Ok(true);
        }
        let cwd = ctx.cwd.clone();
        let session_id = ctx.session_id.clone();
        let tool_name = call.name.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            let store = crate::checkpoint::CheckpointStore::new(&cwd);
            store.snapshot(&session_id, &tool_name, &paths)
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(false),
            joined = snapshot => match joined {
                Ok(Ok(_manifest)) => Ok(true),
                Ok(Err(e)) => Err(format!(
                    "checkpoint snapshot before {} failed: {e}",
                    call.name
                )),
                Err(e) => Err(format!(
                    "checkpoint snapshot before {} failed: {e}",
                    call.name
                )),
            },
        }
    }

    /// Collect one model reply as joined text (no tools, no history
    /// mutation) for Self-Refine feedback/refine rounds. The caller
    /// passes the EFFECTIVE system prompt (personality + context
    /// files, spec T7B item 5 — the raw `cfg.system` used here
    /// before) and a caller-owned `usage` accumulator so refine
    /// sub-calls count toward the turn/session budgets exactly like
    /// main-loop calls. `messages` is taken by value (the caller
    /// builds a temporary probe history; the durable session
    /// history is never touched). Returns `Ok(None)` when the cancel
    /// token fired mid-stream. Observer text deltas still stream live.
    pub(super) async fn collect_model_text(
        &self,
        messages: Vec<Message>,
        ctx: &ToolContext,
        cancel: &CancellationToken,
        system: &str,
        usage: &mut UsageAccounting,
    ) -> Result<Option<String>> {
        let req = CompletionRequest {
            system: system.to_owned(),
            messages,
            tools: Vec::new(),
            reasoning_effort: self.cfg.reasoning_effort.clone(),
            max_tokens: self.cfg.max_output_tokens,
            response_format: None,
        };
        let mut stream = match tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            opened = self.provider.stream(req) => Some(opened),
        } {
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                self.hooks.on_error_blocking(&e).await;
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
            let event = event?;
            usage.observe(&event);
            match event {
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
                ProviderEvent::ToolCall(_)
                | ProviderEvent::ThoughtSignature { .. }
                | ProviderEvent::ServedBy { .. }
                | ProviderEvent::Done { .. }
                | ProviderEvent::CacheUsage { .. }
                | ProviderEvent::ReasoningUsage { .. } => {}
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
    /// is dropped and reported as a cancelled error output. Returns
    /// the output plus the measured dispatch latency (the same
    /// `dispatch_started` clock the trace facts use): the stall
    /// tracker's long-tool exemption keys on it.
    pub(super) async fn dispatch_observed(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> (primecortex_types::ToolOutput, std::time::Duration) {
        if let Some(observer) = &self.observer {
            observer.on_tool_started(&call.name, &call.arguments);
        }
        // Additive trace emission (Phase 1.2): dispatch timing starts
        // here so both exits below (paging tools, normal/cancelled
        // dispatch) report the same facts shape.
        let dispatch_started = std::time::Instant::now();
        let timed_facts = |output: &primecortex_types::ToolOutput| ToolCallFacts {
            name: call.name.clone(),
            is_error: output.is_error,
            latency_ms: u64::try_from(dispatch_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            bytes_returned: serde_json::to_vec(&output.content).map_or(0, |v| v.len()),
            // Additive (pc28): carry the requested shell command so
            // downstream efficiency reporting can classify cargo /
            // verify dispatches from facts, not from tool names.
            // Non-shell tools and missing/non-string arguments stay
            // honestly empty; the string is never derived from output.
            // Redacted before it leaves the loop (items 4/9): facts
            // are tracing data and must not carry credentials.
            command: redacted_shell_command(call),
            // Wave 4 acted-on instrumentation: fs-family target path
            // (redacted like `command`), `\"\"` otherwise.
            target_path: redacted_target_path(call),
        };
        // MemGPT paging tools operate on the agent-local page state.
        if matches!(call.name.as_str(), "memory.page_in" | "memory.page_out") {
            let page_id = call
                .arguments
                .get("page_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let output = match self.paged_state.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(paged) => {
                        let (payload, is_error) =
                            crate::paging::run_page_tool(paged, &call.name, page_id);
                        primecortex_types::ToolOutput {
                            content: payload,
                            is_error,
                        }
                    }
                    None => primecortex_types::ToolOutput::error(
                        "paging not active for this turn (no paging budget configured)",
                    ),
                },
                Err(_) => primecortex_types::ToolOutput::error("paging state poisoned"),
            };
            if let Some(observer) = &self.observer {
                observer.on_tool_finished(&call.name, output.is_error);
                observer.on_tool_call_timed(&timed_facts(&output));
            }
            return (output, dispatch_started.elapsed());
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
            // Observer preview only AFTER redaction (item 4).
            let preview: String = crate::redact::redact_str(&output.content.to_string())
                .chars()
                .take(600)
                .collect();
            observer.on_tool_result(&call.name, output.is_error, &preview);
            observer.on_tool_call_timed(&timed_facts(&output));
        }
        (output, dispatch_started.elapsed())
    }

    /// Post-dispatch bookkeeping for one tool result, applied in
    /// batch order (serial and parallel paths share this verbatim):
    /// error learning marks + first-error state hint, executed-only
    /// `tools_run` accounting, PostToolUse hook + redaction,
    /// trifecta provenance noting/marker, history append.
    /// `run_post=false` reproduces the malformed/nudged
    /// continue-path (no PostToolUse, no provenance marking);
    /// `mark_recovered=false` + `nudged=true` reproduces the
    /// loop-guard nudge marks (turn error + nudge, no recovered mark).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_tool_result(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        content: serde_json::Value,
        is_error: bool,
        executed: bool,
        dispatched: bool,
        run_post: bool,
        mark_recovered: bool,
        nudged: bool,
        history: &mut Vec<Message>,
        tools_run: &mut Vec<String>,
        turn_tool_error: &mut bool,
        recovered_tool_error: &mut bool,
        loop_guard_nudged: &mut bool,
        state_on_error_done: &mut bool,
        touched_paths: &[String],
        dynamic_context: &mut String,
        injected_memory_ids: &mut Vec<String>,
        provenance: &mut crate::guardrails::TurnProvenance,
        mutates: bool,
        tool_latency: std::time::Duration,
        stall_tracker: &mut StallTracker,
        lesson_state: &mut LessonTurnState,
        injection_plan: &mut Vec<InjectionPlanRow>,
        lesson_call_log: &mut Vec<String>,
        cancel: &CancellationToken,
    ) {
        // Stall detection (Masterplan 2.6): feed the progress
        // tracker with the PRE-hook content and the authoritative
        // executed flag before any post-processing can replace it.
        stall_tracker.note_call_timed(
            call,
            &content,
            is_error,
            executed,
            mutates,
            &ctx.cwd,
            tool_latency,
        );
        // pc16: log this call for the followed proxy (T46: tool
        // name + arguments — the name channel carries tool-name
        // lesson actions such as `browser.run` retries).
        lesson_call_log.push(format!("{} {}", call.name, call.arguments));
        // pc16 first-touch: an EXECUTED call touching a path injects
        // the top-k lessons for that path's scope (≤1× per scope glob
        // per turn, probation-gated) at the tail of the dynamic
        // suffix — visible from the next model call on.
        if executed {
            let targets = lesson_target_paths(&call.arguments, &ctx.cwd);
            if !targets.is_empty() {
                self.inject_lessons_for_scope(
                    &ctx.session_id,
                    &targets,
                    &[
                        primecortex_memory::LessonTrigger::TaskStart,
                        primecortex_memory::LessonTrigger::FirstTouch,
                    ],
                    &ctx.cwd,
                    lesson_state,
                    dynamic_context,
                    injection_plan,
                );
            }
        }
        if is_error {
            *turn_tool_error = true;
            if mark_recovered {
                *recovered_tool_error = true;
            }
            if nudged {
                *loop_guard_nudged = true;
            }
            let raw_error = tool_content_error_text(&content);
            if !*state_on_error_done {
                *state_on_error_done = true;
                self.state_hint_for_error(
                    &raw_error,
                    &ctx.cwd,
                    touched_paths,
                    dynamic_context,
                    injected_memory_ids,
                );
            }
            // pc16 on-failure: only REAL failures (read/grep
            // exploration errors excluded by `lesson_error_gate`)
            // look up `on_failure` lessons by normalized signature,
            // ≤1× per (signature, turn) — see `inject_lessons_for_error`.
            if lesson_error_gate(&call.name, &raw_error) {
                self.inject_lessons_for_error(
                    &ctx.session_id,
                    &raw_error,
                    &ctx.cwd,
                    lesson_state,
                    dynamic_context,
                    injection_plan,
                );
            }
        }
        // Executed-only `tools_run`: denied/blocked/unapproved/
        // ledger-blocked/nudged calls never reach this list, so
        // the quiet-stop classification below (and every other
        // consumer) sees only tools that actually ran.
        if executed {
            tools_run.push(call.name.clone());
        }
        // PostToolUse hooks may replace the content; secrets are
        // redacted regardless (fail-closed default in the notifier).
        // CORE-5: the hook runs on a blocking thread raced with the
        // turn cancel token, never on a runtime worker.
        let mut final_content = if run_post {
            let final_content = self
                .hooks
                .post_tool_use_blocking(call.clone(), content.clone(), is_error, cancel)
                .await;
            // Provenance marker + turn tracking: results of
            // untrusted-class tools (web/browser/MCP, reads outside
            // the workspace) are labelled as data-not-instructions
            // and poison the trifecta context for later egress.
            // Classification is capability-based (finding A6): the
            // registry resolves the tool's own capabilities, with the
            // definition-derived class as fallback.
            if dispatched
                && crate::guardrails::is_untrusted_result_with_caps(
                    &call.name,
                    Some(&call.arguments),
                    &ctx.cwd,
                    self.tools.capabilities(&call.name).unwrap_or_else(|| {
                        crate::guardrails::capabilities_for_name(&call.name, None)
                    }),
                )
            {
                provenance.note_tool_result_with_caps(
                    &call.name,
                    Some(&call.arguments),
                    &ctx.cwd,
                    self.tools.capabilities(&call.name).unwrap_or_else(|| {
                        crate::guardrails::capabilities_for_name(&call.name, None)
                    }),
                );
                crate::guardrails::mark_untrusted_content(final_content)
            } else {
                final_content
            }
        } else {
            content
        };
        // T32 observation-time web lessons: the first successful
        // browser.open/browser.run result knows the page title and
        // path, so matching lessons append to this result once per
        // turn per page structure (see after_turn).
        if executed && !is_error {
            self.inject_web_lessons_for_browser_result(
                &call.name,
                &call.arguments,
                &mut final_content,
                lesson_state,
                injection_plan,
                lesson_call_log.len(),
            );
        }
        history.push(Message {
            role: Role::Tool,
            content: vec![ContentPart::ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                content: final_content,
                is_error,
            }],
        });
    }

    /// The attached session store for the tool-effect ledger, when
    /// ledgering is on: `effect_ledger_enabled` config gate, the
    /// `PRIMECORTEX_EFFECT_LEDGER=0` env opt-out (read per dispatch),
    /// and a store attached via `reflections` (no store = nowhere
    /// durable to log = ledger off, see `AgentConfig` docs).
    pub(super) fn effect_ledger_store(&self) -> Option<Arc<crate::session_store::SessionStore>> {
        if !self.cfg.effect_ledger_enabled {
            return None;
        }
        let env_off = std::env::var("PRIMECORTEX_EFFECT_LEDGER")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
            })
            .unwrap_or(false);
        if env_off {
            return None;
        }
        self.cfg.reflections.clone()
    }

    /// Dispatch one tool through the append-only effect ledger:
    /// for a `mutates` tool with a ledger store attached, write the
    /// `pending` row (deterministic effect key) BEFORE dispatch and
    /// finalize it (`completed`/`failed` + result hash) afterwards.
    /// Fail-closed on the write side: a ledger error — or a key that
    /// is already recorded (post-crash retry) — blocks the tool
    /// entirely, it never runs unlogged. A FINALIZATION error after
    /// execution cannot un-run the effect: it is warned loudly and
    /// the entry stays `pending` for `sessions verify` to flag.
    /// Non-mutating tools and the no-store/no-ledger case dispatch
    /// exactly as [`Agent::dispatch_observed`].
    ///
    /// Returns `(output, executed, latency)`: `executed` is `true` only when
    /// the dispatch function was actually entered — ledger-blocked
    /// calls (write failure / already-recorded key) return `false`
    /// so callers never count them as run.
    pub(super) async fn dispatch_with_ledger(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        cancel: &CancellationToken,
        mutates: bool,
        turn_index: i64,
        call_index: &mut i64,
    ) -> (primecortex_types::ToolOutput, bool, std::time::Duration) {
        // Interactive live-browser tools (`browser.open`, `browser.cua`, `browser.cua`, ...)
        // operate on live observable UI state and must remain re-executable after server restarts
        // or session compaction without being permanently refused by a prior completed ledger key.
        let Some(store) = (mutates && !call.name.starts_with("browser."))
            .then(|| self.effect_ledger_store())
            .flatten()
        else {
            let (output, latency) = self.dispatch_observed(ctx, call, cancel).await;
            return (output, true, latency);
        };
        let effect_key = format!("{}:{turn_index}:{}", ctx.session_id, *call_index);
        *call_index += 1;
        let args_hash = crate::session_store::ledger_text_hash(&call.arguments.to_string());
        match store.ledger_begin(
            &ctx.session_id,
            turn_index,
            &effect_key,
            &call.name,
            &args_hash,
        ) {
            Err(e) => (
                primecortex_types::ToolOutput::error(format!(
                    "tool {} not executed: effect ledger write failed (fail-closed): {e}",
                    call.name
                )),
                false,
                std::time::Duration::ZERO,
            ),
            Ok((existing, false)) => (
                primecortex_types::ToolOutput::error(format!(
                    "tool {} not executed: effect {effect_key} already recorded \
                     with status {} — refusing to re-execute an effect of \
                     unknown outcome (inspect: sessions ledger/verify {})",
                    call.name, existing.status, ctx.session_id
                )),
                false,
                std::time::Duration::ZERO,
            ),
            Ok((_, true)) => {
                let (output, latency) = self.dispatch_observed(ctx, call, cancel).await;
                let status = if output.is_error {
                    crate::session_store::TOOL_EFFECT_FAILED
                } else {
                    crate::session_store::TOOL_EFFECT_COMPLETED
                };
                let result_hash =
                    crate::session_store::ledger_text_hash(&output.content.to_string());
                if let Err(e) = store.ledger_complete(&effect_key, status, &result_hash) {
                    eprintln!(
                        "primecortex: WARN effect ledger completion for {effect_key} \
                         failed after tool {} already executed (entry stays pending \
                         as a crash suspect): {e}",
                        call.name
                    );
                }
                (output, true, latency)
            }
        }
    }

    /// Whether any approver is wired that could be asked.
    pub(super) fn approvals_can_ask(&self) -> bool {
        self.async_approver.is_some() || self.approver.is_some()
    }

    /// Ask for approval: async approver first, then the synchronous
    /// callback, then deny. The async future is dropped on cancel;
    /// the synchronous callback runs on a blocking thread raced
    /// against cancel (finding A20) so a slow terminal prompt can
    /// never pin a runtime worker or ignore cancellation.
    ///
    /// Bound approvals (pc9): a still-valid pre-grant for exactly
    /// `hash(tool + canonical args)` is consumed (single-use) and
    /// covers this call without asking. Otherwise the approver is
    /// asked; a "yes" covers exactly this dispatch — it is NOT
    /// written to the ledger and burned in the same moment (the old
    /// grant+consume roundtrip had no function: the grant could
    /// never be observed by anyone else before being consumed).
    /// Pre-grants ([`Agent::grant_bound_approval`]) remain the one
    /// ledger path: a host grants ahead of time, the loop consumes.
    pub(super) async fn ask_approval(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> bool {
        let ledger = &self.cfg.guardrails.approvals;
        if ledger.consume_now(&call.name, &call.arguments) {
            return true;
        }
        if let Some(approver) = &self.async_approver {
            return tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                verdict = approver.approve(&ctx.session_id, &call.name, &call.arguments) => verdict,
            };
        }
        let Some(approver) = &self.approver else {
            return false;
        };
        let approver = Arc::clone(approver);
        let tool = call.name.clone();
        let args = call.arguments.clone();
        let joined = tokio::select! {
            biased;
            _ = cancel.cancelled() => return false,
            joined = tokio::task::spawn_blocking(move || approver(&tool, &args)) => joined,
        };
        joined.unwrap_or_default()
    }

    /// Notify the session sink, if any. A sink error after a turn is
    /// logged and reported (returns `true`), never propagated: the
    /// turn already happened and its outcome must stand — callers
    /// flag it on `TurnOutcome::persist_error` instead of discarding
    /// a successful turn (spec T7B item 10). Returns `false` when no
    /// sink is attached or the sink accepted the turn.
    pub(super) fn notify_sink(&self, history: &[Message], ctx: &ToolContext, steps: usize) -> bool {
        let session_id = ctx
            .session_id
            .parse::<SessionId>()
            .unwrap_or_else(|_| SessionId::default());
        if let Some(sink) = &self.sink
            && let Err(e) = sink.on_turn(session_id, history, steps)
        {
            eprintln!(
                "primecortex: session sink failed after turn (steps={steps}); \
                 the turn outcome stands and is flagged persist_error: {e}"
            );
            return true;
        }
        false
    }

    /// Fold drained subagent usage (finding A5) into a turn's own
    /// usage: `subagent.delegate` accumulates finished children's
    /// provider usage into the agent's sink during dispatch, and
    /// every `TurnOutcome` construction drains it exactly once —
    /// child tokens are never invisible, and never double-counted.
    /// Background children that finish after their parent turn has
    /// already returned land in the NEXT turn's outcome on the same
    /// agent (documented attribution limit; the snapshot always
    /// carries the child's own numbers immediately).
    pub(super) fn fold_subagent_usage(
        &self,
        base: primecortex_provider::Usage,
    ) -> primecortex_provider::Usage {
        let mut usage = base;
        let drained = {
            let Ok(mut sink) = self.subagent_usage_sink.lock() else {
                return usage;
            };
            std::mem::take(&mut *sink)
        };
        usage.prompt_tokens += drained.prompt_tokens;
        usage.completion_tokens += drained.completion_tokens;
        usage.turns_reported += drained.turns_reported;
        usage.cache_read_input_tokens += drained.cache_read_input_tokens;
        usage.cache_creation_input_tokens += drained.cache_creation_input_tokens;
        usage.cache_turns_reported += drained.cache_turns_reported;
        // CORE-11: drained child tokens also debit the session-budget
        // ledger (previously only the outcome carried them, so a
        // parent delegating all work never tripped its own cap).
        {
            let mut guard = match self.session_usage.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.prompt_tokens = guard.prompt_tokens.saturating_add(drained.prompt_tokens);
            guard.completion_tokens = guard
                .completion_tokens
                .saturating_add(drained.completion_tokens);
            guard.turns_reported = guard.turns_reported.saturating_add(drained.turns_reported);
            guard.cache_read_input_tokens = guard
                .cache_read_input_tokens
                .saturating_add(drained.cache_read_input_tokens);
            guard.cache_creation_input_tokens = guard
                .cache_creation_input_tokens
                .saturating_add(drained.cache_creation_input_tokens);
            guard.cache_turns_reported = guard
                .cache_turns_reported
                .saturating_add(drained.cache_turns_reported);
        }
        usage
    }
}
