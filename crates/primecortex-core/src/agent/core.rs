//! [`Agent`] construction: struct definition and builder methods.

use primecortex_provider::{CompletionRequest, Provider, Usage};
use primecortex_tools::{ToolRegistry, profiled_registry};
use tokio_util::sync::CancellationToken;

use std::sync::Arc;

use super::*;

/// The PrimeCortex agent loop.
pub struct Agent {
    pub(super) provider: Arc<dyn Provider>,
    /// Prompt-cache keepalive opt-in (Masterplan 1.3): default from
    /// `PRIMECORTEX_CACHE_KEEPALIVE=1` at construction, overridable
    /// via [`Agent::with_cache_keepalive`] (the test/host seam).
    pub(super) cache_keepalive_enabled: bool,
    /// Elapsed-since-last-provider-touch threshold for the keepalive
    /// (default [`CACHE_KEEPALIVE_THRESHOLD`], 4 min < 5-min TTL).
    pub(super) cache_keepalive_threshold: std::time::Duration,
    /// Stall-detection shadow mode (Opus Runde 3): default from
    /// `PRIMECORTEX_STALL_MODE=shadow` at construction, overridable
    /// via [`Agent::with_stall_shadow`] (the test/host seam). In
    /// shadow mode stall triggers are only reported
    /// ([`TurnObserver::on_stall_shadow`] + outcome fields), never
    /// acted on.
    pub(super) stall_shadow: bool,
    /// MemGPT paging state for the in-flight turn (page_in/out tools).
    pub(super) paged_state: std::sync::Mutex<Option<crate::paging::PagedHistory>>,
    /// Completed (non-cancelled) turns since the last profile
    /// extraction — Hermes-style nudge counter.
    pub(super) profile_turn_counter: Arc<std::sync::Mutex<usize>>,
    pub(super) tools: Arc<ToolRegistry>,
    pub(super) approver: Option<Approver>,
    pub(super) async_approver: Option<SharedAsyncApprover>,
    pub(super) observer: Option<SharedTurnObserver>,
    pub(super) sink: Option<Arc<dyn SessionSink>>,
    pub(super) hooks: HookNotifier,
    pub(super) compactor: Option<Arc<Compactor>>,
    pub(super) steer_queue: Option<Arc<std::sync::Mutex<std::collections::VecDeque<String>>>>,
    /// Live cancel token of the in-flight turn (finding A5):
    /// published by `run_turn_cancellable_with_media` at turn start,
    /// read by `subagent.delegate` at spawn time so parent cancel
    /// reaches background children of this turn.
    pub(super) turn_cancel_cell: Arc<std::sync::Mutex<CancellationToken>>,
    /// Accumulated usage of finished subagent children (finding
    /// A5): `subagent.delegate` adds into it during dispatch and
    /// every `TurnOutcome` drains it once (see
    /// `Agent::fold_subagent_usage`).
    pub(super) subagent_usage_sink: Arc<std::sync::Mutex<primecortex_provider::Usage>>,
    pub(super) cfg: AgentConfig,
    /// Cumulative provider-reported usage across every turn of this
    /// agent instance (the session-budget ledger, spec T7B item 2).
    /// Folded in after every model call via
    /// [`Agent::record_turn_usage`]; poisoned lock recovers the
    /// inner value (counts are monotonic, state stays consistent).
    pub(super) session_usage: std::sync::Mutex<Usage>,
    /// Per-session context-file cache (spec T7B item 7): keyed by
    /// `(session_id, cwd)`, loaded once via `spawn_blocking` and
    /// served frozen until [`Agent::reload_context_files`] or a new
    /// session id. Poisoned lock recovers the inner map (a cache
    /// miss only costs a reload, state stays consistent).
    pub(super) context_cache: std::sync::Mutex<
        std::collections::HashMap<(String, String), crate::context::CachedSessionContext>,
    >,
    /// Insertion order of `context_cache` keys (CORE-17): the cache
    /// is capped at [`MAX_CONTEXT_CACHE_ENTRIES`] with oldest-first
    /// eviction, so a long-lived agent reused across thousands of
    /// sessions cannot retain context text forever.
    pub(super) context_cache_order: std::sync::Mutex<std::collections::VecDeque<(String, String)>>,
    /// Sessions whose `session_start` hook already fired (CORE-5):
    /// configured `session_start` hooks run ONCE per session, not on
    /// every turn. Bounded by clearing when it grows past a cap.
    pub(super) session_start_seen: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Optional `@url:` fetcher for `@`-reference expansion in
    /// turns (CORE-18): surfaces that wire the SSRF-guarded
    /// `web.fetch`-backed fetcher get working `@url:` expansion in
    /// every turn, not only in `run`.
    pub(super) url_fetcher: Option<Arc<dyn crate::context::UrlFetcher>>,
}

/// Max entries retained in the per-session context-file cache
/// (CORE-17); oldest entries evict first.
pub(super) const MAX_CONTEXT_CACHE_ENTRIES: usize = 64;
/// Cap for the `session_start`-seen set (CORE-5); cleared wholesale
/// past this size (a re-fire costs one hook run, never correctness).
pub(super) const MAX_SESSION_START_SEEN: usize = 4096;

impl Agent {
    /// Build an agent from provider + registry (approver optional).
    ///
    /// When `cfg.profile` is not [`HarnessProfile::Rich`], the
    /// registry is filtered through
    /// [`primecortex_tools::profiled_registry`] here — the single
    /// construction funnel — so the offered toolset always matches
    /// the configured profile regardless of which registry the
    /// caller built (built-ins, built-ins+MCP, ACP host-fs wrappers).
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, tools: Arc<ToolRegistry>, cfg: AgentConfig) -> Self {
        let tools = if cfg.profile == HarnessProfile::Rich {
            tools
        } else {
            Arc::new(profiled_registry(&tools, cfg.profile))
        };
        Self {
            provider,
            cache_keepalive_enabled: cache_keepalive_enabled_from_env(),
            cache_keepalive_threshold: CACHE_KEEPALIVE_THRESHOLD,
            stall_shadow: StallMode::from_env().is_shadow(),
            paged_state: std::sync::Mutex::new(None),
            profile_turn_counter: Arc::new(std::sync::Mutex::new(0)),
            tools,
            approver: None,
            async_approver: None,
            observer: None,
            sink: None,
            hooks: HookNotifier::noop(),
            compactor: None,
            steer_queue: None,
            turn_cancel_cell: Arc::new(std::sync::Mutex::new(CancellationToken::new())),
            subagent_usage_sink: Arc::new(std::sync::Mutex::new(
                primecortex_provider::Usage::default(),
            )),
            cfg,
            session_usage: std::sync::Mutex::new(Usage::default()),
            context_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            context_cache_order: std::sync::Mutex::new(std::collections::VecDeque::new()),
            session_start_seen: std::sync::Mutex::new(std::collections::HashSet::new()),
            url_fetcher: None,
        }
    }

    /// Offer these tools from the first request on, although the Smart
    /// profile holds them back behind `tool_search`.
    #[must_use]
    pub fn with_visible_tools(self, names: &[&str]) -> Self {
        let search = self.tools.get("tool_search");
        if let Some(store) = search.and_then(|t| t.deferred_store()) {
            let _ = store.activate_names(names);
        }
        self
    }

    /// Attach the `@url:` fetcher used by `@`-reference expansion in
    /// every turn (CORE-18). Without one, `@url:` references expand
    /// to an honest unresolved marker.
    #[must_use]
    pub fn with_url_fetcher(mut self, fetcher: Arc<dyn crate::context::UrlFetcher>) -> Self {
        self.url_fetcher = Some(fetcher);
        self
    }

    /// Fire the `session_start` hook once per session (CORE-5), on a
    /// blocking thread raced with nothing (observational event):
    /// later turns of the same session skip it entirely, so
    /// side-effecting session hooks do not repeat per user message.
    pub(super) async fn session_start_once(&self, session_id: &str) {
        let first = {
            let mut seen = match self.session_start_seen.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if seen.contains(session_id) {
                false
            } else {
                if seen.len() >= MAX_SESSION_START_SEEN {
                    seen.clear();
                }
                seen.insert(session_id.to_owned());
                true
            }
        };
        if first {
            self.hooks
                .session_start_blocking(session_id.to_owned())
                .await;
        }
    }

    /// The harness profile this agent was built with (the toolset
    /// actually offered is the filtered registry, see [`Agent::new`]).
    #[must_use]
    pub fn profile(&self) -> HarnessProfile {
        self.cfg.profile
    }

    /// Canonical config hash of THIS agent as wired (Opus Runde 3):
    /// offered (profile-filtered) toolset names, the cfg fields
    /// (mode, budgets, frozen p50), the actual keepalive bit, the
    /// verify-filter env bit, and the lesson-store snapshot hash
    /// taken NOW (no store attached / unreadable → the empty-store
    /// hash). `run_turn_cancellable` stamps this once per turn into
    /// every step's [`ModelStepFacts::config_hash`]; hosts may call
    /// it directly to assert/dedupe configurations before running.
    #[must_use]
    pub fn config_hash(&self) -> String {
        let store_snapshot_hash = self
            .cfg
            .lesson_store_snapshot_hash()
            .unwrap_or_else(|| primecortex_memory::lessons::lesson_store_snapshot_hash(&[]));
        let tool_names: Vec<String> = self
            .tools
            .definitions()
            .iter()
            .map(|d| d.name.clone())
            .collect();
        self.cfg.config_hash_for(
            &tool_names,
            &store_snapshot_hash,
            self.cache_keepalive_enabled,
            verify_filter_enabled_from_env(),
        )
    }

    /// Cumulative provider-reported usage across all turns run by
    /// this agent instance (the session-budget ledger).
    #[must_use]
    pub fn session_usage(&self) -> Usage {
        match self.session_usage.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Fold the not-yet-folded delta of one turn's usage into the
    /// session ledger and report whether a configured budget is now
    /// exceeded. `folded` is the caller's snapshot of what previous
    /// folds already accounted for (turn usage is monotonic within
    /// a turn, so per-field saturating deltas are exact). Called
    /// after every model call, including Self-Refine sub-calls.
    pub(super) fn record_turn_usage(&self, turn: &Usage, folded: &mut Usage) -> bool {
        // CORE-11: always fold into the session ledger, even with no
        // budget configured — `session_usage()` must reflect real
        // consumption (it used to stay 0 with no cap set, which also
        // hid subagent spend from any later cap check).
        let delta = Usage {
            prompt_tokens: turn.prompt_tokens.saturating_sub(folded.prompt_tokens),
            completion_tokens: turn
                .completion_tokens
                .saturating_sub(folded.completion_tokens),
            turns_reported: turn.turns_reported.saturating_sub(folded.turns_reported),
            cache_read_input_tokens: turn
                .cache_read_input_tokens
                .saturating_sub(folded.cache_read_input_tokens),
            cache_creation_input_tokens: turn
                .cache_creation_input_tokens
                .saturating_sub(folded.cache_creation_input_tokens),
            cache_turns_reported: turn
                .cache_turns_reported
                .saturating_sub(folded.cache_turns_reported),
            reasoning_tokens: turn
                .reasoning_tokens
                .saturating_sub(folded.reasoning_tokens),
            reasoning_turns_reported: turn
                .reasoning_turns_reported
                .saturating_sub(folded.reasoning_turns_reported),
        };
        *folded = *turn;
        {
            let mut guard = match self.session_usage.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.prompt_tokens = guard.prompt_tokens.saturating_add(delta.prompt_tokens);
            guard.completion_tokens = guard
                .completion_tokens
                .saturating_add(delta.completion_tokens);
            guard.turns_reported = guard.turns_reported.saturating_add(delta.turns_reported);
            guard.cache_read_input_tokens = guard
                .cache_read_input_tokens
                .saturating_add(delta.cache_read_input_tokens);
            guard.cache_creation_input_tokens = guard
                .cache_creation_input_tokens
                .saturating_add(delta.cache_creation_input_tokens);
            guard.cache_turns_reported = guard
                .cache_turns_reported
                .saturating_add(delta.cache_turns_reported);
            guard.reasoning_tokens = guard
                .reasoning_tokens
                .saturating_add(delta.reasoning_tokens);
            guard.reasoning_turns_reported = guard
                .reasoning_turns_reported
                .saturating_add(delta.reasoning_turns_reported);
        }
        self.cfg
            .budget
            .exceeded(turn.total(), self.session_usage().total())
    }

    /// Session context files for `(session_id, cwd)`, loaded once
    /// per session and served frozen afterwards (spec T7B item 7):
    /// the first turn of a session reads the files via
    /// `spawn_blocking`; later turns return the cached copy without
    /// touching disk, so a mid-session edit cannot bust the stable
    /// system prompt. A new session id (or `cwd`) misses and loads
    /// fresh. A `spawn_blocking` failure degrades to an empty
    /// context (files are conventions, not requirements) and is
    /// logged — never cached, so the next turn retries the load.
    pub(super) async fn session_context(
        &self,
        session_id: &str,
        cwd: &str,
    ) -> crate::context::SessionContext {
        let key = (session_id.to_owned(), cwd.to_owned());
        {
            let guard = match self.context_cache.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(cached) = guard.get(&key) {
                return cached.context.clone();
            }
        }
        let cwd_owned = cwd.to_owned();
        let loaded = tokio::task::spawn_blocking(move || {
            crate::context::CachedSessionContext::load(&cwd_owned)
        })
        .await;
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(e) => {
                eprintln!(
                    "primecortex: context file load failed for {cwd} (continuing without): {e}"
                );
                return crate::context::SessionContext::default();
            }
        };
        let context = loaded.context.clone();
        let mut guard = match self.context_cache.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        // CORE-17: bounded cache — evict oldest entries (insertion
        // order) past the cap so a long-lived agent reused across
        // many sessions does not retain context text forever.
        if !guard.contains_key(&key) {
            let mut order = match self.context_cache_order.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            while guard.len() >= MAX_CONTEXT_CACHE_ENTRIES {
                let Some(oldest) = order.pop_front() else {
                    break;
                };
                guard.remove(&oldest);
            }
            order.push_back(key.clone());
        }
        guard.insert(key, loaded);
        context
    }

    /// Drop every cached session context (the session-level
    /// `/reload` seam, spec T7B item 7): the next turn of each
    /// session re-reads its context files from disk.
    pub fn reload_context_files(&self) {
        let mut guard = match self.context_cache.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clear();
        drop(guard);
        let mut order = match self.context_cache_order.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        order.clear();
    }

    /// Attach a persistence sink, called after every turn.
    #[must_use]
    pub fn with_steer_queue(
        mut self,
        queue: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    ) -> Self {
        self.steer_queue = Some(queue);
        self
    }

    /// Enable native recursive parallel & background subagent delegation
    /// (`subagent.delegate` + `subagent.manage`, default depth 3) using a fresh manager.
    #[must_use]
    pub fn with_subagents(self) -> Self {
        self.with_subagent_manager(
            crate::subagent::SubagentManager::new(),
            crate::subagent::DEFAULT_SUBAGENT_MAX_DEPTH,
        )
    }

    /// Enable native recursive subagents backed by a shared [`crate::subagent::SubagentManager`]
    /// so external surfaces (TUI, Web UI, API) can observe, steer, continue, and stop subtrees live.
    ///
    /// Trust wiring (finding A5): children inherit this agent's
    /// approvers (sync + async; none set = children fail closed on
    /// gated tools exactly like this agent does), the in-flight
    /// turn's cancel token (via [`Agent::turn_cancel_cell`], read at
    /// spawn time), and an accumulator whose drained usage folds
    /// into this agent's `TurnOutcome.usage`.
    #[must_use]
    pub fn with_subagent_manager(
        mut self,
        manager: Arc<crate::subagent::SubagentManager>,
        max_depth: u8,
    ) -> Self {
        self.tools = crate::subagent::attach_subagent_tools_ex(
            &self.tools,
            Arc::clone(&self.provider),
            self.cfg.clone(),
            manager,
            None,
            0,
            max_depth,
            false,
            crate::subagent::CancelSource::Cell(Arc::clone(&self.turn_cancel_cell)),
            crate::subagent::SubagentApprovers {
                sync: self.approver.clone(),
                async_: self.async_approver.clone(),
            },
            Some(Arc::clone(&self.subagent_usage_sink)),
        );
        self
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

    /// Attach the Code Mode [`primecortex_tools::CallGate`] (finding
    /// A3): replaces `codemode.execute` in this agent's registry with
    /// a gated instance whose inner calls run through this agent's
    /// real pipeline (rules + guardrails + trifecta + `pre_tool_use`
    /// hooks + approval through this agent's approvers, fail-closed
    /// without one — see `agent::gate`). No-op when the registry has
    /// no `codemode.execute` (minimal/bash-only profiles filter it
    /// out). Deferred (Smart-profile) wrapping is preserved: a
    /// hidden deferred `codemode.execute` stays hidden until
    /// `tool_search` activates it, then runs gated.
    ///
    /// `session_id` stamps hook payloads and async-approver asks for
    /// inner calls; hosts building one agent per session pass that
    /// session's id (the CLI central builder does).
    #[must_use]
    pub fn with_codemode_gate(mut self, session_id: impl Into<String>) -> Self {
        let Some(existing) = self.tools.get("codemode.execute") else {
            return self;
        };
        let was_deferred = existing.is_deferred_proxy();
        let defer_store = if was_deferred {
            self.tools
                .get("tool_search")
                .and_then(|t| t.deferred_store())
        } else {
            None
        };
        // Snapshot BEFORE replacing: inner calls resolve through the
        // pre-gate registry (inner `codemode.execute` recursion is
        // refused by name in the tools crate regardless).
        let snapshot = Arc::clone(&self.tools);
        let gate: Arc<dyn primecortex_tools::CallGate> =
            Arc::new(crate::agent::gate::AgentCallGate::new(&self, session_id));
        let gated: Arc<dyn primecortex_tools::Tool> =
            Arc::new(primecortex_tools::CodeModeExecuteTool::new(snapshot).with_gate(gate));
        let gated = match defer_store {
            Some(store) => Arc::new(primecortex_tools::DeferredBuiltinTool::new(gated, store))
                as Arc<dyn primecortex_tools::Tool>,
            None => gated,
        };
        let mut next = (*self.tools).clone();
        next.register_replacing("codemode.execute", gated);
        self.tools = Arc::new(next);
        self
    }

    /// Pre-grant an object-bound approval for exactly one proposed call
    /// (`sha256(tool + canonical args)`, single-use, 120s TTL): the loop
    /// consumes it at dispatch time without asking again. Any change to
    /// the arguments produces a different key and therefore a fresh
    /// approval request. Returns the binding key.
    pub fn grant_bound_approval(&self, tool: &str, arguments: &serde_json::Value) -> String {
        self.cfg.guardrails.approvals.grant_now(tool, arguments)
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

    /// Compactor to use for this step, with side-call routing applied
    /// (Masterplan 2.3): when [`AgentConfig::side_provider`] is set
    /// and a Compactor is attached, summarization runs through a
    /// Compactor over just the side provider (same compaction config
    /// — budget, keep-recent, summary cap — as the attached service).
    /// Without a side provider this is the attached Compactor
    /// unchanged (Compactor-role fallback chain). A side provider
    /// alone never creates a Compactor: no attached service means
    /// no known budget, so the 60% policy cannot fire.
    pub(super) fn effective_compactor(&self) -> Option<Arc<Compactor>> {
        let compactor = self.compactor.as_ref()?;
        match &self.cfg.side_provider {
            Some(side) => Some(Arc::new(Compactor::with_providers(
                vec![Arc::clone(side)],
                compactor.config().clone(),
            ))),
            None => Some(Arc::clone(compactor)),
        }
    }

    /// Toggle spawned (async) post-turn learning. One-shot CLI paths
    /// (`run`, `batch`) must use `false`: the process exits right
    /// after the turn and would orphan the spawned reflection.
    #[must_use]
    pub fn with_reflect_async(mut self, async_: bool) -> Self {
        self.cfg.reflect_async = async_;
        self
    }

    /// Configure the prompt-cache keepalive (Masterplan 1.3): when
    /// `enabled` and the provider reports
    /// [`Provider::prompt_cache_enabled`], a minimal keepalive request
    /// renews the cache TTL after `threshold` without a provider touch
    /// (long tool runs). Default: enabled only via
    /// `PRIMECORTEX_CACHE_KEEPALIVE=1`, threshold
    /// [`CACHE_KEEPALIVE_THRESHOLD`]. This builder is the host/test
    /// seam; CLI embedding sets neither and keeps the env default.
    #[must_use]
    pub fn with_cache_keepalive(mut self, enabled: bool, threshold: std::time::Duration) -> Self {
        self.cache_keepalive_enabled = enabled;
        self.cache_keepalive_threshold = threshold;
        self
    }

    /// Configure stall-detection shadow mode (Opus Runde 3): when
    /// `shadow` is set, a stall trigger sends no replan nudge and
    /// never aborts — it only records would-nudge/would-abort facts
    /// ([`TurnObserver::on_stall_shadow`], `TurnOutcome::
    /// stall_would_nudge` / `stall_would_abort`). Default:
    /// `PRIMECORTEX_STALL_MODE=shadow` at [`Agent::new`], active
    /// otherwise. This builder is the host/test seam; proof runs
    /// set the env var (and assert the parsed mode in their config
    /// hash) so no abort can contaminate a measurement arm.
    #[must_use]
    pub fn with_stall_shadow(mut self, shadow: bool) -> Self {
        self.stall_shadow = shadow;
        self
    }

    /// Whether this agent's stall detection is in shadow mode.
    #[must_use]
    pub fn stall_shadow(&self) -> bool {
        self.stall_shadow
    }

    /// Send one minimal cache-keepalive request through the turn's own
    /// provider (Masterplan 1.3): the same system/messages/tools prefix
    /// as the upcoming real step, but output capped at 1 token and
    /// reasoning off, so the Anthropic ephemeral breakpoints are
    /// re-touched (TTL renewed) at cache-read prices. Best-effort by
    /// design: open/stream errors and cancellation just skip the
    /// renewal (worst case the next step pays a cache creation) —
    /// a keepalive must never fail or stall the turn beyond its own
    /// dispatch. Its usage is deliberately NOT folded into the turn's
    /// [`UsageAccounting`]: the keepalive re-reads the same prefix the
    /// following real step reports, so folding it would double-count
    /// that read in the turn's cache rate.
    pub(super) async fn send_cache_keepalive(
        &self,
        req: &CompletionRequest,
        cancel: &CancellationToken,
    ) {
        let mut keepalive = req.clone();
        keepalive.max_tokens = Some(1);
        keepalive.reasoning_effort = "none".to_owned();
        keepalive.response_format = None;
        let opened = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            opened = self.provider.stream(keepalive) => Some(opened),
        };
        let Some(Ok(mut stream)) = opened else {
            return;
        };
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                next = stream.next() => next,
            };
            match next {
                Some(Ok(ProviderEvent::Done { .. })) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    }
}
