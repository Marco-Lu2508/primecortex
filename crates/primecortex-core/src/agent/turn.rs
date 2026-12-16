//! The turn loop: [`Agent::run_turn`] and its cancellable/media variants.

use futures::StreamExt;
use primecortex_provider::{
    CompletionRequest, ProviderEvent, canonical_finish_reason, malformed_arguments_detail,
};
use primecortex_tools::{ToolCapabilities, ToolContext};
use primecortex_types::{ContentPart, Message};
use tokio_util::sync::CancellationToken;

use crate::agent::turn_setup::TurnSetup;

use std::sync::Arc;

use super::*;

/// Whether `def` may be speculatively pre-dispatched during
/// streaming: the tool's capabilities mark it a local idempotent
/// read (no egress, not interactive), AND the definition itself
/// is non-mutating and needs no approval. The capability comes
/// from the registry (the tool's own override when present, else
/// derived from the definition), so a new read tool is eligible
/// by marking its capability — no name list to maintain here.
/// Hooks/guardrails/trifecta still gate the actual dispatch.
pub(super) fn speculative_allowed(
    def: &primecortex_types::ToolDefinition,
    caps: ToolCapabilities,
) -> bool {
    !def.mutates
        && !def.requires_approval
        && caps.idempotent_read
        && !caps.egress
        && !caps.interactive
}

impl Agent {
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
        self.run_turn_cancellable_with_media(history, user_text, Vec::new(), ctx, cancel)
            .await
    }

    /// Run one cancellable user turn that may also carry routed multimodal
    /// parts (`ContentPart::Media` or extracted document text) alongside the
    /// user's prompt. When `extra_parts` is empty, behaves identically to
    /// [`Agent::run_turn_cancellable`] (zero solo token overhead).
    pub async fn run_turn_cancellable_with_media(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        extra_parts: Vec<ContentPart>,
        ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        // Publish this turn's cancel token for subagent delegation
        // (finding A5): `subagent.delegate` reads the cell at spawn
        // time, so cancelling the parent turn reaches background
        // children spawned during it instead of expiring with a
        // fresh token minted at attach time.
        if let Ok(mut cell) = self.turn_cancel_cell.lock() {
            *cell = cancel.clone();
        }
        // Session-start context (SOUL.md first) + personality prefix
        // shape the system prompt for this turn; `@`-references in the
        // user text expand inline before the model sees them. Both are
        // cwd-scoped and failure-tolerant (missing files = no context).
        let setup = self
            .prepare_turn(history, user_text.into(), extra_parts, ctx)
            .await;
        let TurnSetup {
            system,
            turn_user_text,
            mut provenance,
            mut dynamic_context,
            mut injected_memory_ids,
            active_playbook_ids,
            mut injection_plan,
            mut lesson_state,
            mut lesson_call_log,
            turn_start_dynamic_len,
            mut sent_annex_offset,
            mut mid_turn_annexes,
            mut all_text,
            mut tools_run,
            user_correction,
            mut turn_tool_error,
            mut loop_guard_nudged,
            mut recovered_tool_error,
            mut state_on_error_done,
            mut turn_touched_paths,
            ledger_turn_index,
            mut ledger_call_index,
            mut last_call_sig,
            mut repeats,
            mut loop_counts,
            mut headless_denied_tools,
            mut stall_tracker,
            mut stall_would_nudge,
            mut stall_would_abort,
            paging_budget,
            mut usage,
            mut last_provider_touch,
            turn_config_hash,
            tool_defs,
        } = setup;
        // Sink failures accumulate here and flag the outcome
        // (`persist_error`) instead of discarding the turn (item 10).
        let mut persist_error = false;
        // Session-budget ledger delta tracking (item 2): usage
        // already folded into `Agent::session_usage` for this turn.
        let mut folded_usage = Usage::default();
        // Cached tool definitions (item 8): built once per turn in
        // setup; refreshed only when a deferred activation changed
        // the definitions fingerprint mid-turn. The fingerprint must
        // cover ALL activation stores (registry layer + Smart/MCP
        // deferred proxies sharing a DeferredStore) — counting only
        // the registry layer left Smart activations invisible and
        // the model never saw the activated tools (T28 F1).
        let mut defs = tool_defs;
        let mut defs_fingerprint = self.tools.definitions_fingerprint();
        // tool_search budget (T28 F2): consecutive searches this
        // turn (reset by any non-search call), plus the turn-start
        // tool names so a budget refusal can name the tools the
        // searches activated since turn start.
        let mut consecutive_tool_searches: usize = 0;
        let turn_initial_tool_names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
        // Runaway-output telemetry (W5 T33): counters threaded into
        // every outcome below; the guard itself lives in
        // `runaway.rs`, its streaming/recovery wiring here.
        let mut runaway = RunawayTelemetry::default();

        for step in 0..self.cfg.guardrails.max_steps {
            if cancel.is_cancelled() {
                let steps = step;
                persist_error |= self.notify_sink(history, ctx, steps);
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps,
                    finished_cleanly: false,
                    usage: self.fold_subagent_usage(usage.usage()),
                    cancelled: true,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                    budget_exhausted: false,
                    persist_error,
                    output_truncated: false,
                    degenerate_output: false,
                    runaway,
                });
            }
            // Live mid-turn user steering: drain any messages queued while
            // tools or earlier steps ran and append them to the history
            // before the next model step.
            if let Some(q) = &self.steer_queue
                && let Ok(mut guard) = q.lock()
            {
                while let Some(steer_text) = guard.pop_front() {
                    let trimmed = steer_text.trim();
                    if !trimmed.is_empty() {
                        history.push(Message::user(format!("[USER STEERING] {trimmed}")));
                        if let Some(obs) = &self.observer {
                            obs.on_steer_applied(trimmed);
                        }
                    }
                }
            }
            // Service compaction first (real summary over the token
            // budget, fail-safe truncation inside the Compactor), then
            // the hook-driven legacy path for message-count pressure.
            // Both are pre-model-call hooks; post_compact observes each.
            // Side-call routing (2.3): `effective_compactor` swaps in
            // the side provider when one is configured; the 60%
            // trigger check itself is compaction policy (2.4) and
            // reads the attached service's config either way.
            if self
                .compactor
                .as_ref()
                .is_some_and(|c| c.config().over_budget(history))
                && let Some(compactor) = self.effective_compactor()
            {
                let before = history.len();
                let outcome = compactor
                    .compact_if_needed_cancellable(std::mem::take(history), &cancel)
                    .await;
                *history = outcome.history;
                self.hooks.post_compact(before, history.len());
            }
            // Optional hook-driven compaction before each model call.
            if let Some(target) = self.hooks.pre_compact_blocking(history.len()).await {
                let before = history.len();
                let compacted = crate::compaction::compact(std::mem::take(history), target);
                *history = compacted;
                self.hooks.post_compact(before, history.len());
            }
            // MemGPT paging AFTER compaction (spec T7B item 6), on the
            // same (possibly just-compacted) history the request will
            // carry: swap oldest non-head pages out as stubs to fit
            // the budget. Compaction ran first and may have shrunk
            // the history, so paging never pages a stale pre-compaction
            // clone. `history` itself stays the durable copy; only the
            // request rendering is paged (see `build_request_messages`).
            let mut paged_request_history: Option<Vec<Message>> = None;
            if let Some(budget) = paging_budget {
                let size = if self.cfg.page_size == 0 {
                    crate::paging::DEFAULT_PAGE_SIZE
                } else {
                    self.cfg.page_size
                };
                let mut paged = crate::paging::PagedHistory::pageify(history, size);
                // Preserve prior page_out decisions across steps by
                // content-hash id ONLY (CORE-8): the old positional
                // fallback re-applied a page-out to whatever different
                // content sat at that index after compaction
                // re-chunking. A shifted page simply re-pages by the
                // budget rule below.
                if let Ok(guard) = self.paged_state.lock()
                    && let Some(prev) = guard.as_ref()
                {
                    for prev_page in prev.pages() {
                        if prev_page.status != crate::paging::PageStatus::Out {
                            continue;
                        }
                        if paged.get(&prev_page.id).is_some() {
                            let _ = paged.page_out(&prev_page.id);
                        }
                    }
                }
                paged.page_out_to_fit(budget);
                paged_request_history = Some(paged.render());
                if let Ok(mut guard) = self.paged_state.lock() {
                    *guard = Some(paged);
                }
            }
            if let HookVerdict::Block { reason } = self
                .hooks
                .pre_model_call_blocking(step, history.len())
                .await
            {
                let err = PrimeCortexError::PermissionDenied(format!(
                    "model call blocked by hook: {reason}"
                ));
                self.hooks.on_error_blocking(&err).await;
                return Err(err);
            }
            // Keep only the single latest browser screenshot in memory/context and promote it
            // to native `ContentPart::Media` so EVERY provider wire (OpenAI Chat/Responses,
            // Anthropic, Gemini, Vertex AI, Azure AI Foundry, Bedrock) renders crisp vision
            // without sending ~100KB of raw base64 text or accumulating old frames.
            prune_old_tool_vision_urls(history);
            // Cached tool definitions (item 8): refreshed only when a
            // deferred activation changed the definitions fingerprint
            // since the cache was built (`tool_search` mid-turn).
            let fingerprint = self.tools.definitions_fingerprint();
            if fingerprint != defs_fingerprint {
                let mut fresh = self.tools.definitions();
                if paging_budget.is_some() {
                    fresh.extend(crate::paging::page_tool_definitions());
                }
                defs = Arc::new(fresh);
                defs_fingerprint = fingerprint;
            }
            // Per-call injection log: one transaction BEFORE the
            // provider dispatch below (skipped when this turn has
            // no learned-context candidates). A cancel that wins
            // the race right after this point can leave rows for a
            // call that never dispatched — accepted, documented in
            // `log_turn_injections`.
            // pc16: lessons appended since the last call ride THIS
            // request — stamp their first-sent tool-call index now
            // (only later calls can earn followed credit).
            for rendered in &mut lesson_state.rendered {
                if rendered.sent_at_call.is_none() {
                    rendered.sent_at_call = Some(lesson_call_log.len());
                }
            }
            if !cancel.is_cancelled() {
                self.log_turn_injections(&injection_plan, &ctx.session_id, ledger_turn_index, step);
            }
            // Cache keepalive (Masterplan 1.3, opt-in): if the tools of
            // the previous step kept the provider untouched past the
            // threshold, renew the prompt-cache TTL with one minimal
            // request on the step's own prefix before the real call.
            // Default off — see `CACHE_KEEPALIVE_THRESHOLD`.
            if !cancel.is_cancelled()
                && cache_keepalive_due(
                    self.cache_keepalive_enabled,
                    self.provider.prompt_cache_enabled(),
                    last_provider_touch.elapsed(),
                    self.cache_keepalive_threshold,
                )
            {
                // No touch reset needed here: the real model stream
                // below resets the clock when it finishes (and every
                // early-return path ends the turn anyway).
                let keepalive_req = CompletionRequest {
                    system: system.clone(),
                    messages: build_request_messages(
                        history,
                        paged_request_history.as_ref(),
                        &dynamic_context[..turn_start_dynamic_len],
                        &turn_user_text,
                        &mid_turn_annexes,
                    ),
                    tools: defs.to_vec(),
                    reasoning_effort: self.cfg.reasoning_effort.clone(),
                    max_tokens: self.cfg.max_output_tokens,
                    response_format: None,
                };
                self.send_cache_keepalive(&keepalive_req, &cancel).await;
            }
            let model_call_started = std::time::Instant::now();
            type SpeculativeHandle =
                tokio::task::JoinHandle<(primecortex_types::ToolOutput, std::time::Duration)>;
            const MAX_MID_STREAM_RETRIES: u32 = 2;
            let mut stream_attempt: u32 = 0;
            // Degenerate retry (T33): at most one corrective retry
            // per step; a second trip stops the turn honestly.
            let mut degenerate_retry_done = false;
            let mut degenerate_stop = false;
            let (
                turn_text,
                calls,
                thought_signatures,
                finish_reason,
                saw_done,
                step_input_tokens,
                step_output_tokens,
                step_cache_read_tokens,
                step_cache_creation_tokens,
                cancelled_mid_stream,
                speculative_handles,
                pre_hook_verdicts,
            ) = loop {
                // Build the request fresh per attempt and MOVE it into
                // the provider call (item 8): the previous shape cloned
                // the full history + definitions into every attempt.
                // Retries are rare, so rebuilding there is cheaper than
                // cloning on the common path.
                let req = CompletionRequest {
                    system: if degenerate_retry_done {
                        format!("{system}\n\n{DEGENERATE_CORRECTIVE_NOTE}")
                    } else {
                        system.clone()
                    },
                    messages: build_request_messages(
                        history,
                        paged_request_history.as_ref(),
                        &dynamic_context[..turn_start_dynamic_len],
                        &turn_user_text,
                        &mid_turn_annexes,
                    ),
                    tools: defs.to_vec(),
                    reasoning_effort: self.cfg.reasoning_effort.clone(),
                    max_tokens: self.cfg.max_output_tokens,
                    response_format: None,
                };
                let mut stream = match tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    opened = self.provider.stream(req) => Some(opened),
                } {
                    Some(Ok(stream)) => stream,
                    Some(Err(e)) => {
                        if stream_attempt < MAX_MID_STREAM_RETRIES
                            && primecortex_provider::retry::is_retryable(&e)
                            && !cancel.is_cancelled()
                        {
                            let backoff_ms = 800u64 * (1u64 << stream_attempt);
                            stream_attempt += 1;
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {}
                                _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                            }
                            if !cancel.is_cancelled() {
                                continue;
                            }
                        }
                        // Persist all prior completed steps before returning the error so
                        // long multi-step turns (e.g. 70+ steps) are never lost on a provider outage.
                        // (The persist flag itself is moot on this error return;
                        // `notify_sink` still logs a sink failure loudly.)
                        let _ = self.notify_sink(history, ctx, step);
                        self.hooks.on_error_blocking(&e).await;
                        return Err(e);
                    }
                    None => {
                        persist_error |= self.notify_sink(history, ctx, step);
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step,
                            finished_cleanly: false,
                            usage: self.fold_subagent_usage(usage.usage()),
                            cancelled: true,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: false,
                            stall_aborted: false,
                            stall_would_nudge,
                            stall_would_abort,
                            budget_exhausted: false,
                            persist_error,
                            output_truncated: false,
                            degenerate_output: false,
                            runaway,
                        });
                    }
                };
                let mut turn_text = String::new();
                let mut calls: Vec<ToolCall> = Vec::new();
                let mut thought_signatures: Vec<(String, Option<String>)> = Vec::new();
                let mut finish_reason = String::new();
                let mut saw_done = false;
                let mut step_input_tokens: Option<u32> = None;
                let mut step_output_tokens: Option<u32> = None;
                let mut step_cache_read_tokens: Option<u32> = None;
                let mut step_cache_creation_tokens: Option<u32> = None;
                let mut cancelled_mid_stream = false;
                let mut speculative_open = true;
                let mut speculative_in_flight = 0usize;
                let mut speculative_handles: Vec<Option<SpeculativeHandle>> = Vec::new();
                let mut pre_hook_verdicts: Vec<Option<HookVerdict>> = Vec::new();
                let mut stream_loop_counts = loop_counts.clone();
                // tool_search budget mirror for the speculative
                // gate below: seeded from the turn-level counter
                // (Phase 1 recounts authoritatively after the
                // stream), updated per streamed call.
                let mut stream_consecutive_searches = consecutive_tool_searches;
                let mut stream_provenance = provenance;
                let mut stream_last_sig = last_call_sig.clone();
                let mut stream_repeats = repeats;
                let mut retry_this_stream = false;
                // Degenerate-repetition guard (T33), one detector
                // per channel; reset per attempt.
                let mut text_guard = DegenerateGuard::default();
                let mut thinking_guard = DegenerateGuard::default();
                let mut thinking_chars = 0usize;
                let mut degenerate_trip: Option<usize> = None;
                while let Some(event) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    next = stream.next() => next,
                } {
                    let event = match event {
                        Ok(e) => e,
                        Err(e) => {
                            for h in speculative_handles.drain(..).flatten() {
                                h.abort();
                            }
                            if stream_attempt < MAX_MID_STREAM_RETRIES
                                && primecortex_provider::retry::is_retryable(&e)
                                && !cancel.is_cancelled()
                            {
                                let backoff_ms = 800u64 * (1u64 << stream_attempt);
                                stream_attempt += 1;
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {}
                                    _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                                }
                                if !cancel.is_cancelled() {
                                    retry_this_stream = true;
                                    break;
                                }
                            }
                            let _ = self.notify_sink(history, ctx, step);
                            self.hooks.on_error_blocking(&e).await;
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
                            if let Some(keep_in_buffer) = text_guard.observe(&t) {
                                let prefix =
                                    turn_text.len().saturating_sub(text_guard.buffer_len());
                                degenerate_trip = Some(prefix + keep_in_buffer);
                                break;
                            }
                        }
                        ProviderEvent::ThinkingDelta(t) => {
                            if let Some(observer) = &self.observer {
                                observer.on_thinking_delta(&t);
                            }
                            thinking_chars += t.chars().count();
                            if thinking_guard.observe(&t).is_some() {
                                degenerate_trip = Some(turn_text.len());
                                break;
                            }
                        }
                        ProviderEvent::ThoughtSignature {
                            signature,
                            tool_call_id,
                        } => {
                            thought_signatures.push((signature, tool_call_id));
                        }
                        ProviderEvent::ToolCall(c) => {
                            let call = ToolCall {
                                id: c.id,
                                name: c.name,
                                arguments: c.arguments,
                            };
                            if call.name == "tool_search" {
                                stream_consecutive_searches += 1;
                            } else {
                                stream_consecutive_searches = 0;
                            }
                            let mut spawned = None;
                            let mut cached_hook = None;
                            if speculative_open
                                && speculative_in_flight < MAX_PARALLEL_TOOL_CONCURRENCY
                                && !cancel.is_cancelled()
                                && malformed_arguments_detail(&call.arguments).is_none()
                            {
                                let sig = (call.name.clone(), call.arguments.to_string());
                                if stream_last_sig.as_ref() == Some(&sig) {
                                    stream_repeats += 1;
                                } else {
                                    stream_repeats = 0;
                                    stream_last_sig = Some(sig);
                                }
                                let lc = {
                                    let entry = stream_loop_counts
                                        .entry(tool_call_signature(&call.name, &call.arguments))
                                        .or_insert(0);
                                    *entry += 1;
                                    *entry
                                };
                                let def = defs.iter().find(|d| d.name == call.name);
                                // Capability (registry override, else
                                // derived from the definition) decides
                                // speculative eligibility — no name list.
                                let caps = def.as_ref().map(|d| {
                                    self.tools.capabilities(&call.name).unwrap_or_else(|| {
                                        ToolCapabilities::derive_from_definition(d)
                                    })
                                });
                                if lc < LOOP_GUARD_NUDGE_AT
                                    && (call.name != "tool_search"
                                        || stream_consecutive_searches <= TOOL_SEARCH_BUDGET)
                                    && let Some(d) = def
                                    && let Some(caps) = caps
                                    && speculative_allowed(d, caps)
                                {
                                    let hv = self
                                        .hooks
                                        .pre_tool_use_blocking_cancellable(
                                            call.clone(),
                                            Some(d.name.clone()),
                                            ctx.session_id.clone(),
                                            &cancel,
                                        )
                                        .await;
                                    let gd = self.cfg.guardrails.decide_with_args(
                                        d,
                                        Some(&call.arguments),
                                        step,
                                        stream_repeats,
                                    );
                                    let ta = self.cfg.guardrails.trifecta_action_for_caps(
                                        &stream_provenance,
                                        &call.name,
                                        self.tools.capabilities(&call.name).unwrap_or_else(|| {
                                            crate::guardrails::capabilities_for_name(
                                                &call.name,
                                                defs.iter().find(|d| d.name == call.name),
                                            )
                                        }),
                                    );
                                    if hv == HookVerdict::Allow
                                        && gd == GuardrailDecision::Allow
                                        && matches!(ta, crate::guardrails::TrifectaAction::Allow)
                                    {
                                        stream_provenance.note_tool_result(
                                            &call.name,
                                            Some(&call.arguments),
                                            &ctx.cwd,
                                        );
                                        let tools_arc = Arc::clone(&self.tools);
                                        let obs = self.observer.clone();
                                        let ctx_owned = ctx.clone();
                                        let call_owned = call.clone();
                                        let cancel_owned = cancel.clone();
                                        spawned = Some(tokio::spawn(async move {
                                            dispatch_tool_speculative(
                                                tools_arc,
                                                obs,
                                                ctx_owned,
                                                call_owned,
                                                cancel_owned,
                                            )
                                            .await
                                        }));
                                        speculative_in_flight += 1;
                                    } else {
                                        speculative_open = false;
                                    }
                                    cached_hook = Some(hv);
                                } else {
                                    speculative_open = false;
                                }
                            } else {
                                speculative_open = false;
                            }
                            speculative_handles.push(spawned);
                            pre_hook_verdicts.push(cached_hook);
                            calls.push(call);
                        }
                        ProviderEvent::CacheUsage {
                            cache_read_input_tokens,
                            cache_creation_input_tokens,
                        } => {
                            // Creation count already folded into `usage` by
                            // `usage.observe` above; read + creation also
                            // ride the step facts for the trace recorder.
                            step_cache_read_tokens = cache_read_input_tokens;
                            step_cache_creation_tokens = cache_creation_input_tokens;
                        }
                        ProviderEvent::Done {
                            finish_reason: fr,
                            prompt_tokens,
                            completion_tokens,
                        } => {
                            // First Done terminates the step: canonicalise
                            // the wire wording here too (defense in depth
                            // for providers that bypass the wire mapping)
                            // and stop consuming — anything after Done is
                            // not part of this model step. A stream that
                            // ends WITHOUT Done leaves `saw_done` false
                            // and is never a clean finish (see below).
                            saw_done = true;
                            finish_reason = canonical_finish_reason(&fr);
                            step_input_tokens = prompt_tokens;
                            step_output_tokens = completion_tokens;
                            break;
                        }
                    }
                }
                if let Some(keep) = degenerate_trip {
                    // Abort this stream: speculative dispatches from
                    // the aborted attempt never land, the degenerate
                    // tail is discarded (prefix kept on a stop,
                    // whole attempt replaced on the one retry), and
                    // the aborted partial is folded into usage as a
                    // chars/4 estimate so turn/session budgets count
                    // it (T33 item 5) — no Done will ever arrive.
                    for h in speculative_handles.drain(..).flatten() {
                        h.abort();
                    }
                    let discarded =
                        turn_text.get(keep..).map_or(0, |s| s.chars().count()) + thinking_chars;
                    let estimate = estimate_aborted_tokens(discarded);
                    if estimate > 0 {
                        usage.observe(&ProviderEvent::Done {
                            finish_reason: String::new(),
                            prompt_tokens: None,
                            completion_tokens: Some(estimate),
                        });
                    }
                    runaway.degenerate_aborts += 1;
                    turn_text.truncate(keep.min(turn_text.len()));
                    calls.clear();
                    if !degenerate_retry_done {
                        degenerate_retry_done = true;
                        retry_this_stream = true;
                    } else {
                        degenerate_stop = true;
                    }
                }
                if retry_this_stream {
                    continue;
                }
                if cancel.is_cancelled() {
                    cancelled_mid_stream = true;
                }
                break (
                    turn_text,
                    calls,
                    thought_signatures,
                    finish_reason,
                    saw_done,
                    step_input_tokens,
                    step_output_tokens,
                    step_cache_read_tokens,
                    step_cache_creation_tokens,
                    cancelled_mid_stream,
                    speculative_handles,
                    pre_hook_verdicts,
                );
            };
            let mut speculative_handles = speculative_handles;
            let mut pre_hook_verdicts = pre_hook_verdicts;
            // The model stream touched the provider just now: the
            // keepalive clock restarts here, so only the following
            // tool execution (plus overhead) counts toward the TTL.
            last_provider_touch = std::time::Instant::now();
            // Token budget (item 2): fold this model call's usage
            // into the session ledger and check the caps NOW — after
            // every model call, before any tool of this step runs.
            // Runaway telemetry (T33): reported step output max and
            // length finishes, counted before any stop path below.
            runaway.note_step_output(step_output_tokens);
            if saw_done && is_length_finish(&finish_reason) {
                runaway.finish_length += 1;
            }
            let budget_hit = self.record_turn_usage(&usage.usage(), &mut folded_usage);

            // Model call finished: hand over to hooks before any tool runs.
            self.hooks
                .post_model_call(step, turn_text.len(), calls.len(), &finish_reason);
            // Additive trace emission (Phase 1.2): one facts event per
            // dispatched main-loop step, before any tool of this step
            // runs (tool facts follow via `dispatch_observed`).
            if let Some(observer) = &self.observer {
                observer.on_model_step_finished(&ModelStepFacts {
                    step,
                    input_tokens: step_input_tokens,
                    output_tokens: step_output_tokens,
                    cache_read_tokens: step_cache_read_tokens,
                    cache_creation_tokens: step_cache_creation_tokens,
                    finish_reason: finish_reason.clone(),
                    latency_ms: u64::try_from(model_call_started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                    config_hash: turn_config_hash.clone(),
                });
            }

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
            for (signature, tool_call_id) in thought_signatures {
                assistant_parts.push(ContentPart::ThoughtSignature {
                    signature,
                    tool_call_id,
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
                for h in speculative_handles.into_iter().flatten() {
                    h.abort();
                }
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
                persist_error |= self.notify_sink(history, ctx, step);
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps: step,
                    finished_cleanly: false,
                    usage: self.fold_subagent_usage(usage.usage()),
                    cancelled: true,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                    budget_exhausted: false,
                    persist_error,
                    output_truncated: false,
                    degenerate_output: false,
                    runaway,
                });
            }

            if budget_hit {
                // Token budget exceeded after this model call (item 2):
                // stop the turn cleanly — close any tool calls of this
                // step with an honest not-executed result (no dangling
                // calls, nothing dispatched) and report
                // `budget_exhausted`, never a success.
                for h in speculative_handles.into_iter().flatten() {
                    h.abort();
                }
                for call in &calls {
                    history.push(Message {
                        role: Role::Tool,
                        content: vec![ContentPart::ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: serde_json::json!({
                                "error": format!(
                                    "tool {} not executed: turn token budget exhausted",
                                    call.name
                                )
                            }),
                            is_error: true,
                        }],
                    });
                }
                persist_error |= self.notify_sink(history, ctx, step + 1);
                self.reflect_after_turn(
                    history,
                    ctx,
                    crate::reflect::TurnSignal {
                        finished_cleanly: false,
                        cancelled: false,
                        steps_exhausted: false,
                        tool_errors: turn_tool_error,
                        tools_executed: tools_run.len(),
                        loop_guard_stopped: false,
                        quiet_stop: false,
                        explicit_outcome: self.cfg.explicit_outcome_signal,
                        user_correction,
                        steps: step + 1,
                        loop_guard_nudged,
                        recovered_tool_error,
                        task_p50_steps: None,
                        verification: self.turn_verification(history),
                    },
                    &injected_memory_ids,
                    &active_playbook_ids,
                    &lesson_state.rendered,
                    &lesson_call_log,
                )
                .await;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps: step + 1,
                    finished_cleanly: false,
                    usage: self.fold_subagent_usage(usage.usage()),
                    cancelled: false,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                    budget_exhausted: true,
                    persist_error,
                    output_truncated: false,
                    degenerate_output: false,
                    runaway,
                });
            }

            if degenerate_stop {
                // Second degenerate trip in this step (T33): stop
                // honestly. The kept prefix is already in history;
                // calls were cleared with the aborted attempt.
                persist_error |= self.notify_sink(history, ctx, step + 1);
                self.reflect_after_turn(
                    history,
                    ctx,
                    crate::reflect::TurnSignal {
                        finished_cleanly: false,
                        cancelled: false,
                        steps_exhausted: false,
                        tool_errors: turn_tool_error,
                        tools_executed: tools_run.len(),
                        loop_guard_stopped: false,
                        quiet_stop: false,
                        explicit_outcome: self.cfg.explicit_outcome_signal,
                        user_correction,
                        steps: step + 1,
                        loop_guard_nudged,
                        recovered_tool_error,
                        task_p50_steps: None,
                        verification: self.turn_verification(history),
                    },
                    &injected_memory_ids,
                    &active_playbook_ids,
                    &lesson_state.rendered,
                    &lesson_call_log,
                )
                .await;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps: step + 1,
                    finished_cleanly: false,
                    usage: self.fold_subagent_usage(usage.usage()),
                    cancelled: false,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                    budget_exhausted: false,
                    persist_error,
                    output_truncated: false,
                    degenerate_output: true,
                    runaway,
                });
            }

            if saw_done && is_length_finish(&finish_reason) {
                // Length-truncation recovery (T33 item 2), bounded
                // to MAX_TRUNCATION_RECOVERIES per turn. A batch
                // cut inside tool calls is NEVER executed (speculative
                // handles aborted, every call closed with the split
                // hint); plain text is kept and nudged to continue.
                let exhausted = runaway.truncation_recoveries >= MAX_TRUNCATION_RECOVERIES;
                if !calls.is_empty() {
                    for h in speculative_handles.into_iter().flatten() {
                        h.abort();
                    }
                    for call in &calls {
                        history.push(Message {
                            role: Role::Tool,
                            content: vec![ContentPart::ToolResult {
                                tool_call_id: call.id.clone(),
                                name: call.name.clone(),
                                content: serde_json::json!({
                                    "error": truncated_tool_call_text(
                                        &call.name,
                                        step_output_tokens,
                                        self.cfg.max_output_tokens,
                                    )
                                }),
                                is_error: true,
                            }],
                        });
                    }
                    if !exhausted {
                        runaway.truncation_recoveries += 1;
                        continue;
                    }
                } else if !exhausted {
                    runaway.truncation_recoveries += 1;
                    history.push(Message::user(truncated_continuation_text(
                        step_output_tokens,
                        self.cfg.max_output_tokens,
                    )));
                    continue;
                }
                // Recoveries exhausted: stop honestly, text kept.
                persist_error |= self.notify_sink(history, ctx, step + 1);
                self.reflect_after_turn(
                    history,
                    ctx,
                    crate::reflect::TurnSignal {
                        finished_cleanly: false,
                        cancelled: false,
                        steps_exhausted: false,
                        tool_errors: turn_tool_error,
                        tools_executed: tools_run.len(),
                        loop_guard_stopped: false,
                        quiet_stop: false,
                        explicit_outcome: self.cfg.explicit_outcome_signal,
                        user_correction,
                        steps: step + 1,
                        loop_guard_nudged,
                        recovered_tool_error,
                        task_p50_steps: None,
                        verification: self.turn_verification(history),
                    },
                    &injected_memory_ids,
                    &active_playbook_ids,
                    &lesson_state.rendered,
                    &lesson_call_log,
                )
                .await;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps: step + 1,
                    finished_cleanly: false,
                    usage: self.fold_subagent_usage(usage.usage()),
                    cancelled: false,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                    budget_exhausted: false,
                    persist_error,
                    output_truncated: true,
                    degenerate_output: false,
                    runaway,
                });
            }

            if calls.is_empty() {
                // Clean ONLY on a canonical terminal stop that was
                // actually signalled: a missing Done (stream EOF /
                // dropped connection) is not clean, and neither are
                // truncation reasons or a bare `tool_calls` finish
                // without calls. Providers canonicalise wire wording
                // (`end_turn`/`STOP`/`completed`/… -> `stop`); the
                // agent canonicalises again on receipt (see Done arm).
                let model_stopped_cleanly = saw_done && finish_reason == "stop";
                // Self-Refine (Hermes FEEDBACK→REFINE): the same model
                // reviews its own answer and either declares it final
                // (stop marker in the feedback) or refines it. Spec
                // T7B item 5: sub-calls run on the EFFECTIVE system
                // prompt (the `system` built at turn start, incl.
                // context files), their usage folds into the
                // turn/session budgets after every sub-call, and the
                // feedback exchange stays in temporary probe
                // histories — only the final refined answer is
                // persisted (it replaces the draft assistant message
                // below). Only clean finishes refine; tool turns
                // never do.
                let mut refined_text = turn_text.clone();
                let mut refine_rounds = 0usize;
                let mut refine_budget_hit = false;
                let refine_budget = self.cfg.self_refine_rounds.min(MAX_SELF_REFINE_ROUNDS);
                if model_stopped_cleanly && refine_budget > 0 && !cancel.is_cancelled() {
                    for round in 1..=refine_budget {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let feedback_prompt = format!(
                            "Review your previous answer for correctness, clarity and \
                             completeness. Reply with concise feedback only. If the answer \
                             is final, end with exactly: {SELF_REFINE_STOP_MARKER}."
                        );
                        let mut probe = history.clone();
                        probe.push(Message::user(feedback_prompt));
                        let feedback = match self
                            .collect_model_text(probe, ctx, &cancel, &system, &mut usage)
                            .await
                        {
                            Ok(Some(text)) => text,
                            Ok(None) => break, // cancelled mid-feedback
                            Err(e) => return Err(e),
                        };
                        let continue_ = self_refine_continues(&feedback);
                        if let Some(observer) = &self.observer {
                            observer.on_self_refine_feedback(round, &feedback, continue_);
                        }
                        if self.record_turn_usage(&usage.usage(), &mut folded_usage) {
                            refine_budget_hit = true;
                            break;
                        }
                        if !continue_ {
                            break;
                        }
                        let mut probe = history.clone();
                        probe.push(Message {
                            role: Role::Assistant,
                            content: vec![ContentPart::Text { text: feedback }],
                        });
                        probe.push(Message::user(
                            "Refine your previous answer using that feedback. Reply with \
                             the improved answer only.",
                        ));
                        let refined = match self
                            .collect_model_text(probe, ctx, &cancel, &system, &mut usage)
                            .await
                        {
                            Ok(Some(text)) => text,
                            Ok(None) => break,
                            Err(e) => return Err(e),
                        };
                        refined_text = refined;
                        refine_rounds = round;
                        if self.record_turn_usage(&usage.usage(), &mut folded_usage) {
                            refine_budget_hit = true;
                            break;
                        }
                    }
                }
                if refine_rounds > 0 {
                    // Persist ONLY the final refined answer (item 5):
                    // it replaces the draft assistant message pushed
                    // for this step; the feedback never entered
                    // `history`. If the draft message has an
                    // unexpected shape, append the final answer once
                    // instead of silently dropping it.
                    let replaced = match history.last_mut() {
                        Some(last)
                            if last.role == Role::Assistant
                                && !turn_text.is_empty()
                                && last.plain_text() == turn_text =>
                        {
                            *last = Message {
                                role: Role::Assistant,
                                content: vec![ContentPart::Text {
                                    text: refined_text.clone(),
                                }],
                            };
                            true
                        }
                        _ => false,
                    };
                    if !replaced {
                        history.push(Message {
                            role: Role::Assistant,
                            content: vec![ContentPart::Text {
                                text: refined_text.clone(),
                            }],
                        });
                    }
                }
                let steps = step + 1;
                // Quiet-stop gate (Finish-Gate light): evaluated on
                // the EFFECTIVE text (a refined answer rescues the
                // turn; an empty refined text stays quiet) and the
                // tools actually executed. A quiet stop is not a
                // clean finish: reflect/ExpeL below receive
                // `finished_cleanly = false` (failure pool), the
                // sink is notified as for every finished turn, and
                // observers get the dedicated event. NOTE:
                // `SessionSink` itself lives in `sink.rs` (outside
                // this change's file scope) — the quiet_stop fact
                // rides on the outcome + observer, the sink call
                // itself stays the existing per-turn event.
                let effective_text = if refine_rounds > 0 {
                    refined_text.clone()
                } else {
                    all_text.clone()
                };
                let quiet_stop = is_quiet_stop(&effective_text, &tools_run, cancel.is_cancelled());
                // A cancel that fired during Self-Refine (the refine
                // loop above breaks out with `cancel` set) is never a
                // success: `finished_cleanly` stays false and the
                // cancelled flag is passed to reflection honestly, so
                // no success is pooled and nothing is learned from a
                // turn the user aborted mid-refine.
                let finished_cleanly = model_stopped_cleanly
                    && !quiet_stop
                    && !cancel.is_cancelled()
                    && !refine_budget_hit;
                if quiet_stop && let Some(observer) = &self.observer {
                    observer.on_quiet_stop();
                }
                persist_error |= self.notify_sink(history, ctx, steps);
                self.reflect_after_turn(
                    history,
                    ctx,
                    crate::reflect::TurnSignal {
                        finished_cleanly,
                        cancelled: cancel.is_cancelled(),
                        steps_exhausted: false,
                        tool_errors: turn_tool_error,
                        tools_executed: tools_run.len(),
                        loop_guard_stopped: false,
                        quiet_stop,
                        explicit_outcome: self.cfg.explicit_outcome_signal,
                        user_correction,
                        steps,
                        loop_guard_nudged,
                        recovered_tool_error,
                        task_p50_steps: None,
                        verification: self.turn_verification(history),
                    },
                    &injected_memory_ids,
                    &active_playbook_ids,
                    &lesson_state.rendered,
                    &lesson_call_log,
                )
                .await;
                return Ok(TurnOutcome {
                    text: effective_text,
                    tools_run,
                    steps,
                    finished_cleanly,
                    usage: self.fold_subagent_usage(usage.usage()),
                    cancelled: cancel.is_cancelled(),
                    self_refine_rounds: refine_rounds,
                    quiet_stop,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                    budget_exhausted: refine_budget_hit,
                    persist_error,
                    output_truncated: false,
                    degenerate_output: false,
                    runaway,
                });
            }

            // Local definitions (`defs`) were built before `req` above so both
            // `stream.next()` pre-dispatch and Phase 1 guardrails share them.

            // --- Parallel read-only dispatch (Masterplan 1.5) ---
            //
            // Phase 1 evaluates every synchronous per-call gate of
            // this batch in ORIGINAL order — cancel check, malformed
            // arguments, loop-guard counting (nudge/abort), guardrail
            // decision, PreToolUse hook, lethal-trifecta gate — and
            // classifies each call `Prepared`. Phase 2 then walks the
            // batch in original order executing: Immediate results are
            // already determined (never dispatched, never counted
            // executed); consecutive Parallel calls (definition
            // `!mutates && !requires_approval`, composed decision
            // Allow, not the agent-local paging tools) dispatch
            // concurrently in bounded chunks via `dispatch_observed`
            // (for `!mutates` that IS `dispatch_with_ledger`: no
            // checkpoint snapshot, no effect-ledger row, executed);
            // everything else keeps the exact serial path (snapshot,
            // ledger, approval ask) in batch order. Results, hooks,
            // provenance and `tools_run` accounting are applied in
            // Phase 2 batch order, so completion order can never
            // leak into history. Loop-guard counts are taken in
            // Phase 1 in batch order — identical calls count exactly
            // as in the old serial loop.
            //
            // Trifecta subtlety: Phase-1 decisions precede every
            // result of this batch, while the serial loop decided
            // call i AFTER call i-1's result had poisoned provenance.
            // `note_tool_result` is a pure name+args function, so a
            // tentative provenance clone seeded with the note of
            // every may-dispatch call (Allow or NeedsApproval)
            // reproduces the serial decisions; for approval-/
            // ledger-gated calls that then never dispatch it can
            // only over-approximate (trifecta intervenes earlier) —
            // the fail-safe direction, never a loosened gate.
            enum Prepared {
                /// Result already determined in Phase 1; never
                /// dispatched. `run_post` keeps the old split:
                /// denied/blocked outputs were post-processed
                /// (PostToolUse + provenance + error marks), the
                /// malformed/nudged continue-paths were not.
                Immediate {
                    call_idx: usize,
                    content: serde_json::Value,
                    is_error: bool,
                    run_post: bool,
                    mark_recovered: bool,
                    nudged: bool,
                    loop_count: usize,
                    paths_len: usize,
                },
                /// Read-only, decision Allow: may run concurrently
                /// with neighbouring Parallel calls.
                Parallel { call_idx: usize, paths_len: usize },
                /// Mutating / approval-gated / paging: exact old
                /// serial path (snapshot → approval → ledger →
                /// dispatch) in Phase 2 batch order.
                Serial {
                    call_idx: usize,
                    decision: GuardrailDecision,
                    mutates: bool,
                    paths_len: usize,
                },
                /// Loop-guard abort at this call: Phase 2 closes
                /// this and every remaining call with `text`
                /// (identical-call abort or tool_search budget).
                Abort {
                    call_idx: usize,
                    count: usize,
                    text: String,
                },
                /// Cancel observed in Phase 1 at this call: Phase 2
                /// closes this and every remaining call cancelled.
                CancelFrom { call_idx: usize },
            }
            let prepared_call_idx = |item: &Prepared| match item {
                Prepared::Immediate { call_idx, .. }
                | Prepared::Parallel { call_idx, .. }
                | Prepared::Serial { call_idx, .. }
                | Prepared::Abort { call_idx, .. }
                | Prepared::CancelFrom { call_idx } => *call_idx,
            };

            // Stall detection: this batch's results feed the tracker
            // (via `finish_tool_result` in Phase 2) and are judged
            // once, at step end, after the loop guard had its say.
            stall_tracker.begin_step();
            // Phase 1: serial gate evaluation in batch order.
            let mut prepared: Vec<Prepared> = Vec::with_capacity(calls.len());
            let mut tentative_provenance = provenance;
            for (call_idx, call) in calls.iter().enumerate() {
                // State-retrieval query input: paths this turn's tool
                // arguments have touched so far (on-error point (b)
                // signature; collected before any error branch can fire).
                paths_from_json_value(&call.arguments, &ctx.cwd, &mut turn_touched_paths);
                if cancel.is_cancelled() {
                    prepared.push(Prepared::CancelFrom { call_idx });
                    break;
                }
                // Malformed tool JSON is NEVER dispatched: providers
                // mark truncated/corrupt argument strings (see
                // `parse_tool_arguments`) and a literal null is treated
                // the same way. The model gets an honest tool-error
                // result naming the raw fragment; the call does not
                // count as executed (`tools_run`) and does not feed
                // the loop guard.
                if let Some(raw_detail) = malformed_arguments_detail(&call.arguments) {
                    let shown: String = raw_detail.chars().take(200).collect();
                    let text = if shown.is_empty() {
                        format!(
                            "tool {} not dispatched: arguments missing or null \
                             (truncated tool JSON)",
                            call.name
                        )
                    } else {
                        format!(
                            "tool {} not dispatched: malformed JSON arguments \
                             (truncated/corrupt): {shown}",
                            call.name
                        )
                    };
                    prepared.push(Prepared::Immediate {
                        call_idx,
                        content: serde_json::json!({ "error": text }),
                        is_error: true,
                        run_post: false,
                        mark_recovered: true,
                        nudged: false,
                        loop_count: 0,
                        paths_len: turn_touched_paths.len(),
                    });
                    continue;
                }
                paths_from_json_value(&call.arguments, &ctx.cwd, &mut turn_touched_paths);
                let paths_len = turn_touched_paths.len();
                // tool_search budget (T28 F2): count CONSECUTIVE
                // searches in call order (any non-search call resets;
                // varying queries do NOT — the identical-args loop
                // guard below cannot see a rotating-query search
                // loop). Over the budget the search is refused with
                // a result naming the tools earlier searches
                // activated; at TOOL_SEARCH_ABORT_AT the turn aborts
                // as a loop-guard stop with the budget abort text.
                // Refused searches are not dispatched (speculative
                // handles for them are aborted in Phase 2).
                if call.name == "tool_search" {
                    consecutive_tool_searches += 1;
                } else {
                    consecutive_tool_searches = 0;
                }
                if consecutive_tool_searches > TOOL_SEARCH_BUDGET {
                    let activated: Vec<String> = defs
                        .iter()
                        .filter(|d| !turn_initial_tool_names.contains(&d.name))
                        .map(|d| d.name.clone())
                        .collect();
                    if consecutive_tool_searches >= TOOL_SEARCH_ABORT_AT {
                        prepared.push(Prepared::Abort {
                            call_idx,
                            count: consecutive_tool_searches,
                            text: tool_search_budget_abort_text(
                                consecutive_tool_searches,
                                &activated,
                            ),
                        });
                        break;
                    }
                    prepared.push(Prepared::Immediate {
                        call_idx,
                        content: serde_json::json!({
                            "error": tool_search_budget_text(
                                consecutive_tool_searches,
                                &activated,
                            )
                        }),
                        is_error: true,
                        run_post: false,
                        mark_recovered: false,
                        nudged: true,
                        loop_count: consecutive_tool_searches,
                        paths_len,
                    });
                    continue;
                }
                let sig = (call.name.clone(), call.arguments.to_string());
                if last_call_sig.as_ref() == Some(&sig) {
                    repeats += 1;
                } else {
                    repeats = 0;
                    last_call_sig = Some(sig);
                }
                // Loop guard: count this (name, canonical-arguments
                // hash) across the WHOLE turn (interleaved repeats
                // count too, unlike the consecutive `repeats` above
                // which still feeds the security guardrails). From
                // the 3rd identical call the call is NOT dispatched:
                // the model gets a deterministic nudge as tool result
                // and can change approach. At the 5th identical call
                // the turn aborts honestly (`loop_guard_stopped`).
                // Nudged/aborted calls are not added to `tools_run`
                // (that list holds calls actually executed).
                let sig = tool_call_signature(&call.name, &call.arguments);
                // Interactive tools (capability `interactive`: browser
                // sessions, PTY shells, ...) observe mutable live state:
                // executing a *different* action (e.g. clicking the next
                // quiz answer) changes that state, so reset prior
                // interactive loop counts for other signatures while
                // still catching genuine back-to-back stuck repetitions
                // (finding A16: keyed on the capability, not the name).
                let call_caps = self
                    .tools
                    .capabilities(&call.name)
                    .unwrap_or_else(|| crate::guardrails::capabilities_for_name(&call.name, None));
                let is_interactive = call_caps.interactive;
                // A16 residual (CORE): interactive signatures are NOT
                // reset here. The old retain() deleted every OTHER
                // interactive signature's count, so alternating
                // A/B/A/B interactive calls never tripped the guard.
                // Whole-turn counting applies to interactive tools too
                // (with their raised thresholds below).
                let loop_count = {
                    let entry = loop_counts.entry(sig).or_insert(0);
                    *entry += 1;
                    *entry
                };
                // Interactive flows legitimately repeat identical actions across consecutive
                // state changes (e.g. clicking "Next" / flipping cards 4-5 times in a row), so allow a higher
                // consecutive threshold before nudging/aborting while still catching real infinite loops.
                let nudge_at = if is_interactive {
                    LOOP_GUARD_NUDGE_AT + 3
                } else {
                    LOOP_GUARD_NUDGE_AT
                };
                let abort_at = if is_interactive {
                    LOOP_GUARD_ABORT_AT + 5
                } else {
                    LOOP_GUARD_ABORT_AT
                };
                if loop_count >= abort_at {
                    prepared.push(Prepared::Abort {
                        call_idx,
                        count: loop_count,
                        text: loop_guard_abort_text(&call.name, loop_count),
                    });
                    break;
                }
                if loop_count >= nudge_at {
                    prepared.push(Prepared::Immediate {
                        call_idx,
                        content: serde_json::json!({
                            "error": loop_guard_nudge_text(&call.name, loop_count)
                        }),
                        is_error: true,
                        run_post: false,
                        mark_recovered: false,
                        nudged: true,
                        loop_count,
                        paths_len,
                    });
                    continue;
                }
                let def = defs.iter().find(|d| d.name == call.name).cloned();
                let def_for_hook = def.as_ref().map(|d| d.name.as_str());
                // Hook verdicts compose with guardrails: a hook Block wins
                // over everything; RequireApproval forces the human path.
                // Reuse the cached verdict when pre-dispatch already ran it.
                let hook_verdict = match pre_hook_verdicts.get_mut(call_idx).and_then(Option::take)
                {
                    Some(cached) => cached,
                    None => {
                        self.hooks
                            .pre_tool_use_blocking_cancellable(
                                call.clone(),
                                def_for_hook.map(str::to_owned),
                                ctx.session_id.clone(),
                                &cancel,
                            )
                            .await
                    }
                };
                let mut decision = match &def {
                    // decide_with_args (minimal guardrail-API wiring):
                    // mutating fs tools on .git/ or checkpoint paths
                    // need approval even when the definition is ungated.
                    Some(d) => self.cfg.guardrails.decide_with_args(
                        d,
                        Some(&call.arguments),
                        step,
                        repeats,
                    ),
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
                // Lethal-trifecta gate (deterministic, guardrails.rs):
                // private+untrusted mixed in this turn's context and an
                // egress tool is called => confirm (human path) or
                // block per PRIMECORTEX_TRIFECTA. Budget/hook denies
                // above already won; nothing here can loosen them.
                // Evaluated against the tentative provenance (see the
                // Phase-1 note above) so an earlier same-batch
                // untrusted result already counts, exactly as the
                // serial loop saw it.
                let mut trifecta_block_reason: Option<String> = None;
                if decision != GuardrailDecision::Deny {
                    match self.cfg.guardrails.trifecta_action_for_caps(
                        &tentative_provenance,
                        &call.name,
                        call_caps,
                    ) {
                        crate::guardrails::TrifectaAction::Allow => {}
                        crate::guardrails::TrifectaAction::Confirm
                            if decision == GuardrailDecision::Allow =>
                        {
                            decision = GuardrailDecision::NeedsApproval;
                        }
                        crate::guardrails::TrifectaAction::Block(reason) => {
                            trifecta_block_reason = Some(reason);
                            decision = GuardrailDecision::Deny;
                        }
                        crate::guardrails::TrifectaAction::Confirm => {}
                    }
                }
                // Tentative provenance note for LATER calls of this
                // batch (name+args only — see Phase-1 note above).
                if decision != GuardrailDecision::Deny {
                    tentative_provenance.note_tool_result_with_caps(
                        &call.name,
                        Some(&call.arguments),
                        &ctx.cwd,
                        call_caps,
                    );
                }
                if let Some(reason) = &hook_block_reason {
                    prepared.push(Prepared::Immediate {
                        call_idx,
                        content: primecortex_types::ToolOutput::error(format!(
                            "tool {} blocked by hook: {reason}",
                            call.name
                        ))
                        .content,
                        is_error: true,
                        run_post: true,
                        mark_recovered: true,
                        nudged: false,
                        loop_count: 0,
                        paths_len,
                    });
                    continue;
                }
                match decision {
                    GuardrailDecision::Deny => {
                        prepared.push(Prepared::Immediate {
                            call_idx,
                            content: primecortex_types::ToolOutput::error(
                                match &trifecta_block_reason {
                                    Some(reason) => format!(
                                        "tool {} blocked by lethal-trifecta policy: {reason}",
                                        call.name
                                    ),
                                    None => format!(
                                        "tool {} denied by guardrails (step budget or repeat limit)",
                                        call.name
                                    ),
                                },
                            )
                            .content,
                            is_error: true,
                            run_post: true,
                            mark_recovered: true,
                            nudged: false,
                            loop_count: 0,
                            paths_len,
                        });
                    }
                    // Parallel-eligible: the same capability test as
                    // speculative dispatch (CORE-4) — registry-resolved
                    // `idempotent_read && !egress && !interactive` plus
                    // a non-mutating, approval-free definition — composed
                    // decision Allow (no hook/trifecta approval or
                    // block), and not an agent-local paging tool
                    // (those mutate paged_state under a lock — the
                    // lock serialises them anyway, and their order
                    // vs. page rendering must stay exact). Interactive/
                    // stateful tools (PTY shells, clarify, browser
                    // sessions) therefore always run serially in batch
                    // order instead of racing via `join_all`.
                    GuardrailDecision::Allow
                        if def
                            .as_ref()
                            .is_some_and(|d| speculative_allowed(d, call_caps))
                            && !matches!(
                                call.name.as_str(),
                                "memory.page_in" | "memory.page_out"
                            ) =>
                    {
                        prepared.push(Prepared::Parallel {
                            call_idx,
                            paths_len,
                        });
                    }
                    other => {
                        prepared.push(Prepared::Serial {
                            call_idx,
                            decision: other,
                            mutates: def.as_ref().is_some_and(|d| d.mutates),
                            paths_len,
                        });
                    }
                }
            }

            // Phase 2: execute in ORIGINAL batch order. Parallel runs
            // overlap only their tool executions; every result,
            // hook, provenance note and `tools_run` entry lands in
            // batch order, so the transcript is identical to the
            // serial loop's (modulo wall-clock).
            let mut pidx = 0usize;
            while pidx < prepared.len() {
                let idx = pidx;
                // Cancel between items (e.g. fired by a synchronous
                // hook): close every not-yet-resulted call honestly,
                // as the old loop-top cancel check did. Immediate
                // items are exempt: Phase 1 already applied the
                // cancel-before-malformed order for them, and their
                // processing is synchronous (no await to race).
                if cancel.is_cancelled() && !matches!(prepared[idx], Prepared::Immediate { .. }) {
                    let from = prepared_call_idx(&prepared[idx]);
                    for remaining in &calls[from..] {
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
                    persist_error |= self.notify_sink(history, ctx, step);
                    return Ok(TurnOutcome {
                        text: all_text,
                        tools_run,
                        steps: step,
                        finished_cleanly: false,
                        usage: self.fold_subagent_usage(usage.usage()),
                        cancelled: true,
                        self_refine_rounds: 0,
                        quiet_stop: false,
                        loop_guard_stopped: false,
                        stall_aborted: false,
                        stall_would_nudge,
                        stall_would_abort,
                        budget_exhausted: false,
                        persist_error,
                        output_truncated: false,
                        degenerate_output: false,
                        runaway,
                    });
                }
                match &prepared[idx] {
                    Prepared::Immediate {
                        call_idx,
                        content,
                        is_error,
                        run_post,
                        mark_recovered,
                        nudged,
                        loop_count,
                        paths_len,
                    } => {
                        let call = &calls[*call_idx];
                        // Immediate calls were never dispatched by
                        // Phase 1; a speculative handle spawned during
                        // streaming must not run detached (its result
                        // is discarded) — abort it here.
                        if let Some(h) = speculative_handles
                            .get_mut(*call_idx)
                            .and_then(Option::take)
                        {
                            h.abort();
                        }
                        if *nudged && let Some(observer) = &self.observer {
                            observer.on_loop_guard(&call.name, *loop_count);
                        }
                        // Immediate calls never executed (tracker:
                        // errors still feed the stall streak); the
                        // mutates flag only matters for executed calls.
                        let call_mutates = defs
                            .iter()
                            .find(|d| d.name == call.name)
                            .is_some_and(|d| d.mutates);
                        self.finish_tool_result(
                            ctx,
                            call,
                            content.clone(),
                            *is_error,
                            false,
                            false,
                            *run_post,
                            *mark_recovered,
                            *nudged,
                            history,
                            &mut tools_run,
                            &mut turn_tool_error,
                            &mut recovered_tool_error,
                            &mut loop_guard_nudged,
                            &mut state_on_error_done,
                            &turn_touched_paths[..*paths_len],
                            &mut dynamic_context,
                            &mut injected_memory_ids,
                            &mut provenance,
                            call_mutates,
                            std::time::Duration::ZERO,
                            &mut stall_tracker,
                            &mut lesson_state,
                            &mut injection_plan,
                            &mut lesson_call_log,
                            &cancel,
                        )
                        .await;
                        if dynamic_context.len() > sent_annex_offset
                            && let Some(tool_msg_idx) = history.len().checked_sub(1)
                        {
                            mid_turn_annexes.push((
                                tool_msg_idx,
                                dynamic_context[sent_annex_offset..].to_owned(),
                            ));
                            sent_annex_offset = dynamic_context.len();
                        }
                        pidx += 1;
                    }
                    Prepared::Parallel { .. } => {
                        let mut run_end = idx + 1;
                        while run_end < prepared.len()
                            && matches!(prepared[run_end], Prepared::Parallel { .. })
                        {
                            run_end += 1;
                        }
                        let run = &prepared[idx..run_end];
                        // Bounded-parallel dispatch: reuse speculative handles
                        // spawned during `stream.next()` or launch `dispatch_observed`
                        // in chunks of at most MAX_PARALLEL_TOOL_CONCURRENCY.
                        let mut outputs: Vec<(
                            primecortex_types::ToolOutput,
                            bool,
                            std::time::Duration,
                        )> = Vec::with_capacity(run.len());
                        for chunk in run.chunks(MAX_PARALLEL_TOOL_CONCURRENCY) {
                            if cancel.is_cancelled() && !outputs.is_empty() {
                                for item in chunk {
                                    let cidx = prepared_call_idx(item);
                                    if let Some(h) =
                                        speculative_handles.get_mut(cidx).and_then(Option::take)
                                    {
                                        h.abort();
                                    }
                                    let name = calls[cidx].name.clone();
                                    outputs.push((
                                        primecortex_types::ToolOutput::error(format!(
                                            "tool {name} cancelled"
                                        )),
                                        false,
                                        std::time::Duration::ZERO,
                                    ));
                                }
                                continue;
                            }
                            let chunk_items: Vec<(usize, Option<SpeculativeHandle>)> = chunk
                                .iter()
                                .map(|item| {
                                    let cidx = prepared_call_idx(item);
                                    let handle =
                                        speculative_handles.get_mut(cidx).and_then(Option::take);
                                    (cidx, handle)
                                })
                                .collect();
                            let futs = chunk_items.into_iter().map(|(cidx, spec_handle)| {
                                let call_ref = &calls[cidx];
                                let cancel_cloned = cancel.clone();
                                async move {
                                    if let Some(handle) = spec_handle {
                                        match handle.await {
                                            Ok(res) => res,
                                            Err(_) => {
                                                self.dispatch_observed(
                                                    ctx,
                                                    call_ref,
                                                    &cancel_cloned,
                                                )
                                                .await
                                            }
                                        }
                                    } else {
                                        self.dispatch_observed(ctx, call_ref, &cancel_cloned).await
                                    }
                                }
                            });
                            for (output, latency) in futures::future::join_all(futs).await {
                                outputs.push((output, true, latency));
                            }
                        }
                        if cancel.is_cancelled() {
                            // Mid-run cancel: every dispatched call
                            // gets its (cancelled) result, later calls
                            // were never dispatched and get the same
                            // cancelled close; remaining batch calls
                            // are closed cancelled too. No result
                            // corpses, tools_run counts only entered
                            // dispatches.
                            for (item, (output, executed, _)) in run.iter().zip(outputs.iter()) {
                                let call = &calls[prepared_call_idx(item)];
                                if *executed {
                                    tools_run.push(call.name.clone());
                                }
                                history.push(Message {
                                    role: Role::Tool,
                                    content: vec![ContentPart::ToolResult {
                                        tool_call_id: call.id.clone(),
                                        name: call.name.clone(),
                                        content: output.content.clone(),
                                        is_error: output.is_error,
                                    }],
                                });
                            }
                            // `run` is non-empty here (outputs were
                            // zipped from it above); an empty run
                            // leaves `from` at 0 so every call is
                            // closed cancelled below instead of
                            // panicking.
                            let from = run.last().map_or(0, |item| prepared_call_idx(item) + 1);
                            for remaining in &calls[from..] {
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
                            persist_error |= self.notify_sink(history, ctx, step);
                            return Ok(TurnOutcome {
                                text: all_text,
                                tools_run,
                                steps: step,
                                finished_cleanly: false,
                                usage: self.fold_subagent_usage(usage.usage()),
                                cancelled: true,
                                self_refine_rounds: 0,
                                quiet_stop: false,
                                loop_guard_stopped: false,
                                stall_aborted: false,
                                stall_would_nudge,
                                stall_would_abort,
                                budget_exhausted: false,
                                persist_error,
                                output_truncated: false,
                                degenerate_output: false,
                                runaway,
                            });
                        }
                        for (item, (output, executed, tool_latency)) in run.iter().zip(outputs) {
                            let (call_idx, paths_len) = match item {
                                Prepared::Parallel {
                                    call_idx,
                                    paths_len,
                                } => (*call_idx, *paths_len),
                                _ => unreachable!("run contains only Parallel items"),
                            };
                            let call = &calls[call_idx];
                            self.finish_tool_result(
                                ctx,
                                call,
                                output.content,
                                output.is_error,
                                executed,
                                true,
                                true,
                                true,
                                false,
                                history,
                                &mut tools_run,
                                &mut turn_tool_error,
                                &mut recovered_tool_error,
                                &mut loop_guard_nudged,
                                &mut state_on_error_done,
                                &turn_touched_paths[..paths_len],
                                &mut dynamic_context,
                                &mut injected_memory_ids,
                                &mut provenance,
                                false,
                                tool_latency,
                                &mut stall_tracker,
                                &mut lesson_state,
                                &mut injection_plan,
                                &mut lesson_call_log,
                                &cancel,
                            )
                            .await;
                            if dynamic_context.len() > sent_annex_offset
                                && let Some(tool_msg_idx) = history.len().checked_sub(1)
                            {
                                mid_turn_annexes.push((
                                    tool_msg_idx,
                                    dynamic_context[sent_annex_offset..].to_owned(),
                                ));
                                sent_annex_offset = dynamic_context.len();
                            }
                        }
                        pidx = run_end;
                    }
                    Prepared::Serial {
                        call_idx,
                        decision,
                        mutates,
                        paths_len,
                    } => {
                        let call_idx = *call_idx;
                        let paths_len = *paths_len;
                        let call = &calls[call_idx];
                        // `executed` = the registry/page dispatch function was
                        // actually entered (ledger-blocked, denied, blocked,
                        // unapproved and nudged calls are NOT executed and
                        // must not land in `tools_run` / quiet-stop logic).
                        let mut dispatched = false;
                        let mut executed = false;
                        let mut tool_latency = std::time::Duration::ZERO;
                        // Fail-closed checkpoint gate (item 3): the
                        // CORE-12: the checkpoint snapshot runs only
                        // on paths that actually dispatch, AFTER
                        // approval resolves — never for denied calls
                        // (which used to snapshot up to 64 MB, then
                        // throw the copy away). `Err` blocks the
                        // mutating call outright (its error becomes
                        // the tool result; nothing is dispatched);
                        // the snapshot still precedes the mutation.
                        let output = {
                            match decision {
                                GuardrailDecision::Allow => {
                                    match self
                                        .snapshot_before_dispatch(ctx, call, *mutates, &cancel)
                                        .await
                                    {
                                        Err(message) => {
                                            primecortex_types::ToolOutput::error(message)
                                        }
                                        _ => {
                                            let (out, ran, latency) = self
                                                .dispatch_with_ledger(
                                                    ctx,
                                                    call,
                                                    &cancel,
                                                    *mutates,
                                                    ledger_turn_index,
                                                    &mut ledger_call_index,
                                                )
                                                .await;
                                            dispatched = ran;
                                            executed = ran;
                                            tool_latency = latency;
                                            out
                                        }
                                    }
                                }
                                GuardrailDecision::NeedsApproval => {
                                    // Headless denial cache (T25 item
                                    // 2): a tool already denied this
                                    // turn because no approver could
                                    // ask replays the same text
                                    // without asking again.
                                    let already_headless_denied =
                                        headless_denied_tools.contains(&call.name);
                                    let approved = if already_headless_denied {
                                        false
                                    } else {
                                        self.ask_approval(ctx, call, &cancel).await
                                    };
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
                                        persist_error |= self.notify_sink(history, ctx, step);
                                        return Ok(TurnOutcome {
                                            text: all_text,
                                            tools_run,
                                            steps: step,
                                            finished_cleanly: false,
                                            usage: self.fold_subagent_usage(usage.usage()),
                                            cancelled: true,
                                            self_refine_rounds: 0,
                                            quiet_stop: false,
                                            loop_guard_stopped: false,
                                            stall_aborted: false,
                                            stall_would_nudge,
                                            stall_would_abort,
                                            budget_exhausted: false,
                                            persist_error,
                                            output_truncated: false,
                                            degenerate_output: false,
                                            runaway,
                                        });
                                    }
                                    if approved {
                                        // CORE-12: snapshot only now
                                        // that approval granted, still
                                        // before the mutation dispatches.
                                        match self
                                            .snapshot_before_dispatch(ctx, call, *mutates, &cancel)
                                            .await
                                        {
                                            Err(message) => {
                                                primecortex_types::ToolOutput::error(message)
                                            }
                                            _ => {
                                                let (out, ran, latency) = self
                                                    .dispatch_with_ledger(
                                                        ctx,
                                                        call,
                                                        &cancel,
                                                        *mutates,
                                                        ledger_turn_index,
                                                        &mut ledger_call_index,
                                                    )
                                                    .await;
                                                dispatched = ran;
                                                executed = ran;
                                                tool_latency = latency;
                                                out
                                            }
                                        }
                                    } else if already_headless_denied || !self.approvals_can_ask() {
                                        headless_denied_tools.insert(call.name.clone());
                                        primecortex_types::ToolOutput::error(
                                            super::approval::HEADLESS_APPROVAL_DENIAL_TEXT,
                                        )
                                    } else {
                                        primecortex_types::ToolOutput::error(format!(
                                            "tool {} was not approved by the user",
                                            call.name
                                        ))
                                    }
                                }
                                // Unreachable by construction (Deny is
                                // classified Immediate in Phase 1); kept
                                // as the old denied output, never executed.
                                GuardrailDecision::Deny => {
                                    primecortex_types::ToolOutput::error(format!(
                                        "tool {} denied by guardrails (step budget or repeat limit)",
                                        call.name
                                    ))
                                }
                            }
                        };
                        if cancel.is_cancelled() {
                            // Dispatch was cut short mid-tool: the output above is
                            // the synthetic cancelled error from dispatch_observed
                            // (or an approval race); record it and stop the turn.
                            // Only a call whose dispatch was actually entered
                            // counts as executed.
                            if executed {
                                tools_run.push(call.name.clone());
                            }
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
                            for remaining in &calls[call_idx + 1..] {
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
                            persist_error |= self.notify_sink(history, ctx, step);
                            return Ok(TurnOutcome {
                                text: all_text,
                                tools_run,
                                steps: step,
                                finished_cleanly: false,
                                usage: self.fold_subagent_usage(usage.usage()),
                                cancelled: true,
                                self_refine_rounds: 0,
                                quiet_stop: false,
                                loop_guard_stopped: false,
                                stall_aborted: false,
                                stall_would_nudge,
                                stall_would_abort,
                                budget_exhausted: false,
                                persist_error,
                                output_truncated: false,
                                degenerate_output: false,
                                runaway,
                            });
                        }
                        self.finish_tool_result(
                            ctx,
                            call,
                            output.content,
                            output.is_error,
                            executed,
                            dispatched,
                            true,
                            true,
                            false,
                            history,
                            &mut tools_run,
                            &mut turn_tool_error,
                            &mut recovered_tool_error,
                            &mut loop_guard_nudged,
                            &mut state_on_error_done,
                            &turn_touched_paths[..paths_len],
                            &mut dynamic_context,
                            &mut injected_memory_ids,
                            &mut provenance,
                            *mutates,
                            tool_latency,
                            &mut stall_tracker,
                            &mut lesson_state,
                            &mut injection_plan,
                            &mut lesson_call_log,
                            &cancel,
                        )
                        .await;
                        if dynamic_context.len() > sent_annex_offset
                            && let Some(tool_msg_idx) = history.len().checked_sub(1)
                        {
                            mid_turn_annexes.push((
                                tool_msg_idx,
                                dynamic_context[sent_annex_offset..].to_owned(),
                            ));
                            sent_annex_offset = dynamic_context.len();
                        }
                        pidx += 1;
                    }
                    Prepared::Abort {
                        call_idx,
                        count,
                        text,
                    } => {
                        for h in speculative_handles.into_iter().flatten() {
                            h.abort();
                        }
                        let call = &calls[*call_idx];
                        if let Some(observer) = &self.observer {
                            observer.on_loop_guard(&call.name, *count);
                        }
                        let abort_text = text.clone();
                        for remaining in &calls[*call_idx..] {
                            history.push(Message {
                                role: Role::Tool,
                                content: vec![ContentPart::ToolResult {
                                    tool_call_id: remaining.id.clone(),
                                    name: remaining.name.clone(),
                                    content: serde_json::json!({ "error": abort_text.clone() }),
                                    is_error: true,
                                }],
                            });
                        }
                        if !all_text.is_empty() && !all_text.ends_with('\n') {
                            all_text.push('\n');
                        }
                        all_text.push_str(&abort_text);
                        persist_error |= self.notify_sink(history, ctx, step + 1);
                        self.reflect_after_turn(
                            history,
                            ctx,
                            crate::reflect::TurnSignal {
                                finished_cleanly: false,
                                cancelled: false,
                                steps_exhausted: false,
                                tool_errors: true,
                                tools_executed: tools_run.len(),
                                loop_guard_stopped: true,
                                quiet_stop: false,
                                explicit_outcome: self.cfg.explicit_outcome_signal,
                                user_correction,
                                steps: step + 1,
                                loop_guard_nudged,
                                recovered_tool_error,
                                task_p50_steps: None,
                                verification: self.turn_verification(history),
                            },
                            &injected_memory_ids,
                            &active_playbook_ids,
                            &lesson_state.rendered,
                            &lesson_call_log,
                        )
                        .await;
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step + 1,
                            finished_cleanly: false,
                            usage: self.fold_subagent_usage(usage.usage()),
                            cancelled: false,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: true,
                            stall_aborted: false,
                            stall_would_nudge,
                            stall_would_abort,
                            budget_exhausted: false,
                            persist_error,
                            output_truncated: false,
                            degenerate_output: false,
                            runaway,
                        });
                    }
                    Prepared::CancelFrom { call_idx } => {
                        // Phase 1 observed the cancel here. Items
                        // before it were already processed above in
                        // order; close this call and the rest.
                        // (The loop-top cancel check normally fires
                        // first; this arm keeps the classification
                        // total.)
                        for remaining in &calls[*call_idx..] {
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
                        persist_error |= self.notify_sink(history, ctx, step);
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step,
                            finished_cleanly: false,
                            usage: self.fold_subagent_usage(usage.usage()),
                            cancelled: true,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: false,
                            stall_aborted: false,
                            stall_would_nudge,
                            stall_would_abort,
                            budget_exhausted: false,
                            persist_error,
                            output_truncated: false,
                            degenerate_output: false,
                            runaway,
                        });
                    }
                }
            }
            // Stall detection (Masterplan 2.6): judge this step's
            // progress AFTER the unchanged identical-call loop guard
            // already had its say in Phase 1. First stall = ONE
            // replan nudge appended to the step's last tool result
            // (no fake tool message, no silent spin); a second stall
            // trigger without intervening progress aborts honestly.
            // Cancel/abort paths above return before this point, so
            // cancellation semantics are untouched.
            match stall_tracker.finish_step() {
                StallVerdict::Progress | StallVerdict::Continue => {}
                StallVerdict::Nudge { reason, error } => {
                    if self.stall_shadow {
                        // Shadow (Opus Runde 3): record the
                        // would-nudge fact only — no hint text, the
                        // model never sees a nudge that proof runs
                        // must not contain.
                        stall_would_nudge = true;
                        if let Some(observer) = &self.observer {
                            observer.on_stall_shadow(reason, false);
                        }
                    } else {
                        if let Some(observer) = &self.observer {
                            observer.on_stall_detected(reason, false);
                        }
                        append_tool_result_hint(
                            history,
                            &stall_nudge_text(reason, error.as_deref()),
                        );
                    }
                }
                StallVerdict::Abort { reason, error } => {
                    if self.stall_shadow {
                        // Shadow: record the would-abort fact and
                        // let the turn run on (a verified success
                        // after this point is a measured false
                        // abort). The tracker keeps its nudged
                        // state, so further no-progress steps keep
                        // reporting would-abort facts until progress
                        // resets the episode.
                        stall_would_abort = true;
                        if let Some(observer) = &self.observer {
                            observer.on_stall_shadow(reason, true);
                        }
                    } else {
                        if let Some(observer) = &self.observer {
                            observer.on_stall_detected(reason, true);
                        }
                        let abort_text = stall_abort_text(reason, error.as_deref());
                        append_tool_result_hint(history, &abort_text);
                        if !all_text.is_empty() && !all_text.ends_with('\n') {
                            all_text.push('\n');
                        }
                        all_text.push_str(&abort_text);
                        persist_error |= self.notify_sink(history, ctx, step + 1);
                        // NOTE: `TurnSignal` (reflect.rs, outside this
                        // change's file scope) has no stall flag yet;
                        // `finished_cleanly: false` + tool errors already
                        // classify the episode as failure there, and the
                        // stall label lives on the outcome itself.
                        self.reflect_after_turn(
                            history,
                            ctx,
                            crate::reflect::TurnSignal {
                                finished_cleanly: false,
                                cancelled: false,
                                steps_exhausted: false,
                                tool_errors: true,
                                tools_executed: tools_run.len(),
                                loop_guard_stopped: false,
                                quiet_stop: false,
                                explicit_outcome: self.cfg.explicit_outcome_signal,
                                user_correction,
                                steps: step + 1,
                                loop_guard_nudged,
                                recovered_tool_error,
                                task_p50_steps: None,
                                verification: self.turn_verification(history),
                            },
                            &injected_memory_ids,
                            &active_playbook_ids,
                            &lesson_state.rendered,
                            &lesson_call_log,
                        )
                        .await;
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step + 1,
                            finished_cleanly: false,
                            usage: self.fold_subagent_usage(usage.usage()),
                            cancelled: false,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: false,
                            stall_aborted: true,
                            stall_would_nudge,
                            stall_would_abort,
                            budget_exhausted: false,
                            persist_error,
                            output_truncated: false,
                            degenerate_output: false,
                            runaway,
                        });
                    }
                }
            }
        }

        let steps = self.cfg.guardrails.max_steps;
        persist_error |= self.notify_sink(history, ctx, steps);
        if !cancel.is_cancelled() {
            self.reflect_after_turn(
                history,
                ctx,
                crate::reflect::TurnSignal {
                    finished_cleanly: false,
                    cancelled: cancel.is_cancelled(),
                    steps_exhausted: true,
                    tool_errors: turn_tool_error,
                    tools_executed: tools_run.len(),
                    loop_guard_stopped: false,
                    quiet_stop: false,
                    explicit_outcome: self.cfg.explicit_outcome_signal,
                    user_correction,
                    steps,
                    loop_guard_nudged,
                    recovered_tool_error,
                    task_p50_steps: None,
                    verification: self.turn_verification(history),
                },
                &injected_memory_ids,
                &active_playbook_ids,
                &lesson_state.rendered,
                &lesson_call_log,
            )
            .await;
        }
        Ok(TurnOutcome {
            text: all_text,
            tools_run,
            steps,
            finished_cleanly: false,
            usage: self.fold_subagent_usage(usage.usage()),
            cancelled: cancel.is_cancelled(),
            self_refine_rounds: 0,
            quiet_stop: false,
            loop_guard_stopped: false,
            stall_aborted: false,
            stall_would_nudge,
            stall_would_abort,
            budget_exhausted: false,
            persist_error,
            output_truncated: false,
            degenerate_output: false,
            runaway,
        })
    }
}

/// Build the per-step request messages (spec T7B item 8): clone the
/// (possibly paged) history ONCE, then apply the transient request
/// decorations — turn-start dynamic context onto the user message,
/// mid-turn annexes onto their tool messages, and latest-screenshot
/// vision promotion — to that copy only. The durable `history` is
/// never mutated here. Called per provider attempt; the common
/// (first-attempt) path moves the result straight into the request
/// instead of cloning it again.
fn build_request_messages(
    history: &[Message],
    paged: Option<&Vec<Message>>,
    dynamic: &str,
    turn_user_text: &str,
    mid_turn_annexes: &[(usize, String)],
) -> Vec<Message> {
    let mut messages = match paged {
        Some(paged) => paged.clone(),
        None => history.to_vec(),
    };
    inject_dynamic_context(&mut messages, dynamic, turn_user_text);
    inject_mid_turn_annexes(&mut messages, mid_turn_annexes, paged.is_some());
    promote_latest_tool_vision_to_media(&mut messages);
    messages
}
