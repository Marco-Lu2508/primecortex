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
//!
//! Harness profiles (Welle 4): [`AgentConfig::profile`] selects the
//! toolset offered to the model (`rich` = all built-ins, `minimal` =
//! coding core, `bash-only` = only `shell.run`; see
//! [`primecortex_tools::HarnessProfile`]). [`Agent::new`] filters the
//! registry passed in through
//! [`primecortex_tools::profiled_registry`] whenever the profile is
//! not `rich`, so every construction site (CLI run/repl/wave, ACP,
//! eval, orchestrate children) inherits the same semantics.
//! Skills injection is prompt-side and stays active under every
//! profile; MemGPT paging tools are only advertised under `rich`
//! (paging is off under the smaller profiles, see
//! `run_turn_cancellable`).
//!
//! Loop guard (repetition protection inside one turn — NOT the
//! security guardrail policy): identical tool name + identical
//! canonical arguments within one turn are counted (hash map, not
//! only consecutive repeats). From the 3rd identical call the call
//! is not dispatched; instead the model receives a deterministic
//! loop-guard nudge as the tool result and may change approach.
//! At the 5th identical call the turn aborts with
//! `loop_guard_stopped: true` / `stop_reason() == "loop_guard"`
//! (an honest outcome, never silent looping until the step budget).
//!
//! Quiet stop: a turn that ends (normal stop, no error, not
//! cancelled) with empty/whitespace-only text, no executed tool
//! calls is classified `quiet_stop` — `finished_cleanly` is `false`
//! for it, so reflection/ExpeL pool it as failure, never success.
//! Tool-effect ledger: when a session store is attached (the same
//! `reflections` handle), every dispatched `mutates` tool is logged
//! `pending` in the append-only ledger BEFORE it runs and finalized
//! after execution (see `session_store` module docs + `AgentConfig`).
//!
//! Bound approvals (pc9 security): every human "yes" is keyed to
//! `sha256(tool + canonical args)` in the guardrails
//! [`ApprovalLedger`](crate::guardrails::ApprovalLedger) — single-use,
//! 120s TTL. Changed args therefore always trigger a fresh ask, and a
//! pre-granted approval (see [`Agent::grant_bound_approval`]) covers
//! exactly one dispatch. `--approve-all` approvers remain an explicit,
//! riskier opt-in: they answer every call without a human seeing it.

use crate::{
    CompactionConfig, Compactor, GuardrailDecision, Guardrails, HookNotifier, HookVerdict,
    SessionSink,
};
use async_trait::async_trait;
use futures::StreamExt;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent, Usage, UsageAccounting};
/// Harness profile type (defined in the tools crate, which the core
/// depends on — re-exported here so core-only callers need no second
/// crate path).
pub use primecortex_tools::HarnessProfile;
use primecortex_tools::{ToolContext, ToolRegistry, profiled_registry};
use primecortex_types::{
    ContentPart, Message, PrimeCortexError, Result, Role, SessionId, ToolCall,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Runtime knobs for one agent instance.
#[derive(Clone)]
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
    /// Personality preset name (`default` = built-in prompt; any other
    /// name reads the custom personality file, see
    /// [`crate::context::resolve_personality`]). The effective system
    /// prompt is `personality prefix + session context files`
    /// (SOUL.md first) whenever a `ToolContext` cwd is known.
    pub personality: String,
    /// Checkpoint mutations before dispatch (`true` = snapshot
    /// affected paths of `mutates` tools under
    /// `<cwd>/.primecortex/checkpoints/<session>/…`). Default `true`;
    /// races are impossible (snapshot is synchronous, pre-dispatch).
    pub checkpoints: bool,
    /// MemGPT paging budget: when `Some(budget)`, the in-context
    /// history is paged (oldest non-head pages swapped out as stubs,
    /// reversible via `memory.page_in`) to fit `budget` estimated
    /// tokens. `None` (default) = paging off; compaction behaviour
    /// is unchanged (paging composes *before* compaction folding —
    /// see `run_turn_cancellable`).
    pub paging_budget: Option<usize>,
    /// Page size in messages for paging (`0` = default 4).
    pub page_size: usize,
    /// Reflection store for episodic reflections (Reflexion buffer).
    /// `Some` enables post-turn reflection + prompt injection of the
    /// newest reflections. `None` (default) = reflection off. The
    /// same handle doubles as the tool-effect ledger store: when
    /// attached (and `effect_ledger_enabled`), dispatched `mutates`
    /// tools are ledgered into this store before they run.
    pub reflections: Option<Arc<crate::session_store::SessionStore>>,
    /// Append-only tool-effect ledger gate (default `true`): with a
    /// store attached via `reflections`, a `pending` row is written
    /// BEFORE every dispatched `mutates` tool runs and finalized
    /// after execution; a ledger write failure blocks the tool
    /// (fail-closed, the tool does not run). `false` — or the env
    /// opt-out `PRIMECORTEX_EFFECT_LEDGER=0` — disables ledgering;
    /// without an attached store there is nowhere durable to log and
    /// the ledger stays off.
    pub effect_ledger_enabled: bool,
    /// Reviewer provider for the reflector (role-resolved by the
    /// caller). Required together with `reflections` for
    /// model-assisted reflection; without it a deterministic
    /// template reflection is written (honestly labelled).
    pub reflector_provider: Option<Arc<dyn primecortex_provider::Provider>>,
    /// Playbook rendered into the system prompt at turn start
    /// (ACE). `Some(entries)` renders the section; `None` = none.
    pub playbook: Option<Vec<primecortex_memory::PlaybookEntry>>,
    /// Memory store for automatic user/infra profile extraction
    /// (see [`crate::profile`]). `Some` enables post-turn extraction
    /// of explicitly stated `Fact`/`Preference` entries (via the
    /// SAME `reflector_provider`, never a second one). `None`
    /// (default) = extraction off — behaviour identical to before.
    pub profile_store: Option<Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    /// Hermes-style nudge interval for profile extraction: run the
    /// extractor only every Nth completed turn (failure turns always
    /// extract). `0` = every turn; default
    /// [`crate::profile::DEFAULT_PROFILE_NUDGE_INTERVAL`] (10).
    /// Clamped to ≤ 1000 by callers.
    pub profile_nudge_interval: usize,
    /// Self-Refine iterations (Hermes-style FEEDBACK→REFINE at the
    /// same model): after a cleanly finished turn the model reviews
    /// its own answer; if the feedback says "continue" it refines
    /// the answer, up to this many extra rounds. `0` = off (default).
    /// Hard-capped at [`MAX_SELF_REFINE_ROUNDS`]; see
    /// [`Agent::run_turn_cancellable`].
    pub self_refine_rounds: usize,
    /// Skill registry for turn-start injection (Voyager top-3,
    /// progressive disclosure). `Some` = at every turn start the
    /// top-3 active skills for the user prompt in the session cwd
    /// (`top_skills_hybrid(prompt, cwd, 3, None)`) render into the
    /// system prompt — name + description for all three, full
    /// instructions only for a top-1 above the score threshold,
    /// hard char cap; see
    /// `primecortex_skills::render_turn_skills`. No match (or a
    /// poisoned lock) renders nothing — the prompt stays
    /// bit-stable. `None` (default) = injection off. `Mutex` like
    /// `profile_store` (uniform handle shape; locked briefly per
    /// turn, read-only there).
    pub skill_registry: Option<Arc<std::sync::Mutex<primecortex_skills::SkillRegistry>>>,
    /// Harness profile selecting the offered toolset (see module
    /// docs and [`primecortex_tools::HarnessProfile`]). Default
    /// `Rich` = every built-in, behaviour identical to before this
    /// field existed. [`Agent::new`] filters the passed registry
    /// for non-`Rich` profiles; skills injection stays active for
    /// all profiles, MemGPT paging tools only under `Rich`.
    pub profile: HarnessProfile,
}

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("system", &self.system)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("guardrails", &self.guardrails)
            .field("compaction", &self.compaction)
            .field("personality", &self.personality)
            .field("checkpoints", &self.checkpoints)
            .field("paging_budget", &self.paging_budget)
            .field("page_size", &self.page_size)
            .field("reflections", &self.reflections.is_some())
            .field("effect_ledger_enabled", &self.effect_ledger_enabled)
            .field("reflector_provider", &self.reflector_provider.is_some())
            .field("playbook", &self.playbook.as_ref().map(Vec::len))
            .field("profile_store", &self.profile_store.is_some())
            .field("profile_nudge_interval", &self.profile_nudge_interval)
            .field("self_refine_rounds", &self.self_refine_rounds)
            .field("skill_registry", &self.skill_registry.is_some())
            .field("profile", &self.profile)
            .finish()
    }
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system: "You are PrimeCortex, a fast Rust agent that learns. Use tools when they help; verify with real output.".to_owned(),
            reasoning_effort: "max".to_owned(),
            guardrails: Guardrails::default(),
            compaction: CompactionConfig::default(),
            personality: "default".to_owned(),
            checkpoints: true,
            paging_budget: None,
            page_size: 0,
            reflections: None,
            effect_ledger_enabled: true,
            reflector_provider: None,
            playbook: None,
            profile_store: None,
            profile_nudge_interval: crate::profile::DEFAULT_PROFILE_NUDGE_INTERVAL,
            self_refine_rounds: 0,
            skill_registry: None,
            profile: HarnessProfile::Rich,
        }
    }
}

/// Max existing profile entries rendered into the system prompt
/// as preferences (see `render_profile_preferences`).
const MAX_PROFILE_PREFS_IN_PROMPT: usize = 10;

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
    /// Loop-guard nudge/abort for one identical tool call: `count`
    /// is the per-turn occurrence count of this (name, arguments)
    /// signature (>= [`LOOP_GUARD_NUDGE_AT`]). Default no-op.
    fn on_loop_guard(&self, _tool: &str, _count: usize) {}
    /// The turn was classified as a quiet stop (empty text, no tool
    /// calls, normal end). Default no-op.
    fn on_quiet_stop(&self) {}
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

/// Loop-guard nudge threshold: the Nth identical (tool name,
/// canonical arguments) call within one turn is not dispatched;
/// the model receives [`loop_guard_nudge_text`] instead.
pub const LOOP_GUARD_NUDGE_AT: usize = 3;
/// Loop-guard abort threshold: at the Nth identical call the turn
/// aborts (`loop_guard_stopped`, `stop_reason() == "loop_guard"`).
pub const LOOP_GUARD_ABORT_AT: usize = 5;

/// Deterministic loop-guard nudge text fed to the model as the
/// tool result for a repeated identical call.
#[must_use]
pub fn loop_guard_nudge_text(tool: &str, count: usize) -> String {
    format!(
        "[loop-guard] {tool} was already called {count} times in this turn with \
         identical arguments; the repeated call was not executed. Repetition \
         detected — try a different approach: change the arguments, use a \
         different tool, or finish with a text answer."
    )
}

/// Deterministic loop-guard abort text recorded in the turn outcome
/// and in the tool result that closes the aborted call.
#[must_use]
pub fn loop_guard_abort_text(tool: &str, count: usize) -> String {
    format!(
        "[loop-guard] aborting turn: {tool} was called {count} times in this \
         turn with identical arguments (limit {LOOP_GUARD_ABORT_AT}); \
         repeated identical calls were already nudged from call \
         {LOOP_GUARD_NUDGE_AT}. No further tool calls in this turn."
    )
}

/// Canonical JSON rendering for loop-guard signatures: object keys
/// sorted recursively, so argument key order never creates or
/// hides a repeat. Arrays keep their order (order is meaning).
#[must_use]
pub fn canonical_arguments(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner: Vec<String> = entries
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_arguments(v)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        serde_json::Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(canonical_arguments).collect();
            format!("[{}]", inner.join(","))
        }
        other => other.to_string(),
    }
}

/// Loop-guard signature for one call: (tool name, hash of the
/// canonical arguments). Hashing keeps per-turn counting cheap for
/// large arguments (e.g. file writes) without storing them again.
#[must_use]
pub fn tool_call_signature(name: &str, arguments: &serde_json::Value) -> (String, u64) {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    canonical_arguments(arguments).hash(&mut hasher);
    (name.to_owned(), hasher.finish())
}

/// Quiet-stop classification (Finish-Gate light): a turn that ended
/// without cancellation, without any executed tool call, and with
/// empty/whitespace-only text. Such turns are a main failure mode
/// of small models (normal exit, empty workdir, no substance) and
/// must never count as success in reflect/ExpeL.
#[must_use]
pub fn is_quiet_stop(text: &str, tools_run: &[String], cancelled: bool) -> bool {
    !cancelled && tools_run.is_empty() && text.trim().is_empty()
}

/// Compact task slug for the ExpeL pool tag (`expel:<task>`): the
/// first user message reduced to alnum tokens joined by `-`,
/// capped at 40 chars. Deterministic; `"turn"` when nothing
/// usable remains. Success/failure pairs for the same opening
/// request share a slug and can be compared into one insight.
fn expel_task_slug(history: &[Message]) -> String {
    let first_user = history
        .iter()
        .find(|m| m.role == Role::User)
        .map(Message::plain_text)
        .unwrap_or_default();
    let mut slug = String::new();
    for tok in first_user
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
    {
        if tok.is_empty() {
            continue;
        }
        if !slug.is_empty() {
            slug.push('-');
        }
        slug.push_str(tok);
        if slug.chars().count() >= 40 {
            break;
        }
    }
    let slug: String = slug.chars().take(40).collect();
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() {
        "turn".to_owned()
    } else {
        slug
    }
}

/// Compact pool summary for one finished turn: outcome label +
/// the last assistant text (whitespace-collapsed, char-capped),
/// falling back to the bare outcome label. Deterministic — no
/// provider call, so a fake/scripted provider reply can never
/// become pool material beyond what the turn actually produced.
fn expel_turn_summary(history: &[Message], finished_cleanly: bool) -> String {
    let label = crate::reflect::turn_outcome_label(finished_cleanly, false, false);
    let last_assistant = history
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(Message::plain_text)
        .unwrap_or_default();
    let collapsed: String = last_assistant
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let text: String = collapsed.chars().take(300).collect();
    if text.is_empty() {
        format!("turn outcome: {label}")
    } else {
        format!("{label}: {text}")
    }
}

/// When the pool for `task` holds both a success and a failure
/// entry, persist ONE deterministic insight via
/// `apply_insight_op(Add)` — unless an identical insight already
/// exists in the store (dedup by normalized text). Best effort:
/// every error is swallowed (learning, not control flow); no
/// provider call happens on this path.
fn maybe_add_expel_insight(store: &primecortex_memory::MemoryStore, task: &str) {
    let mut query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    query.tags = vec![format!("expel:{task}")];
    let Ok(hits) = store.recall_scored(&query, 100) else {
        return;
    };
    let success = hits.iter().find(|h| {
        h.entry
            .tags
            .iter()
            .any(|t| t == primecortex_memory::expel::POOL_SUCCESS_TAG)
    });
    let failure = hits.iter().find(|h| {
        h.entry
            .tags
            .iter()
            .any(|t| t == primecortex_memory::expel::POOL_FAILURE_TAG)
    });
    let (Some(success), Some(failure)) = (success, failure) else {
        return;
    };
    let clip = |s: &str| -> String { s.chars().take(200).collect() };
    let text = format!(
        "Insight for {task}: the successful run ({}) differed from the failed run ({}); \
         prefer the successful move and avoid the failed one.",
        clip(&success.entry.text),
        clip(&failure.entry.text)
    );
    let norm = primecortex_memory::normalize_text(&text);
    if let Ok(existing) = store.recall(&text, 10)
        && existing.iter().any(|e| {
            e.kind == primecortex_types::MemoryKind::Insight
                && primecortex_memory::normalize_text(&e.text) == norm
        })
    {
        return; // identical insight already persisted — dedup over the store
    }
    let _ = primecortex_memory::apply_insight_op(
        store,
        None,
        primecortex_memory::InsightOp::Add { text },
    );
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
    /// Whether the turn ended as a quiet stop: normal end without
    /// error/cancellation, but empty/whitespace-only text and no
    /// executed tool calls (see [`is_quiet_stop`]).
    /// `finished_cleanly` is `false` whenever this is `true`, so
    /// reflect/ExpeL pool the turn as failure, never success.
    pub quiet_stop: bool,
    /// Whether the loop guard aborted the turn after
    /// [`LOOP_GUARD_ABORT_AT`] identical (tool, arguments) calls.
    /// `finished_cleanly` is `false` in that case.
    pub loop_guard_stopped: bool,
}

impl TurnOutcome {
    /// ACP-style stop reason label for this outcome.
    #[must_use]
    pub fn stop_reason(&self) -> &'static str {
        if self.cancelled {
            "cancelled"
        } else if self.loop_guard_stopped {
            "loop_guard"
        } else if self.quiet_stop {
            "quiet_stop"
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
    /// MemGPT paging state for the in-flight turn (page_in/out tools).
    paged_state: std::sync::Mutex<Option<crate::paging::PagedHistory>>,
    /// Completed (non-cancelled) turns since the last profile
    /// extraction — Hermes-style nudge counter.
    profile_turn_counter: std::sync::Mutex<usize>,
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
            paged_state: std::sync::Mutex::new(None),
            profile_turn_counter: std::sync::Mutex::new(0),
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

    /// The harness profile this agent was built with (the toolset
    /// actually offered is the filtered registry, see [`Agent::new`]).
    #[must_use]
    pub fn profile(&self) -> HarnessProfile {
        self.cfg.profile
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
        // Session-start context (SOUL.md first) + personality prefix
        // shape the system prompt for this turn; `@`-references in the
        // user text expand inline before the model sees them. Both are
        // cwd-scoped and failure-tolerant (missing files = no context).
        let user_text = user_text.into();
        let context = crate::context::collect_context_files(&ctx.cwd);
        let system = crate::context::effective_system_prompt(
            &self.cfg.personality,
            &self.cfg.system,
            &context,
        );
        let expanded = crate::context::expand_at_references(&user_text, &ctx.cwd, None).await;
        history.push(Message::user(expanded));
        // Lethal-trifecta provenance for this turn (guardrails.rs):
        // seeded from the history just extended (user session history
        // = private; prior untrusted tool results stay untrusted) and
        // marked private whenever profile/memory/context material is
        // rendered into the system prompt below.
        let mut provenance = crate::guardrails::TurnProvenance::from_history(history, &ctx.cwd);
        if !context.files.is_empty()
            || self.cfg.profile_store.is_some()
            || self.cfg.reflections.is_some()
            || self.cfg.playbook.is_some()
        {
            provenance.mark_private();
        }
        // ACE playbook + Reflexion buffer shape the system prompt.
        let mut system = system;
        if let Some(entries) = &self.cfg.playbook {
            system.push_str(&primecortex_memory::render_playbook(entries));
        }
        // Voyager skill injection (progressive disclosure): top-3
        // active skills for this prompt in the session cwd, all
        // rendered name+description, full text only for a top-1
        // above the score threshold (hard char cap — see
        // `primecortex_skills::render_turn_skills`). No match (or a
        // poisoned registry lock) renders nothing: behaviour stays
        // bit-stable, the turn never fails over skills.
        if let Some(registry) = &self.cfg.skill_registry
            && let Ok(guard) = registry.lock()
        {
            let picked = guard.top_skills_hybrid(&user_text, Some(&ctx.cwd), 3, None);
            if !picked.is_empty() {
                let scores: std::collections::BTreeMap<String, f32> = guard
                    .scores_for_project(&user_text, Some(&ctx.cwd))
                    .into_iter()
                    .collect();
                let scored: Vec<(primecortex_types::Skill, f32)> = picked
                    .into_iter()
                    .map(|sk| {
                        let score = scores.get(&sk.name).copied().unwrap_or(0.0);
                        (sk, score)
                    })
                    .collect();
                system.push_str(&primecortex_skills::render_turn_skills(&scored));
            }
        }
        if let Some(store) = &self.cfg.reflections
            && let Ok(recent) =
                crate::reflect::recent_reflections_for_prompt(store, &ctx.session_id)
        {
            system.push_str(&crate::reflect::render_reflections(&recent));
        }
        // Profile preferences (Letta-light): stored `preference`
        // entries shape every turn; facts surface via normal recall.
        // Best effort: a store error (or poisoned lock) renders
        // nothing, never fails the turn.
        if let Some(store) = &self.cfg.profile_store
            && let Ok(guard) = store.lock()
            && let Ok(prefs) = guard.recall("", 100)
        {
            system.push_str(&crate::profile::render_profile_preferences(
                &prefs
                    .into_iter()
                    .filter(|e| e.kind == primecortex_types::MemoryKind::Preference)
                    .take(MAX_PROFILE_PREFS_IN_PROMPT)
                    .collect::<Vec<_>>(),
            ));
        }
        self.hooks.session_start(&ctx.session_id);
        let mut all_text = String::new();
        let mut tools_run: Vec<String> = Vec::new();
        // Tool-effect ledger coordinates for this turn: the turn index
        // is the 1-based count of user messages in the transcript
        // (current user message included, captured once here so
        // mid-turn compaction cannot renumber in-flight effects); the
        // per-turn counter numbers mutating dispatches 0..n. Together
        // with the session id they form the deterministic effect key
        // `session:turn:index` — a post-crash retry of this same turn
        // (transcript restored to its pre-turn state) regenerates the
        // same keys and is refused instead of re-executing.
        let ledger_turn_index =
            i64::try_from(history.iter().filter(|m| m.role == Role::User).count())
                .unwrap_or(i64::MAX);
        let mut ledger_call_index: i64 = 0;
        let mut last_call_sig: Option<(String, String)> = None;
        let mut repeats = 0usize;
        // Loop guard: per-turn count of identical (tool name,
        // canonical-arguments hash) calls across ALL steps/batches
        // of this turn (not only consecutive ones like `repeats`).
        let mut loop_counts: std::collections::HashMap<(String, u64), usize> =
            std::collections::HashMap::new();
        // MemGPT paging tools (`memory.page_*`) are rich-only: under
        // minimal/bash-only paging stays off entirely instead of
        // swapping pages out that the model could never page back in.
        let paging_budget = if self.cfg.profile == HarnessProfile::Rich {
            self.cfg.paging_budget
        } else {
            None
        };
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
                    quiet_stop: false,
                    loop_guard_stopped: false,
                });
            }
            // MemGPT paging first (explicit, reversible): swap oldest
            // non-head pages out as stubs to fit the budget, BEFORE
            // the irreversible compaction fold below. `history` itself
            // stays verbatim (the durable copy); only the request
            // rendering is paged (see `req` construction).
            let mut paged_request_history: Option<Vec<Message>> = None;
            if let Some(budget) = paging_budget {
                let size = if self.cfg.page_size == 0 {
                    crate::paging::DEFAULT_PAGE_SIZE
                } else {
                    self.cfg.page_size
                };
                let mut paged = crate::paging::PagedHistory::pageify(history, size);
                // Preserve prior page_out decisions across steps when
                // the page ids still line up (same history prefix).
                if let Ok(guard) = self.paged_state.lock()
                    && let Some(prev) = guard.as_ref()
                {
                    for prev_page in prev.pages() {
                        if prev_page.status == crate::paging::PageStatus::Out
                            && paged.get(&prev_page.id).is_some()
                        {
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
                system: system.clone(),
                messages: paged_request_history
                    .clone()
                    .unwrap_or_else(|| history.clone()),
                tools: {
                    let mut defs = self.tools.definitions();
                    if paging_budget.is_some() {
                        defs.extend(crate::paging::page_tool_definitions());
                    }
                    defs
                },
                reasoning_effort: self.cfg.reasoning_effort.clone(),
                max_tokens: None,
                response_format: None,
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
                        quiet_stop: false,
                        loop_guard_stopped: false,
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
                    quiet_stop: false,
                    loop_guard_stopped: false,
                });
            }

            if calls.is_empty() {
                let model_stopped_cleanly = finish_reason == "stop" || finish_reason.is_empty();
                // Self-Refine (Hermes FEEDBACK→REFINE): the same model
                // reviews its own answer and either declares it final
                // (stop marker in the feedback) or refines it. Each
                // round appends feedback + refined answer to the
                // history so the transcript stays honest and resumable.
                // Only clean finishes refine; tool turns never do.
                let mut refined_text = turn_text.clone();
                let mut refine_rounds = 0usize;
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
                let finished_cleanly = model_stopped_cleanly && !quiet_stop;
                if quiet_stop && let Some(observer) = &self.observer {
                    observer.on_quiet_stop();
                }
                self.notify_sink(history, ctx, steps)?;
                self.reflect_after_turn(history, ctx, finished_cleanly, false)
                    .await;
                return Ok(TurnOutcome {
                    text: effective_text,
                    tools_run,
                    steps,
                    finished_cleanly,
                    usage: usage.usage(),
                    cancelled: cancel.is_cancelled(),
                    self_refine_rounds: refine_rounds,
                    quiet_stop,
                    loop_guard_stopped: false,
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
                        quiet_stop: false,
                        loop_guard_stopped: false,
                    });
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
                // the turn aborts honestly (`loop_guard_stopped`),
                // with sink notified and reflection pooled as
                // failure — never silent looping to the step budget.
                // Nudged/aborted calls are not added to `tools_run`
                // (that list holds calls actually executed).
                let loop_count = {
                    let entry = loop_counts
                        .entry(tool_call_signature(&call.name, &call.arguments))
                        .or_insert(0);
                    *entry += 1;
                    *entry
                };
                if loop_count >= LOOP_GUARD_ABORT_AT {
                    let abort_text = loop_guard_abort_text(&call.name, loop_count);
                    if let Some(observer) = &self.observer {
                        observer.on_loop_guard(&call.name, loop_count);
                    }
                    for remaining in calls.iter().skip_while(|c| !std::ptr::eq(*c, call)) {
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
                    self.notify_sink(history, ctx, step + 1)?;
                    self.reflect_after_turn(history, ctx, false, false).await;
                    return Ok(TurnOutcome {
                        text: all_text,
                        tools_run,
                        steps: step + 1,
                        finished_cleanly: false,
                        usage: usage.usage(),
                        cancelled: false,
                        self_refine_rounds: 0,
                        quiet_stop: false,
                        loop_guard_stopped: true,
                    });
                }
                if loop_count >= LOOP_GUARD_NUDGE_AT {
                    if let Some(observer) = &self.observer {
                        observer.on_loop_guard(&call.name, loop_count);
                    }
                    history.push(Message {
                        role: Role::Tool,
                        content: vec![ContentPart::ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: serde_json::json!({
                                "error": loop_guard_nudge_text(&call.name, loop_count)
                            }),
                            is_error: true,
                        }],
                    });
                    continue;
                }
                let def = defs.iter().find(|d| d.name == call.name).cloned();
                let def_for_hook = def.as_ref().map(|d| d.name.as_str());
                // Hook verdicts compose with guardrails: a hook Block wins
                // over everything; RequireApproval forces the human path.
                let hook_verdict = self.hooks.pre_tool_use(call, def_for_hook, &ctx.session_id);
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
                let mut trifecta_block_reason: Option<String> = None;
                if decision != GuardrailDecision::Deny {
                    match self.cfg.guardrails.trifecta_action(&provenance, &call.name) {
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
                let mut dispatched = false;
                let output = match (&decision, &hook_block_reason) {
                    (_, Some(reason)) => primecortex_types::ToolOutput::error(format!(
                        "tool {} blocked by hook: {reason}",
                        call.name
                    )),
                    (GuardrailDecision::Allow, _) => {
                        dispatched = true;
                        self.snapshot_before_dispatch(
                            ctx,
                            call,
                            def.as_ref().is_some_and(|d| d.mutates),
                        );
                        self.dispatch_with_ledger(
                            ctx,
                            call,
                            &cancel,
                            def.as_ref().is_some_and(|d| d.mutates),
                            ledger_turn_index,
                            &mut ledger_call_index,
                        )
                        .await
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
                                quiet_stop: false,
                                loop_guard_stopped: false,
                            });
                        }
                        if approved {
                            dispatched = true;
                            self.snapshot_before_dispatch(
                                ctx,
                                call,
                                def.as_ref().is_some_and(|d| d.mutates),
                            );
                            self.dispatch_with_ledger(
                                ctx,
                                call,
                                &cancel,
                                def.as_ref().is_some_and(|d| d.mutates),
                                ledger_turn_index,
                                &mut ledger_call_index,
                            )
                            .await
                        } else {
                            primecortex_types::ToolOutput::error(format!(
                                "tool {} was not approved by the user",
                                call.name
                            ))
                        }
                    }
                    (GuardrailDecision::Deny, _) => {
                        primecortex_types::ToolOutput::error(match &trifecta_block_reason {
                            Some(reason) => {
                                format!(
                                    "tool {} blocked by lethal-trifecta policy: {reason}",
                                    call.name
                                )
                            }
                            None => format!(
                                "tool {} denied by guardrails (step budget or repeat limit)",
                                call.name
                            ),
                        })
                    }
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
                        quiet_stop: false,
                        loop_guard_stopped: false,
                    });
                }
                tools_run.push(call.name.clone());
                // PostToolUse hooks may replace the content; secrets are
                // redacted regardless (fail-closed default in the notifier).
                let final_content =
                    self.hooks
                        .post_tool_use(call, &output.content.clone(), output.is_error);
                // Provenance marker + turn tracking: results of
                // untrusted-class tools (web/browser/MCP, reads outside
                // the workspace) are labelled as data-not-instructions
                // and poison the trifecta context for later egress.
                let final_content = if dispatched
                    && crate::guardrails::is_untrusted_result_tool(
                        &call.name,
                        Some(&call.arguments),
                        &ctx.cwd,
                    ) {
                    provenance.note_tool_result(&call.name, Some(&call.arguments), &ctx.cwd);
                    crate::guardrails::mark_untrusted_content(final_content)
                } else {
                    final_content
                };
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
        if !cancel.is_cancelled() {
            self.reflect_after_turn(history, ctx, false, false).await;
        }
        Ok(TurnOutcome {
            text: all_text,
            tools_run,
            steps,
            finished_cleanly: false,
            usage: usage.usage(),
            cancelled: cancel.is_cancelled(),
            self_refine_rounds: 0,
            quiet_stop: false,
            loop_guard_stopped: false,
        })
    }

    /// Post-turn reflection (best effort): when a reflection store is
    /// configured, write one verbal reflection for this turn. Never
    /// fails the turn (errors are swallowed — reflection is learning,
    /// not control flow). Cancelled turns do not reflect — and do not
    /// extract profile facts either.
    ///
    /// Profile extraction ([`crate::profile`]) runs afterwards:
    /// when `profile_store` is set AND the Reviewer provider
    /// (`reflector_provider`) is present, explicitly stated durable
    /// user/infra facts+preferences are extracted from the transcript
    /// tail and persisted (deduped). Without a real provider — fake
    /// mode included — the extractor gets a non-JSON/absent reply and
    /// persists nothing. Best effort throughout: nothing here may
    /// fail the turn.
    ///
    /// ExpeL pooling + ACE curation
    /// ([`Agent::expel_and_curate_after_turn`]) run last: the
    /// finished turn is pooled as a success/failure trajectory, a
    /// pair insight is persisted when the pool holds both sides
    /// for the task, and the playbook curator cycles when the
    /// stored playbook reports `needs_refine`. All deterministic
    /// (no extra LLM call), best effort, and skipped for cancelled
    /// turns by the early return below.
    async fn reflect_after_turn(
        &self,
        history: &[Message],
        ctx: &ToolContext,
        finished_cleanly: bool,
        cancelled: bool,
    ) {
        if cancelled {
            return;
        }
        if let Some(store) = &self.cfg.reflections {
            let outcome = crate::reflect::turn_outcome_label(finished_cleanly, false, false);
            let provider = match &self.cfg.reflector_provider {
                Some(p) => Arc::clone(p),
                None => Arc::new(primecortex_provider::fake::FakeProvider::text_only(
                    "review the turn; repeat what worked.",
                )),
            };
            let reflector = crate::reflect::Reflector::new(provider);
            let _ = reflector
                .reflect_on_turn(store, &ctx.session_id, outcome, history, Vec::new())
                .await;
        }
        self.extract_profile_after_turn(history, finished_cleanly)
            .await;
        self.expel_and_curate_after_turn(history, finished_cleanly)
            .await;
    }

    /// ExpeL pool + ACE curator after a non-cancelled turn (best
    /// effort, deterministic, never fails the turn):
    ///
    /// - **ExpeL pool**: the turn is recorded via
    ///   `primecortex_memory::pool_add` (success when it finished
    ///   cleanly, failure otherwise) with a compact lesson summary
    ///   derived from the turn itself — no provider call, so a
    ///   fake/scripted provider can never inject junk pool
    ///   material. When the pool for this task then holds both a
    ///   success and a failure entry, ONE deterministic insight is
    ///   persisted via `apply_insight_op(Add)` (deduped against
    ///   the store by normalized text).
    /// - **ACE curator**: only when the stored playbook reports
    ///   `needs_refine` (grow-and-refine trigger) does the curator
    ///   cycle run, with candidates from the deterministic
    ///   `distill_lessons` fallback (`provider = None` — merge/prune
    ///   only, honestly no extra LLM call on this path).
    ///
    /// Requires `profile_store` (the same memory open the playbook
    /// snapshot comes from); without it this is a no-op — which is
    /// also what `PRIMECORTEX_LEARNING=0` produces at attach time.
    /// The store lock is never held across an await.
    async fn expel_and_curate_after_turn(&self, history: &[Message], finished_cleanly: bool) {
        let Some(store) = &self.cfg.profile_store else {
            return;
        };
        let task = expel_task_slug(history);
        let summary = expel_turn_summary(history, finished_cleanly);
        {
            let Ok(guard) = store.lock() else {
                return; // poisoned store lock: skip, never fail the turn
            };
            if primecortex_memory::pool_add(&guard, &task, summary, finished_cleanly).is_ok() {
                maybe_add_expel_insight(&guard, &task);
            }
        }
        let needs = {
            let Ok(guard) = store.lock() else {
                return;
            };
            primecortex_memory::load_playbook(&guard)
                .map(|entries| primecortex_memory::needs_refine(&entries))
                .unwrap_or(false)
        };
        if !needs {
            return;
        }
        let outcome = crate::reflect::turn_outcome_label(finished_cleanly, false, false);
        let tail = crate::profile::transcript_tail(history);
        let candidates = primecortex_memory::distill_lessons(&tail, outcome, None).await;
        if let Ok(guard) = store.lock() {
            let _ = primecortex_memory::curator_cycle(&guard, &candidates);
        }
    }

    /// Post-turn profile extraction (best effort, never fails the
    /// turn): Hermes-style nudge — every Nth completed turn
    /// (`profile_nudge_interval`, default 10; `0` = every turn),
    /// failure turns ALWAYS extract. Loads the top related existing
    /// facts for dedup, extracts via the Reviewer provider,
    /// persists ADD-only (see [`crate::profile`]).
    async fn extract_profile_after_turn(&self, history: &[Message], finished_cleanly: bool) {
        let (Some(store), Some(provider)) = (&self.cfg.profile_store, &self.cfg.reflector_provider)
        else {
            return;
        };
        // `Mutex<MemoryStore>`: the rusqlite connection inside is not
        // `Sync`, so the raw store cannot sit in an `Arc` on the
        // shared Agent. Lock briefly per call below; a poisoned lock
        // skips extraction (best effort, never fails the turn).
        // NOTE: no FakeProvider fallback here (unlike reflection):
        // without a configured Reviewer there is no model call at
        // all — in fake mode the CLI still wires the deterministic
        // fake as Reviewer, whose non-JSON reply parses to nothing.
        let interval = self.cfg.profile_nudge_interval.min(1_000);
        let should_run = if !finished_cleanly || interval == 0 {
            true
        } else if let Ok(mut count) = self.profile_turn_counter.lock() {
            *count += 1;
            if *count >= interval {
                *count = 0;
                true
            } else {
                false
            }
        } else {
            true // poisoned counter: extract rather than silently skip
        };
        if !should_run {
            return;
        }
        // Transcript tail first: keys the FTS dedup context. The
        // store lock is NOT held across the provider await (the
        // guard is not `Send`): recall → drop → extract → lock again
        // only to persist. A concurrent turn may interleave; ADD-only
        // + dedup-at-persist keeps that safe.
        let tail = crate::profile::transcript_tail(history);
        let existing = {
            let Ok(guard) = store.lock() else {
                return; // poisoned store lock: skip, never fail the turn
            };
            crate::profile::related_profile_context(&guard, &tail)
        };
        let extractor = crate::profile::ProfileExtractor::new(Arc::clone(provider));
        let facts = extractor.extract(&tail, &existing).await;
        if !facts.is_empty()
            && let Ok(guard) = store.lock()
        {
            let _ = crate::profile::persist_profile_facts(&guard, &facts);
        }
    }

    /// Snapshot affected paths before a mutating dispatch (best
    /// effort: a disk failure is logged on stderr and never blocks
    /// the tool — checkpoints are a safety net, not a gate).
    fn snapshot_before_dispatch(&self, ctx: &ToolContext, call: &ToolCall, mutates: bool) {
        if !self.cfg.checkpoints || !mutates {
            return;
        }
        let paths = crate::checkpoint::affected_paths(&call.name, &call.arguments);
        if paths.is_empty() {
            return;
        }
        let store = crate::checkpoint::CheckpointStore::new(&ctx.cwd);
        if let Err(e) = store.snapshot(&ctx.session_id, &call.name, &paths) {
            eprintln!(
                "primecortex: checkpoint before {} failed (continuing): {e}",
                call.name
            );
        }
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
            response_format: None,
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
            }
            return output;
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

    /// The attached session store for the tool-effect ledger, when
    /// ledgering is on: `effect_ledger_enabled` config gate, the
    /// `PRIMECORTEX_EFFECT_LEDGER=0` env opt-out (read per dispatch),
    /// and a store attached via `reflections` (no store = nowhere
    /// durable to log = ledger off, see `AgentConfig` docs).
    fn effect_ledger_store(&self) -> Option<Arc<crate::session_store::SessionStore>> {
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
    async fn dispatch_with_ledger(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        cancel: &CancellationToken,
        mutates: bool,
        turn_index: i64,
        call_index: &mut i64,
    ) -> primecortex_types::ToolOutput {
        let Some(store) = (mutates).then(|| self.effect_ledger_store()).flatten() else {
            return self.dispatch_observed(ctx, call, cancel).await;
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
            Err(e) => primecortex_types::ToolOutput::error(format!(
                "tool {} not executed: effect ledger write failed (fail-closed): {e}",
                call.name
            )),
            Ok((existing, false)) => primecortex_types::ToolOutput::error(format!(
                "tool {} not executed: effect {effect_key} already recorded \
                 with status {} — refusing to re-execute an effect of \
                 unknown outcome (inspect: sessions ledger/verify {})",
                call.name, existing.status, ctx.session_id
            )),
            Ok((_, true)) => {
                let output = self.dispatch_observed(ctx, call, cancel).await;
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
                output
            }
        }
    }

    /// Ask for approval: async approver first, then the synchronous
    /// callback, then deny. The async future is dropped on cancel.
    ///
    /// Bound approvals (pc9): a still-valid pre-grant for exactly
    /// `hash(tool + canonical args)` is consumed (single-use) and
    /// covers this call without asking. Otherwise the approver is
    /// asked; a "yes" is recorded against that exact key and burned
    /// immediately, so it can never be replayed for a second dispatch
    /// — changed args miss the ledger and trigger a fresh ask.
    async fn ask_approval(
        &self,
        ctx: &ToolContext,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> bool {
        let ledger = &self.cfg.guardrails.approvals;
        if ledger.consume_now(&call.name, &call.arguments) {
            return true;
        }
        let verdict = if let Some(approver) = &self.async_approver {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => false,
                verdict = approver.approve(&ctx.session_id, &call.name, &call.arguments) => verdict,
            }
        } else {
            self.approver
                .as_ref()
                .map(|a| a(&call.name, &call.arguments))
                .unwrap_or(false)
        };
        if verdict {
            let now = std::time::Instant::now();
            ledger.grant(
                &call.name,
                &call.arguments,
                crate::guardrails::DEFAULT_APPROVAL_TTL,
                now,
            );
            let _ = ledger.consume(&call.name, &call.arguments, now);
        }
        verdict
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

    // --- pc9 security: bound approvals + lethal-trifecta gate ---

    /// Sequential scripted provider: pops one scripted round per
    /// stream; `None`/empty rounds answer with plain text.
    struct RoundScriptProvider {
        rounds: Mutex<std::collections::VecDeque<Option<primecortex_provider::ToolCallRequest>>>,
    }

    #[async_trait]
    impl Provider for RoundScriptProvider {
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
            let round = self
                .rounds
                .lock()
                .expect("script lock")
                .pop_front()
                .flatten();
            let mut events = Vec::new();
            match round {
                Some(call) => events.push(Ok(ProviderEvent::ToolCall(call))),
                None => events.push(Ok(ProviderEvent::TextDelta("after".to_owned()))),
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn round_scripted(
        rounds: Vec<Option<primecortex_provider::ToolCallRequest>>,
    ) -> RoundScriptProvider {
        RoundScriptProvider {
            rounds: Mutex::new(rounds.into_iter().collect()),
        }
    }

    fn call_req(
        id: &str,
        name: &str,
        arguments: serde_json::Value,
    ) -> primecortex_provider::ToolCallRequest {
        primecortex_provider::ToolCallRequest {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        }
    }

    /// Fake untrusted source: `web.fetch` returning external body text.
    struct FakeUntrustedTool;

    #[async_trait]
    impl primecortex_tools::Tool for FakeUntrustedTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "web.fetch".to_owned(),
                description: "fake fetch".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<primecortex_types::ToolOutput> {
            Ok(primecortex_types::ToolOutput::ok(
                serde_json::json!({"text": "external page body"}),
            ))
        }
    }

    /// Fake egress sink without its own approval gate: `web.search`.
    struct FakeEgressTool;

    #[async_trait]
    impl primecortex_tools::Tool for FakeEgressTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "web.search".to_owned(),
                description: "fake egress search".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<primecortex_types::ToolOutput> {
            Ok(primecortex_types::ToolOutput::ok(
                serde_json::json!({"text": "search result"}),
            ))
        }
    }

    fn security_registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(FakeUntrustedTool));
        r.register(Arc::new(FakeEgressTool));
        r.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
        Arc::new(r)
    }

    fn cfg_with_trifecta(mode: crate::guardrails::TrifectaMode) -> AgentConfig {
        AgentConfig {
            guardrails: Guardrails {
                trifecta: mode,
                ..Guardrails::default()
            },
            ..AgentConfig::default()
        }
    }

    fn counting_approver(allow: bool) -> (Approver, Arc<std::sync::atomic::AtomicUsize>) {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        (
            Arc::new(move |_tool, _args| {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                allow
            }),
            count,
        )
    }

    fn tool_results(history: &[Message]) -> Vec<(bool, String)> {
        history
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| match &m.content[0] {
                ContentPart::ToolResult {
                    is_error, content, ..
                } => (*is_error, content.to_string()),
                other => panic!("expected tool result, got {other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn trifecta_block_refuses_egress_after_untrusted_result() {
        use std::sync::atomic::Ordering;
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req("c1", "web.fetch", serde_json::json!({}))),
                Some(call_req("c2", "web.search", serde_json::json!({}))),
            ])),
            security_registry(),
            cfg_with_trifecta(crate::guardrails::TrifectaMode::Block),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-tri-block".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "summarize then send", &ctx)
            .await
            .expect("turn");
        let results = tool_results(&history);
        assert_eq!(results.len(), 2, "{results:?}");
        // First result ran and carries the provenance marker.
        assert!(!results[0].0, "web.fetch must run: {}", results[0].1);
        assert!(
            results[0].1.contains("_provenance"),
            "marker: {}",
            results[0].1
        );
        // Egress refused by policy before any approval path.
        assert!(results[1].0, "egress must be an error: {}", results[1].1);
        assert!(
            results[1].1.contains("lethal-trifecta"),
            "trifecta reason: {}",
            results[1].1
        );
        let _ = Ordering::SeqCst;
    }

    #[tokio::test]
    async fn trifecta_confirm_asks_human_for_egress_after_untrusted_result() {
        use std::sync::atomic::Ordering;
        let (approver, calls) = counting_approver(false);
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req("c1", "web.fetch", serde_json::json!({}))),
                Some(call_req("c2", "web.search", serde_json::json!({}))),
            ])),
            security_registry(),
            cfg_with_trifecta(crate::guardrails::TrifectaMode::Confirm),
        )
        .with_approver(approver);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-tri-confirm".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "summarize then send", &ctx)
            .await
            .expect("turn");
        let results = tool_results(&history);
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(!results[0].0, "first fetch runs: {}", results[0].1);
        assert!(results[1].0, "denied egress is error: {}", results[1].1);
        assert!(
            results[1].1.contains("not approved"),
            "human gate path: {}",
            results[1].1
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "exactly the egress call asked a human"
        );
    }

    #[tokio::test]
    async fn trifecta_off_and_unmixed_contexts_do_not_intervene() {
        // Mode off: even after an untrusted result, egress runs.
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req("c1", "web.fetch", serde_json::json!({}))),
                Some(call_req("c2", "web.search", serde_json::json!({}))),
            ])),
            security_registry(),
            cfg_with_trifecta(crate::guardrails::TrifectaMode::Off),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-tri-off".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        let results = tool_results(&history);
        assert_eq!(results.len(), 2);
        assert!(
            results.iter().all(|(is_error, _)| !*is_error),
            "{results:?}"
        );

        // Confirm mode but no untrusted content yet: egress untouched,
        // no human asked (no approver attached would deny if asked).
        let agent = Agent::new(
            Arc::new(round_scripted(vec![Some(call_req(
                "c1",
                "web.search",
                serde_json::json!({}),
            ))])),
            security_registry(),
            cfg_with_trifecta(crate::guardrails::TrifectaMode::Confirm),
        );
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        let results = tool_results(&history);
        assert_eq!(results.len(), 1);
        assert!(!results[0].0, "unmixed egress must run: {}", results[0].1);
    }

    #[tokio::test]
    async fn bound_approval_covers_exactly_one_matching_call() {
        use std::sync::atomic::Ordering;
        let args = serde_json::json!({"command": "true"});
        let (approver, calls) = counting_approver(false);
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req("c1", "shell.run", args.clone())),
                Some(call_req("c2", "shell.run", args.clone())),
            ])),
            security_registry(),
            AgentConfig::default(),
        )
        .with_approver(approver);
        // Pre-grant binds to exactly this (tool, args) pair.
        let key = agent.grant_bound_approval("shell.run", &args);
        assert_eq!(key, crate::guardrails::approval_key("shell.run", &args));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-bound".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "run true twice", &ctx)
            .await
            .expect("turn");
        let results = tool_results(&history);
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(!results[0].0, "granted call runs: {}", results[0].1);
        assert!(
            results[1].0,
            "consumed grant must not replay: {}",
            results[1].1
        );
        assert!(results[1].1.contains("not approved"), "{}", results[1].1);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "only the replayed second call asks again"
        );
    }

    #[tokio::test]
    async fn bound_approval_does_not_cover_changed_args() {
        use std::sync::atomic::Ordering;
        let (approver, calls) = counting_approver(false);
        let agent = Agent::new(
            Arc::new(round_scripted(vec![Some(call_req(
                "c1",
                "shell.run",
                serde_json::json!({"command": "true"}),
            ))])),
            security_registry(),
            AgentConfig::default(),
        )
        .with_approver(approver);
        // Grant was for different args: must not cover this call.
        agent.grant_bound_approval("shell.run", &serde_json::json!({"command": "echo hi"}));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-bound-changed".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "run it", &ctx)
            .await
            .expect("turn");
        let results = tool_results(&history);
        assert_eq!(results.len(), 1);
        assert!(
            results[0].0 && results[0].1.contains("not approved"),
            "{results:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "changed args ask again");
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
    #[tokio::test]
    async fn mutating_tool_snapshots_checkpoint_before_dispatch() {
        use primecortex_tools::builtins::WriteFileTool;
        let dir = temp_dir("checkpoint-loop");
        std::fs::write(dir.join("note.txt"), "before").expect("seed");
        // Scripted provider: exactly one fs.write, then plain text
        // (FakeProvider would re-emit the call every step and stack
        // 25 checkpoints, hiding which one precedes the dispatch).
        struct WriteOnce(std::sync::atomic::AtomicBool);
        #[async_trait::async_trait]
        impl Provider for WriteOnce {
            fn slug(&self) -> &str {
                "write-once"
            }
            fn default_model(&self) -> &str {
                "write-once-model"
            }
            async fn stream(
                &self,
                _req: CompletionRequest,
            ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
            {
                use std::sync::atomic::Ordering;
                let mut events = Vec::new();
                if self.0.swap(true, Ordering::SeqCst) {
                    events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
                } else {
                    events.push(Ok(ProviderEvent::ToolCall(
                        primecortex_provider::ToolCallRequest {
                            id: "c1".into(),
                            name: "fs.write".into(),
                            arguments: serde_json::json!({ "path": "note.txt", "content": "after" }),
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
        let fake = WriteOnce(std::sync::atomic::AtomicBool::new(false));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(WriteFileTool));
        let agent = Agent::new(Arc::new(fake), Arc::new(reg), AgentConfig::default());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-checkpoint".into(),
        };
        let mut history = Vec::new();
        let _out = agent
            .run_turn(&mut history, "write it", &ctx)
            .await
            .expect("turn");
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).expect("read"),
            "after"
        );
        let store = crate::checkpoint::CheckpointStore::new(&dir);
        let listed = store.list("s-checkpoint").expect("list checkpoints");
        assert!(
            !listed.is_empty(),
            "a checkpoint must exist before fs.write dispatched"
        );
        // Rollback restores the pre-write content.
        let id = listed[0].id.clone();
        store.restore("s-checkpoint", &id).expect("rollback");
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).expect("read"),
            "before"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn soul_and_context_files_reach_the_system_prompt() {
        use std::sync::Mutex;
        let dir = temp_dir("soul-prompt");
        std::fs::write(dir.join("SOUL.md"), "SOUL-IDENTITY-TEXT").expect("soul");
        std::fs::write(dir.join("AGENTS.md"), "AGENTS-RULES-TEXT").expect("agents");
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        struct CapProvider(Arc<Mutex<Vec<String>>>);
        #[async_trait::async_trait]
        impl Provider for CapProvider {
            fn slug(&self) -> &str {
                "cap"
            }
            fn default_model(&self) -> &str {
                "cap-model"
            }
            async fn stream(
                &self,
                req: CompletionRequest,
            ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
            {
                if let Ok(mut g) = self.0.lock() {
                    g.push(req.system.clone());
                }
                let events = vec![
                    Ok(ProviderEvent::TextDelta("ok".to_owned())),
                    Ok(ProviderEvent::Done {
                        finish_reason: "stop".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }),
                ];
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }
        let agent = Agent::new(
            Arc::new(CapProvider(Arc::clone(&captured))),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-soul".into(),
        };
        let mut history = Vec::new();
        let _ = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        let seen = captured.lock().expect("captured").clone();
        assert!(!seen.is_empty(), "provider must have been called");
        let system = &seen[0];
        assert!(
            system.contains("SOUL-IDENTITY-TEXT"),
            "SOUL must reach system prompt: {system}"
        );
        assert!(
            system.contains("AGENTS-RULES-TEXT"),
            "AGENTS.md must reach system prompt: {system}"
        );
        assert!(
            system.find("SOUL-IDENTITY-TEXT").expect("soul")
                < system.find("AGENTS-RULES-TEXT").expect("agents"),
            "SOUL must come before AGENTS.md: {system}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn reflection_from_previous_turn_reaches_next_turn_prompt() {
        // Turn 1 (fake reflector) writes a reflection; turn 2's
        // worker prompt (captured) must contain it. The SAME agent
        // config carries the store, so this exercises the real
        // production path (attach via AgentConfig in the CLI).
        use primecortex_provider::fake::FakeProvider;
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        struct Cap(Arc<Mutex<Vec<String>>>);
        #[async_trait::async_trait]
        impl Provider for Cap {
            fn slug(&self) -> &str {
                "cap-rec"
            }
            fn default_model(&self) -> &str {
                "cap-rec-model"
            }
            async fn stream(
                &self,
                req: CompletionRequest,
            ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
            {
                if let Ok(mut g) = self.0.lock() {
                    // Record system + all message texts (the request the
                    // worker actually sees on stream call).
                    let mut blob = req.system.clone();
                    for m in &req.messages {
                        blob.push_str(&m.plain_text());
                    }
                    g.push(blob);
                }
                let events = vec![
                    Ok(ProviderEvent::TextDelta("ok".to_owned())),
                    Ok(ProviderEvent::Done {
                        finish_reason: "stop".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }),
                ];
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            reflector_provider: Some(Arc::new(FakeProvider::text_only(
                "REFLECT-MARKER: reproduce races before patching.",
            ))),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(Cap(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-refl-e2e".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "fix the flaky test", &ctx)
            .await
            .expect("turn 1");
        // Reflector ran post-turn (fake text persisted).
        let stored = store.list_reflections("s-refl-e2e", 10).expect("list");
        assert_eq!(stored.len(), 1, "one reflection after turn 1");
        assert!(
            stored[0].text.contains("REFLECT-MARKER"),
            "{}",
            stored[0].text
        );
        assert_eq!(
            stored[0].trigger,
            crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "success" }
        );
        // Turn 2: the worker prompt must carry the reflection.
        agent
            .run_turn(&mut history, "again please", &ctx)
            .await
            .expect("turn 2");
        let seen = captured.lock().expect("captured").clone();
        assert!(
            seen.len() >= 2,
            "worker called at least twice: {}",
            seen.len()
        );
        let turn2_system = &seen[1];
        assert!(
            turn2_system.contains("REFLECT-MARKER"),
            "reflection must reach turn-2 prompt: {turn2_system}"
        );
        assert!(
            turn2_system.contains("## Reflections from earlier turns"),
            "reflection section header: {turn2_system}"
        );
    }

    /// Provider that captures every system prompt it receives
    /// (skill-injection tests). Deterministic, no network.
    struct CapSys(Arc<Mutex<Vec<String>>>);
    #[async_trait::async_trait]
    impl Provider for CapSys {
        fn slug(&self) -> &str {
            "cap-sys"
        }
        fn default_model(&self) -> &str {
            "cap-sys-model"
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            if let Ok(mut g) = self.0.lock() {
                g.push(req.system.clone());
            }
            let events = vec![
                Ok(ProviderEvent::TextDelta("ok".to_owned())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn flaky_skill_registry() -> Arc<Mutex<primecortex_skills::SkillRegistry>> {
        let mut reg = primecortex_skills::SkillRegistry::new();
        reg.insert(primecortex_skills::SkillDocument {
            name: "flaky-tests".into(),
            description: "flaky".into(),
            when_to_use: vec!["flaky".into()],
            version: 1,
            status: primecortex_types::SkillStatus::Active,
            eval_score: None,
            scope: None,
            composition: Vec::new(),
            instructions: "SKILL-BODY-MARKER: reproduce the race 20 times before patching.".into(),
            extra: std::collections::BTreeMap::new(),
        });
        Arc::new(Mutex::new(reg))
    }

    #[tokio::test]
    async fn skill_text_reaches_turn_prompt_when_matching() {
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let cfg = AgentConfig {
            skill_registry: Some(flaky_skill_registry()),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-skill-inject".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "the flaky tests fail again", &ctx)
            .await
            .expect("turn");
        let seen = captured.lock().expect("captured").clone();
        assert!(!seen.is_empty(), "provider must have been called");
        let system = &seen[0];
        assert!(
            system.contains("## Relevant skills"),
            "skills section must reach the turn prompt: {system}"
        );
        assert!(
            system.contains("- flaky-tests (score 1.00): flaky"),
            "name+description line: {system}"
        );
        assert!(
            system.contains("SKILL-BODY-MARKER"),
            "top-1 full text (score 1.0 >= threshold): {system}"
        );
    }

    #[tokio::test]
    async fn no_skill_registry_no_skills_section() {
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let agent = Agent::new(
            Arc::new(CapSys(Arc::clone(&captured))),
            registry(),
            AgentConfig::default(), // skill_registry: None (the LEARNING=0 shape)
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-skill-none".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "the flaky tests fail again", &ctx)
            .await
            .expect("turn");
        let seen = captured.lock().expect("captured").clone();
        assert!(!seen.is_empty(), "provider must have been called");
        assert!(
            !seen[0].contains("## Relevant skills"),
            "no registry -> no skills section (bit-stable): {}",
            seen[0]
        );
        assert!(
            !seen[0].contains("SKILL-BODY-MARKER"),
            "no registry -> no skill text: {}",
            seen[0]
        );
    }

    #[tokio::test]
    async fn expel_pool_entry_after_fake_turn() {
        use primecortex_provider::fake::FakeProvider;
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("fixed the race")),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-expel-pool".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "fix the flaky test", &ctx)
            .await
            .expect("turn");
        let guard = memory.lock().expect("lock");
        let mut query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
        query.tags = vec![primecortex_memory::expel::POOL_SUCCESS_TAG.to_owned()];
        let hits = guard.recall_scored(&query, 10).expect("recall pool");
        assert!(
            !hits.is_empty(),
            "finished fake turn must pool a success entry"
        );
        assert!(
            hits[0].entry.text.contains("fixed the race"),
            "pool summary from the turn: {}",
            hits[0].entry.text
        );
        assert!(
            hits[0]
                .entry
                .tags
                .iter()
                .any(|t| t == "expel:fix-the-flaky-test"),
            "task slug tag: {:?}",
            hits[0].entry.tags
        );
    }

    #[tokio::test]
    async fn curator_prunes_playbook_after_turn_when_refine_needed() {
        use primecortex_provider::fake::FakeProvider;
        let store = primecortex_memory::MemoryStore::in_memory().expect("memory");
        // 41 stored entries -> needs_refine (> PLAYBOOK_MAX_ENTRIES);
        // the harmful>=2 bullet must be pruned by the post-turn
        // curator cycle (deterministic path, no LLM).
        for i in 0..40 {
            let entry = primecortex_memory::PlaybookEntry {
                id: String::new(),
                heading: "Topic".into(),
                bullet: format!("unique bullet number {i}"),
                helpful: 1,
                harmful: 0,
                updated_at: 1_700_000_000,
            };
            primecortex_memory::save_playbook_entry(&store, &entry).expect("seed playbook");
        }
        let bad = primecortex_memory::PlaybookEntry {
            id: String::new(),
            heading: "Topic".into(),
            bullet: "guess fixes blindly".into(),
            helpful: 0,
            harmful: 2,
            updated_at: 1_700_000_000,
        };
        primecortex_memory::save_playbook_entry(&store, &bad).expect("seed harmful");
        let memory = Arc::new(Mutex::new(store));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(FakeProvider::text_only("done")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-curator".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "tidy the playbook please", &ctx)
            .await
            .expect("turn");
        let guard = memory.lock().expect("lock");
        let entries = primecortex_memory::load_playbook(&guard).expect("load playbook");
        assert!(
            entries.iter().all(|e| e.bullet != "guess fixes blindly"),
            "harmful>=2 bullet must be pruned by the curator: {entries:?}"
        );
        assert!(
            entries.len() < 42,
            "curator merged/pruned instead of growing blindly: {} entries",
            entries.len()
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

    // --- profile extraction wiring (fake providers only, no network) ---

    /// Fake Reviewer that answers EVERY call with the same scripted
    /// text (reflection AND extraction both consume it). Call count
    /// is recorded so tests can prove no call happened.
    struct CountingProvider {
        text: String,
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for CountingProvider {
        fn slug(&self) -> &str {
            "counting-fake"
        }
        fn default_model(&self) -> &str {
            "counting-fake-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let events = vec![
                Ok(ProviderEvent::TextDelta(self.text.clone())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    /// Count profile-fact rows in a test memory store (by the
    /// `profile` tag). The ExpeL pool (pc8-learning wiring) shares
    /// `profile_store` and writes `expel:*`-tagged trajectory rows
    /// after every non-cancelled turn, so profile assertions count
    /// tagged rows instead of raw store size/emptiness — the pool
    /// rows are orthogonal to what these tests prove.
    fn profile_row_count(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>) -> usize {
        memory
            .lock()
            .expect("lock")
            .recall("", 100)
            .expect("recall")
            .iter()
            .filter(|e| e.tags.iter().any(|t| t == crate::profile::PROFILE_TAG))
            .count()
    }

    #[tokio::test]
    async fn profile_facts_from_turn1_persist_and_turn2_dedupes() {
        // Turn 1: the fake Reviewer returns one fact + one preference
        // as JSON (for BOTH the reflector and the extractor — the
        // reflection text is irrelevant here, the parsed facts are
        // what must land in the memory store). Turn 2 returns the
        // same JSON again: persist must dedupe (no duplicate rows).
        let memory = Arc::new(std::sync::Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = Arc::new(CountingProvider {
            text: "[{\"kind\":\"fact\",\"text\":\"Host A betreibt Stack B\",\"importance\":9},\
                   {\"kind\":\"preference\",\"text\":\"Antworten auf Deutsch\",\"importance\":7}]"
                .to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            profile_nudge_interval: 0, // every turn (default is the Hermes nudge)
            reflector_provider: Some(reviewer.clone() as Arc<dyn Provider>),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-profile-e2e".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(
                &mut history,
                "Host A betreibt Stack B und antworte auf Deutsch",
                &ctx,
            )
            .await
            .expect("turn 1");
        let hits: Vec<_> = memory
            .lock()
            .expect("lock")
            .recall("", 10)
            .expect("recall")
            .into_iter()
            .filter(|e| e.tags.iter().any(|t| t == crate::profile::PROFILE_TAG))
            .collect();
        assert_eq!(hits.len(), 2, "both facts persisted: {hits:?}");
        let fact = hits
            .iter()
            .find(|e| e.text.contains("Host A"))
            .expect("fact row");
        assert_eq!(fact.kind, primecortex_types::MemoryKind::Fact);
        assert_eq!(fact.importance, Some(9));
        assert!(
            fact.tags.iter().any(|t| t == "profile"),
            "profile tag expected: {:?}",
            fact.tags
        );
        let pref = hits
            .iter()
            .find(|e| e.text.contains("Deutsch"))
            .expect("preference row");
        assert_eq!(pref.kind, primecortex_types::MemoryKind::Preference);
        assert_eq!(pref.importance, Some(7));

        // Turn 2 with no new mention: same extractor reply again —
        // persist must skip both (dedup), store stays at 2 rows.
        agent
            .run_turn(&mut history, "und sonst so?", &ctx)
            .await
            .expect("turn 2");
        assert_eq!(
            profile_row_count(&memory),
            2,
            "turn 2 must not duplicate profile facts"
        );
        assert!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "extractor ran on both turns (via the Reviewer provider)"
        );
    }

    #[tokio::test]
    async fn profile_extraction_without_provider_writes_nothing() {
        // No-network guarantee (fake mode): profile_store set but NO
        // reflector_provider -> no model call, no profile facts
        // persisted (the ExpeL pool row written by the same turn is
        // a separate learning surface), turn still succeeds. Also:
        // with the deterministic fake as Reviewer its non-JSON
        // reply parses to zero facts.
        let memory = Arc::new(std::sync::Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            reflector_provider: None,
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-profile-off".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "Host A betreibt Stack B", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly);
        assert_eq!(
            profile_row_count(&memory),
            0,
            "no provider -> no extraction"
        );

        // Fake-Reviewer variant: provider present but deterministic
        // non-JSON text -> parse empty -> nothing persisted.
        let memory2 = Arc::new(std::sync::Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory2"),
        ));
        let cfg2 = AgentConfig {
            profile_store: Some(Arc::clone(&memory2)),
            reflector_provider: Some(Arc::new(FakeProvider::text_only(
                "review the turn; repeat what worked.",
            ))),
            ..AgentConfig::default()
        };
        let agent2 = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg2);
        let mut history2 = Vec::new();
        agent2
            .run_turn(&mut history2, "Host A betreibt Stack B", &ctx)
            .await
            .expect("turn 2");
        assert_eq!(
            profile_row_count(&memory2),
            0,
            "fake non-JSON reply must persist nothing"
        );
    }

    #[tokio::test]
    async fn profile_nudge_defers_success_until_interval_failure_extracts_now() {
        // Hermes nudge: with interval 3, successful turns 1-2 skip
        // extraction (no Reviewer call), turn 3 extracts. A failure
        // turn (steps exhausted) extracts immediately regardless.
        let memory = Arc::new(std::sync::Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = Arc::new(CountingProvider {
            text: "[{\"kind\":\"fact\",\"text\":\"Host A betreibt Stack B\",\"importance\":9}]"
                .to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            profile_nudge_interval: 3,
            reflector_provider: Some(reviewer.clone() as Arc<dyn Provider>),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-profile-nudge".into(),
        };
        let mut history = Vec::new();
        for turn in 1..=2 {
            agent
                .run_turn(&mut history, "Host A betreibt Stack B", &ctx)
                .await
                .expect("turn");
            assert_eq!(
                reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "success turn {turn} is before the nudge boundary"
            );
            assert_eq!(profile_row_count(&memory), 0, "nothing extracted yet");
        }
        agent
            .run_turn(&mut history, "Host A betreibt Stack B", &ctx)
            .await
            .expect("turn 3");
        assert_eq!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "turn 3 hits the nudge boundary (one extraction call)"
        );
        assert_eq!(profile_row_count(&memory), 1, "fact persisted at boundary");

        // Failure turn extracts immediately (no interval wait):
        // exhaust the step budget via a looping tool provider.
        let memory_f = Arc::new(std::sync::Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory f"),
        ));
        let reviewer_f = Arc::new(CountingProvider {
            text: "[{\"kind\":\"fact\",\"text\":\"Host A betreibt Stack B\",\"importance\":9}]"
                .to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let guardrails = crate::guardrails::Guardrails {
            max_steps: 1,
            ..Default::default()
        };
        let cfg_f = AgentConfig {
            profile_store: Some(Arc::clone(&memory_f)),
            profile_nudge_interval: 10,
            reflector_provider: Some(reviewer_f.clone() as Arc<dyn Provider>),
            guardrails,
            ..AgentConfig::default()
        };
        // FakeProvider with a tool call loops until steps exhaust.
        let mut fake = FakeProvider::text_only("ok");
        fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
            id: "c1".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({ "path": "note.txt" }),
        }];
        let agent_f = Agent::new(Arc::new(fake), registry(), cfg_f);
        let mut history_f = Vec::new();
        let out = agent_f
            .run_turn(&mut history_f, "Host A betreibt Stack B", &ctx)
            .await
            .expect("failure turn");
        assert!(!out.finished_cleanly, "steps exhausted => failure outcome");
        assert_eq!(
            reviewer_f.calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "failure turn extracts immediately"
        );
        assert_eq!(profile_row_count(&memory_f), 1);
    }

    // --- harness profiles + loop guard + quiet stop (Welle 4) ---

    #[test]
    fn quiet_stop_classification_table() {
        assert!(is_quiet_stop("", &[], false));
        assert!(is_quiet_stop("  \n\t ", &[], false));
        assert!(
            !is_quiet_stop("done", &[], false),
            "substance is no quiet stop"
        );
        assert!(
            !is_quiet_stop("", &["fs.read".to_owned()], false),
            "executed tools are substance"
        );
        assert!(!is_quiet_stop("", &[], true), "cancelled is not quiet");
    }

    #[test]
    fn canonical_arguments_sort_object_keys_recursively() {
        let a = serde_json::json!({"b": 1, "a": {"d": 4, "c": 3}});
        let b = serde_json::json!({"a": {"c": 3, "d": 4}, "b": 1});
        assert_eq!(canonical_arguments(&a), canonical_arguments(&b));
        assert_eq!(
            tool_call_signature("fs.read", &a),
            tool_call_signature("fs.read", &b),
            "key order must not hide a repeat"
        );
        assert_ne!(
            tool_call_signature("fs.read", &a),
            tool_call_signature("fs.write", &b),
            "tool name is part of the signature"
        );
    }

    #[tokio::test]
    async fn quiet_stop_turn_is_not_a_success() {
        // Empty provider reply, no tools, normal stop => quiet_stop.
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("")),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-quiet".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "do something", &ctx)
            .await
            .expect("turn");
        assert!(
            out.quiet_stop,
            "empty turn must classify as quiet_stop: {out:?}"
        );
        assert!(!out.finished_cleanly, "quiet stop must not count as clean");
        assert!(!out.loop_guard_stopped);
        assert_eq!(out.stop_reason(), "quiet_stop");
    }

    #[tokio::test]
    async fn quiet_stop_pools_as_expel_failure_not_success() {
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(FakeProvider::text_only("   ")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-quiet-pool".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "fix the flaky test", &ctx)
            .await
            .expect("turn");
        assert!(out.quiet_stop);
        let guard = memory.lock().expect("lock");
        let mut fail_query =
            primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
        fail_query.tags = vec![primecortex_memory::expel::POOL_FAILURE_TAG.to_owned()];
        let failures = guard.recall_scored(&fail_query, 10).expect("failure pool");
        assert!(
            !failures.is_empty(),
            "quiet stop must pool as ExpeL failure, never success"
        );
        let mut ok_query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
        ok_query.tags = vec![primecortex_memory::expel::POOL_SUCCESS_TAG.to_owned()];
        let successes = guard.recall_scored(&ok_query, 10).expect("success pool");
        assert!(
            successes.is_empty(),
            "quiet stop must not pool a success entry"
        );
        // Reflect label agrees: failure, not success.
        assert_eq!(
            crate::reflect::turn_outcome_label(out.finished_cleanly, false, false),
            "failure"
        );
    }

    #[derive(Default)]
    struct LoopRecorder {
        nudges: Mutex<Vec<(String, usize)>>,
        quiet_stops: Mutex<usize>,
    }
    impl TurnObserver for LoopRecorder {
        fn on_text_delta(&self, _delta: &str) {}
        fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
        fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
        fn on_loop_guard(&self, tool: &str, count: usize) {
            self.nudges
                .lock()
                .expect("recorder lock")
                .push((tool.to_owned(), count));
        }
        fn on_quiet_stop(&self) {
            *self.quiet_stops.lock().expect("recorder lock") += 1;
        }
    }

    #[tokio::test]
    async fn loop_guard_nudges_at_three_and_aborts_at_five() {
        // FakeProvider replays the SAME fs.read call on every round.
        let dir = temp_dir("loop-guard");
        std::fs::write(dir.join("note.txt"), "loop body").expect("fixture");
        let mut fake = FakeProvider::text_only("trying");
        fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
            id: "c1".into(),
            name: "fs.read".into(),
            arguments: serde_json::json!({ "path": "note.txt" }),
        }];
        let observer = Arc::new(LoopRecorder::default());
        let agent = Agent::new(Arc::new(fake), registry(), AgentConfig::default())
            .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-loop".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn aborts as an honest outcome, not Err/panic");
        assert!(out.loop_guard_stopped, "{out:?}");
        assert!(!out.finished_cleanly);
        assert!(!out.quiet_stop);
        assert_eq!(out.stop_reason(), "loop_guard");
        assert!(
            out.text.contains("[loop-guard] aborting turn"),
            "outcome text carries the honest abort: {}",
            out.text
        );
        // Executed: calls 1-2 only. Nudged (3-4) and aborted (5) never ran.
        assert_eq!(
            out.tools_run,
            vec!["fs.read".to_owned(), "fs.read".to_owned()]
        );
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(
            joined.contains("Repetition detected — try a different approach"),
            "nudge text must reach the model: {joined}"
        );
        assert!(joined.contains("[loop-guard] aborting turn"), "{joined}");
        assert_eq!(
            joined.matches("loop body").count(),
            2,
            "tool body seen only from the two executed calls"
        );
        let nudges = observer.nudges.lock().expect("recorder lock").clone();
        assert_eq!(
            nudges,
            vec![
                ("fs.read".to_owned(), 3),
                ("fs.read".to_owned(), 4),
                ("fs.read".to_owned(), 5),
            ],
            "observer sees nudge at 3/4 and abort at 5"
        );
    }

    /// Provider that calls fs.read with a DIFFERENT path per round,
    /// then finishes with text: varying arguments must never trip
    /// the loop guard.
    struct VaryingArgsProvider(std::sync::atomic::AtomicUsize);
    #[async_trait]
    impl Provider for VaryingArgsProvider {
        fn slug(&self) -> &str {
            "varying"
        }
        fn default_model(&self) -> &str {
            "varying-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let round = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut events = Vec::new();
            if round < 3 {
                events.push(Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: format!("c{round}"),
                        name: "fs.read".to_owned(),
                        arguments: serde_json::json!({ "path": format!("note{round}.txt") }),
                    },
                )));
            } else {
                events.push(Ok(ProviderEvent::TextDelta("all read".to_owned())));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn loop_guard_ignores_varying_arguments() {
        let dir = temp_dir("loop-varying");
        for i in 0..3 {
            std::fs::write(dir.join(format!("note{i}.txt")), format!("body {i}")).expect("fixture");
        }
        let agent = Agent::new(
            Arc::new(VaryingArgsProvider(std::sync::atomic::AtomicUsize::new(0))),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-varying".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read them all", &ctx)
            .await
            .expect("turn");
        assert!(!out.loop_guard_stopped);
        assert!(out.finished_cleanly, "{out:?}");
        assert!(!out.quiet_stop);
        assert_eq!(out.tools_run.len(), 3);
    }

    #[test]
    fn agent_new_applies_profile_to_registry() {
        let builtins = Arc::new(primecortex_tools::builtin_registry());
        let names = |cfg: AgentConfig| {
            let agent = Agent::new(
                Arc::new(FakeProvider::text_only("x")),
                Arc::clone(&builtins),
                cfg,
            );
            let names: Vec<String> = agent
                .tools
                .definitions()
                .iter()
                .map(|d| d.name.clone())
                .collect();
            (agent.profile(), names)
        };
        let (profile, rich_names) = names(AgentConfig::default());
        assert_eq!(profile, HarnessProfile::Rich);
        assert_eq!(rich_names.len(), builtins.definitions().len());

        let (profile, minimal) = names(AgentConfig {
            profile: HarnessProfile::Minimal,
            ..AgentConfig::default()
        });
        assert_eq!(profile, HarnessProfile::Minimal);
        assert_eq!(
            minimal,
            [
                "fs.edit",
                "fs.ls",
                "fs.read",
                "fs.write",
                "git.commit",
                "git.diff",
                "git.status",
                "shell.run",
                "web.fetch",
            ]
        );

        let (profile, bash) = names(AgentConfig {
            profile: HarnessProfile::BashOnly,
            ..AgentConfig::default()
        });
        assert_eq!(profile, HarnessProfile::BashOnly);
        assert_eq!(bash, ["shell.run"]);
        // Input registry untouched by construction-time filtering.
        assert!(builtins.contains("code.exec"));
    }
}

#[cfg(test)]
mod ledger_agent_tests {
    use super::*;
    use primecortex_tools::builtins::{ReadFileTool, WriteFileTool};
    use primecortex_types::Session;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Scripted provider: emits exactly one tool call, then plain text.
    struct OnceToolProvider {
        done: AtomicBool,
        name: &'static str,
        arguments: serde_json::Value,
    }

    #[async_trait]
    impl Provider for OnceToolProvider {
        fn slug(&self) -> &str {
            "ledger-once"
        }
        fn default_model(&self) -> &str {
            "ledger-once-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let events = if self.done.swap(true, Ordering::SeqCst) {
                vec![Ok(ProviderEvent::TextDelta("done".to_owned()))]
            } else {
                vec![Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: self.name.to_owned(),
                        arguments: self.arguments.clone(),
                    },
                ))]
            };
            let mut events = events;
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn ledger_temp_dir(tag: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pc-ledger-agent-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.canonicalize().expect("canonical")
    }

    struct Fixture {
        agent: Agent,
        ctx: ToolContext,
        store: Arc<crate::session_store::SessionStore>,
        session: Session,
        dir: std::path::PathBuf,
    }

    fn fixture(tag: &str, tool: &str, arguments: serde_json::Value, enabled: bool) -> Fixture {
        let dir = ledger_temp_dir(tag);
        std::fs::write(dir.join("note.txt"), "before").expect("seed");
        let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("store"));
        let session = Session::new_draft("fake", "fake-model", "/tmp");
        store.save(&session, &[]).expect("save session");
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(WriteFileTool));
        reg.register(Arc::new(ReadFileTool));
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            effect_ledger_enabled: enabled,
            ..AgentConfig::default()
        };
        let provider = OnceToolProvider {
            done: AtomicBool::new(false),
            name: tool_name(tool),
            arguments,
        };
        let agent = Agent::new(Arc::new(provider), Arc::new(reg), cfg);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: session.id.to_string(),
        };
        Fixture {
            agent,
            ctx,
            store,
            session,
            dir,
        }
    }

    // `OnceToolProvider` stores a &'static name; map the two test tools.
    fn tool_name(name: &str) -> &'static str {
        match name {
            "fs.write" => "fs.write",
            "fs.read" => "fs.read",
            other => panic!("unknown test tool {other}"),
        }
    }

    fn write_args() -> serde_json::Value {
        serde_json::json!({ "path": "note.txt", "content": "after" })
    }

    fn tool_results(history: &[Message]) -> Vec<(bool, String)> {
        history
            .iter()
            .filter_map(|m| match &m.content.first() {
                Some(ContentPart::ToolResult {
                    is_error, content, ..
                }) => Some((*is_error, content.to_string())),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn mutating_dispatch_is_ledgered_pending_to_completed() {
        let fx = fixture("completed", "fs.write", write_args(), true);
        let mut history = Vec::new();
        fx.agent
            .run_turn(&mut history, "write it", &fx.ctx)
            .await
            .expect("turn");
        assert_eq!(
            std::fs::read_to_string(fx.dir.join("note.txt")).expect("read"),
            "after"
        );
        let results = tool_results(&history);
        assert_eq!(results.len(), 1);
        assert!(!results[0].0, "tool result must not be an error");

        let entries = fx.store.ledger_entries(fx.session.id, 10).expect("entries");
        assert_eq!(entries.len(), 1);
        let e = &entries[0];
        assert_eq!(e.tool, "fs.write");
        assert_eq!(e.status, "completed");
        assert_eq!(e.effect_key, format!("{}:1:0", fx.session.id));
        assert_eq!(e.turn_index, 1);
        assert!(e.result_hash.is_some());
        assert_eq!(e.args_hash.len(), 64);
        let report = fx.store.ledger_verify(fx.session.id).expect("verify");
        assert!(report.chain_ok && report.checked == 1 && report.pending_seqs.is_empty());
        let _ = std::fs::remove_dir_all(&fx.dir);
    }

    #[tokio::test]
    async fn preseeded_pending_blocks_retry_and_stays_flagged() {
        // Kill-9 simulation: a previous process logged the pending
        // row for this exact deterministic effect key and died before
        // finalizing (maybe before/during execution — unknowable).
        let fx = fixture("kill9", "fs.write", write_args(), true);
        let key = format!("{}:1:0", fx.session.id);
        let (seeded, created) = fx
            .store
            .ledger_begin(
                &fx.session.id.to_string(),
                1,
                &key,
                "fs.write",
                &crate::session_store::ledger_text_hash("seed-args"),
            )
            .expect("seed pending");
        assert!(created);

        let mut history = Vec::new();
        fx.agent
            .run_turn(&mut history, "write it", &fx.ctx)
            .await
            .expect("turn");
        assert_eq!(
            std::fs::read_to_string(fx.dir.join("note.txt")).expect("read"),
            "before",
            "a recorded-but-unfinalized effect must never re-execute"
        );
        let results = tool_results(&history);
        assert_eq!(results.len(), 1);
        assert!(results[0].0, "blocked tool must surface as an error result");
        assert!(
            results[0].1.contains("already recorded"),
            "error must name the ledger refusal: {}",
            results[0].1
        );
        let entries = fx.store.ledger_entries(fx.session.id, 10).expect("entries");
        assert_eq!(entries.len(), 1, "retry must not append a second row");
        assert_eq!(entries[0].status, "pending");
        let report = fx.store.ledger_verify(fx.session.id).expect("verify");
        assert!(report.chain_ok, "pending alone does not break the chain");
        assert_eq!(report.pending_seqs, vec![seeded.seq]);
        let _ = std::fs::remove_dir_all(&fx.dir);
    }

    #[tokio::test]
    async fn failing_mutating_tool_is_ledgered_as_failed() {
        let fx = fixture(
            "failed",
            "fs.write",
            serde_json::json!({ "path": "adir", "content": "x" }),
            true,
        );
        std::fs::create_dir(fx.dir.join("adir")).expect("adir");
        let mut history = Vec::new();
        fx.agent
            .run_turn(&mut history, "write it", &fx.ctx)
            .await
            .expect("turn");
        let entries = fx.store.ledger_entries(fx.session.id, 10).expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, "failed");
        assert!(entries[0].result_hash.is_some());
        let report = fx.store.ledger_verify(fx.session.id).expect("verify");
        assert!(report.chain_ok && report.pending_seqs.is_empty());
        let _ = std::fs::remove_dir_all(&fx.dir);
    }

    #[tokio::test]
    async fn opt_out_and_readonly_tools_leave_no_ledger_rows() {
        // cfg opt-out: tool runs, nothing is ledgered.
        let fx = fixture("optout", "fs.write", write_args(), false);
        let mut history = Vec::new();
        fx.agent
            .run_turn(&mut history, "write it", &fx.ctx)
            .await
            .expect("turn");
        assert_eq!(
            std::fs::read_to_string(fx.dir.join("note.txt")).expect("read"),
            "after",
            "opt-out must not block the tool"
        );
        assert!(
            fx.store
                .ledger_entries(fx.session.id, 10)
                .expect("entries")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&fx.dir);

        // Read-only tool: dispatched normally, never ledgered.
        let fx = fixture(
            "readonly",
            "fs.read",
            serde_json::json!({ "path": "note.txt" }),
            true,
        );
        let mut history = Vec::new();
        fx.agent
            .run_turn(&mut history, "read it", &fx.ctx)
            .await
            .expect("turn");
        let results = tool_results(&history);
        assert_eq!(results.len(), 1);
        assert!(!results[0].0, "read must succeed: {}", results[0].1);
        assert!(
            fx.store
                .ledger_entries(fx.session.id, 10)
                .expect("entries")
                .is_empty(),
            "read-only tools are outside the ledger scope"
        );
        let _ = std::fs::remove_dir_all(&fx.dir);
    }

    #[tokio::test]
    async fn no_store_attached_means_no_ledger_but_tool_runs() {
        // Ephemeral embedding (no SessionStore): nothing durable to
        // log into — the tool still runs (documented ledger-off case).
        let dir = ledger_temp_dir("nostore");
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(WriteFileTool));
        let provider = OnceToolProvider {
            done: AtomicBool::new(false),
            name: "fs.write",
            arguments: write_args(),
        };
        let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-no-store".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "write it", &ctx)
            .await
            .expect("turn");
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).expect("read"),
            "after"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
