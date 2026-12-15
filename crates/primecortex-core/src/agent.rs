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
//! Stall detection (Masterplan 2.6, on top of the loop guard):
//! a step makes *progress* when an executed tool brings new
//! information (a read observation — tool, normalized target,
//! result signature — not seen before this turn) or a new effect
//! (a mutating call whose arguments+result signature is new and
//! whose result is not an explicitly empty diff). After
//! [`crate::guardrails::STALL_NO_PROGRESS_STEPS`] consecutive
//! no-progress steps, or after
//! [`crate::guardrails::STALL_IDENTICAL_ERRORS`] identical
//! normalized errors inside one no-progress window, the turn is
//! stalled: the model receives ONE explicit replan nudge appended
//! to the step's last tool result. If it still makes no progress
//! (a second stall trigger), the turn aborts honestly with
//! `stall_aborted: true` / `stop_reason() == "stall_aborted"` and
//! `finished_cleanly: false`. The identical-call loop guard above
//! runs first in every batch and is unchanged; loop-guard nudges
//! never count toward the stall error streak. Limits: pure
//! thinking, wall-clock waits and non-deterministic tool results
//! (timestamps/ids always look "new") are invisible to this
//! progress definition — see the tracker docs.
//!
//! Stall modes (Opus Runde 3, Punkt 3): `PRIMECORTEX_STALL_MODE`
//! selects `active` (default, the behaviour above) or `shadow`.
//! In shadow mode a stall trigger neither nudges nor aborts: the
//! would-be nudge/abort is reported via
//! [`TurnObserver::on_stall_shadow`] and the additive
//! `stall_would_nudge` / `stall_would_abort` fields on
//! [`TurnOutcome`], and the turn runs on — so false aborts
//! (`would_abort` on a turn that finishes verified-successfully)
//! become measurable before aborts are trusted. Proof runs must
//! use shadow until shadow data is green. Read observations are
//! range-inclusive (an `offset`/`range`/line-range argument
//! distinguishes slices, so chunked reads are progress), steps in
//! which an executed tool ran ≥
//! [`STALL_LONG_TOOL_EXEMPT`] (polling) never count as
//! no-progress, and pure-reasoning (text-only) steps are never
//! judged — they end the turn without reaching the tracker.
//!
//! Parallel read-only dispatch (Masterplan 1.5): read-only calls of
//! one batch (definition `!mutates && !requires_approval`, composed
//! decision Allow) run concurrently in bounded chunks; results land
//! in original batch order and every gate/approval/ledger/checkpoint
//! semantic of the serial path is preserved (see the dispatch site).
//!
//! Quiet stop: a turn that ends (normal stop, no error, not
//! cancelled) with empty/whitespace-only text, no executed tool
//! calls is classified `quiet_stop` — `finished_cleanly` is `false`
//! for it, so reflection/ExpeL pool it as failure, never success.
//!
//! Costly successes (pc12): a verified clean success that still
//! cost real signal — steps over the task-class p50 (or ≥15 without
//! usable history), a recovered tool error, a user correction at
//! turn start, or a loop-guard nudge with a clean finish — distils
//! end-of-episode through the same Reflector path, but persists
//! trigger `costly_success` (see
//! [`crate::reflect::costly_success_reasons`]): the outcome stays
//! success-classified and marked, never pooled as failure.
//! Scoped lesson-store wiring (pc16, Opus Q6.5–Q6.7): with a
//! `profile_store` attached (same SQLite file as the `lessons` table),
//! `task_start` lessons scoped to paths named in the prompt and
//! `task_start`/`first_touch` lessons scoped to the first executed
//! tool call touching a path inject (top-k, ≤400 chars per injection
//! event, ≤1× per scope glob per turn) into the TAIL of the dynamic
//! user suffix — never the stable system prefix — under injection-log
//! kind `lesson`; the first REAL tool failure of a turn (read/grep
//! exploration errors excluded) injects `on_failure` lessons by
//! normalized error signature, ≤1× per (signature, turn). Probation
//! lessons pass a deterministic (session, lesson) hash gate (p=0.5) on
//! EVERY lesson path; withheld pairs log `included = false` shadow
//! rows and must never render. Stale-scope and over-budget lessons
//! likewise log `included = false` (provenance `store:stale` /
//! `store:budget` — `TurnInjection` has no reason column); `force`
//! lessons skip the stale check (pc25, logged `store` when included)
//! but never the budget. Rendered
//! lessons earn `record_injection` attribution at turn end under a
//! strict action-predicate proxy (see `lesson_followed`): touching
//! the triggering path alone never counts as followed. Costly-success
//! reflections distil verified lessons back into the store — except
//! episodes whose mutating calls touched test/verifier files.
//! Verified sub-trajectories (pc27, Opus Runde 6 Q3 step 1): a
//! check that fails, then — after at least one changing call —
//! passes again inside the SAME turn (same check tool + program,
//! pass proven by the tool's own exit signal, never by the model)
//! is mined as a narrow `on_failure` lesson even when the episode
//! as a whole failed: trigger `on_failure`, signature = the first
//! failure's normalized error, scope from the affected paths, text
//! = the changing calls' excerpt (≤600 chars, trace-arm shape).
//! Provenance is `sub_trajectory` with `verified_outcome` still
//! `false` — the whole-episode gate and the turn's own outcome
//! label are unchanged (no success pooling from a sub-pass).
//! Coverage floor: a task family with ≥5 mining attempts and zero
//! verified sub-lessons warns once per qualifying turn on stderr.
//! Lesson store modes + frozen measurements (Opus Runde 3, Punkte
//! 1+5): [`AgentConfig::lesson_store_mode`] gates every lesson path
//! — `Off` injects/attributes/writes nothing (empty-store arm),
//! `ReadOnly` injects from the frozen snapshot but refuses writes
//! and attributes through a frozen read (counters never move),
//! `ReadWrite` (default) is the previous behaviour. Every turn's
//! step facts carry `config_hash` (canonical-JSON SHA-256 over
//! toolset, budgets, stall thresholds, keepalive/verify flags, the
//! frozen p50 override and the lesson-store snapshot hash), and
//! [`AgentConfig::costly_success_p50_override`] freezes the
//! costly-success p50 against history when set.
//! Production holdout (Opus Runde 6 Q4): the
//! [`LessonStoreMode::Holdout`] arm runs retrieval exactly like
//! `ReadWrite` but renders nothing — would-be injections log as
//! shadow rows (`included = false`, provenance `store:shadow`) so
//! the repeat-mistake report can condition on "a relevant lesson
//! existed". Writes/distillation continue in BOTH arms (the store
//! must not be arm-biased). The arm is assigned per session in the
//! session factory by [`assign_holdout_arm`] (hash of
//! session_id + cwd + salt, mod 100 < pct, blocked by project),
//! persisted in `sessions.holdout_arm`, and read back by
//! `SessionStore::holdout_session_inputs` + [`crate::session_store::holdout_report`].
//! NEVER a pure process env: a per-process switch clusters sessions
//! and leaks the arm across them (Opus Q4). Pre-registered decision
//! rules (Opus Q4): H = 50 for the first ~400 sessions, then 20;
//! at n = 200 with CI covering zero — point estimate ≤ 0 (or
//! new-signature rate up > 2 points) turns the learning layer off
//! by default (writes/shadow stay on), a favorable estimate runs
//! to the n needed for 80% power, and an eligible fraction < 15%
//! means fix coverage/retrieval before lesson quality.
//!
//! Defaults while the holdout runs (Opus Runde 7, Q3 — clarified
//! Runde 7 Punkte 2+3): **injection is on ONLY in the treatment
//! (`on`) arm** — the holdout arm renders nothing and logs shadow
//! rows instead, and no env override turns injection on in holdout
//! sessions (an explicit `PRIMECORTEX_LESSON_STORE=off|readonly|
//! holdout` always wins over the draw; see
//! [`LessonStoreMode::Holdout`]). **Lesson writes/mining stay ON in
//! both arms** (they are the data source and must not be
//! arm-biased). **Shadow retrieval logging is ALWAYS on** in both
//! arms (holdout: would-be injections as `store:shadow` rows;
//! treatment: the real `store` rows) — the eligible denominators
//! come from it. **Injection budget: hard cap of ≈ 1.5k estimated
//! tokens per session** ([`INJECTION_BUDGET_TOKENS_PER_SESSION`] =
//! [`MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE`] = 1_500; enforced bound is
//! the 6_000-char planner cap [`MAX_LEARNED_CONTEXT_CHARS`]),
//! limiting the downside of the net-negative scenario. The powered
//! read and the sequential rule itself
//! ([`crate::session_store::holdout_decision`]) are pre-registered
//! in `session_store` — a `Kill` there is the R7 "injection off by
//! default" recommendation ([`crate::session_store::HoldoutDecision::DISABLED_RECOMMENDED`]);
//! do not ship inject-on-by-default to new users until the holdout
//! reads positive.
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
    CompactionConfig, Compactor, GuardrailDecision, HookNotifier, HookVerdict, SessionSink,
};
use futures::StreamExt;
/// Lesson-store mode enum (defined in the memory crate beside the
/// lessons; re-exported here so `AgentConfig` users need one path).
pub use primecortex_memory::lessons::LessonStoreMode;
use primecortex_provider::{
    CompletionRequest, Provider, ProviderEvent, Usage, UsageAccounting, canonical_finish_reason,
    malformed_arguments_detail,
};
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
mod after_turn;
mod approval;
mod config;
mod core;
mod dynamic_context;
mod guards;
mod learning;
mod lessons;
mod observer;
mod outcome;
mod turn;
mod vision;

use approval::dispatch_tool_speculative;
pub use config::{AgentConfig, ConfigHashInputs, compute_config_hash};
use config::{MAX_PROFILE_PREFS_IN_PROMPT, verify_filter_enabled_from_env};
pub use core::Agent;
use dynamic_context::*;
pub use dynamic_context::{
    INJECTION_BUDGET_TOKENS_PER_SESSION, LEARNED_CONTEXT_CHARS_PER_TOKEN_ESTIMATE,
    MAX_DYNAMIC_CONTEXT_CHARS, MAX_LEARNED_CONTEXT_CHARS, MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE,
    estimate_learned_context_tokens,
};
use guards::*;
pub use guards::{
    CACHE_KEEPALIVE_THRESHOLD, LOOP_GUARD_ABORT_AT, LOOP_GUARD_NUDGE_AT,
    MAX_PARALLEL_TOOL_CONCURRENCY, STALL_IDENTICAL_ERRORS, STALL_LONG_TOOL_EXEMPT,
    STALL_NO_PROGRESS_STEPS, StallMode, StallTracker, StallVerdict, canonical_arguments,
    is_quiet_stop, loop_guard_abort_text, loop_guard_nudge_text, stall_abort_text,
    stall_nudge_text, tool_call_signature,
};
use learning::*;
pub use lessons::holdout::{
    DEFAULT_HOLDOUT_PCT, DEFAULT_HOLDOUT_SALT, apply_holdout_assignment, assign_holdout_arm,
    parse_holdout_pct,
};
use lessons::inject::*;
pub use lessons::inject::{LESSON_INJECTION_MAX_CHARS, LESSON_INJECTION_TOP_K};
pub(crate) use lessons::signatures::tool_content_error_text;
pub use lessons::signatures::{build_lesson_signature_map, lesson_mistake_signature};
use lessons::subtraj::*;
use observer::SELF_REFINE_STOP_MARKER;
pub use observer::{
    Approver, AsyncApprover, MAX_SELF_REFINE_ROUNDS, ModelStepFacts, SharedAsyncApprover,
    ToolCallFacts, TurnObserver, self_refine_continues,
};
use outcome::*;
pub use outcome::{SharedTurnObserver, TurnOutcome};
use vision::{promote_latest_tool_vision_to_media, prune_old_tool_vision_urls};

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

    #[test]
    fn cache_keepalive_env_and_due_seams() {
        assert!(!cache_keepalive_enabled_from(None));
        assert!(!cache_keepalive_enabled_from(Some("0")));
        assert!(!cache_keepalive_enabled_from(Some("true")));
        assert!(!cache_keepalive_enabled_from(Some("")));
        assert!(cache_keepalive_enabled_from(Some("1")));
        assert!(cache_keepalive_enabled_from(Some(" 1 ")));

        let threshold = std::time::Duration::from_secs(240);
        let long = std::time::Duration::from_secs(300);
        let short = std::time::Duration::from_secs(10);
        // Enabled + cache breakpoints + long gap: due.
        assert!(cache_keepalive_due(true, true, long, threshold));
        assert!(cache_keepalive_due(true, true, threshold, threshold));
        // Env opt-out or provider without TTL breakpoints: never due.
        assert!(!cache_keepalive_due(false, true, long, threshold));
        assert!(!cache_keepalive_due(true, false, long, threshold));
        assert!(!cache_keepalive_due(false, false, long, threshold));
        // Short gap (the normal case): no paid keepalive.
        assert!(!cache_keepalive_due(true, true, short, threshold));
        assert_eq!(CACHE_KEEPALIVE_THRESHOLD, threshold);
    }

    /// Counting provider for the keepalive seam: step 1 emits a slow
    /// `stub.read` tool call, later real steps answer text; every real
    /// step reports cache usage (read 800 / creation 50, uncached 100).
    /// A keepalive request is recognized by its 1-token cap and
    /// answered with a bare Done (its usage must stay uncounted).
    struct CacheCountingProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        keepalives: Arc<std::sync::atomic::AtomicUsize>,
        real_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Provider for CacheCountingProvider {
        fn slug(&self) -> &str {
            "cache-counting"
        }
        fn default_model(&self) -> &str {
            "cache-counting-model"
        }
        fn prompt_cache_enabled(&self) -> bool {
            true
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            use std::sync::atomic::Ordering;
            self.calls.fetch_add(1, Ordering::SeqCst);
            let done = |finish: &str| {
                Ok(ProviderEvent::Done {
                    finish_reason: finish.to_owned(),
                    prompt_tokens: Some(100),
                    completion_tokens: Some(1),
                })
            };
            if req.max_tokens == Some(1) {
                self.keepalives.fetch_add(1, Ordering::SeqCst);
                return Ok(Box::pin(futures::stream::iter(vec![done("stop")])));
            }
            let seq = self.real_calls.fetch_add(1, Ordering::SeqCst);
            let mut events = Vec::new();
            if seq == 0 {
                events.push(Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "stub.read".to_owned(),
                        arguments: serde_json::json!({"tag": "slow", "sleep_ms": 50}),
                    },
                )));
            } else {
                events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
            }
            events.push(Ok(ProviderEvent::CacheUsage {
                cache_read_input_tokens: Some(800),
                cache_creation_input_tokens: Some(50),
            }));
            events.push(done(if seq == 0 { "tool_calls" } else { "stop" }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    struct StepFactsRecorder {
        steps: Arc<Mutex<Vec<ModelStepFacts>>>,
    }

    impl TurnObserver for StepFactsRecorder {
        fn on_text_delta(&self, _delta: &str) {}
        fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
        fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
        fn on_model_step_finished(&self, facts: &ModelStepFacts) {
            self.steps.lock().expect("steps lock").push(facts.clone());
        }
    }

    struct CacheCountingRig {
        agent: Agent,
        calls: SharedCount,
        keepalives: SharedCount,
        steps: Arc<Mutex<Vec<ModelStepFacts>>>,
    }

    fn cache_counting_agent(keepalive_enabled: bool) -> CacheCountingRig {
        let calls: SharedCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let keepalives: SharedCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider = CacheCountingProvider {
            calls: Arc::clone(&calls),
            keepalives: Arc::clone(&keepalives),
            real_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SleepyReadTool {
            log: Arc::new(Mutex::new(Vec::new())),
            inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            max_inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cancel_token: None,
            cancel_after_ms: 0,
        }));
        let steps = Arc::new(Mutex::new(Vec::new()));
        let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default())
            .with_cache_keepalive(keepalive_enabled, std::time::Duration::from_millis(10))
            .with_observer(Arc::new(StepFactsRecorder {
                steps: Arc::clone(&steps),
            }));
        CacheCountingRig {
            agent,
            calls,
            keepalives,
            steps,
        }
    }

    #[tokio::test]
    async fn cache_keepalive_fires_once_after_long_tool_when_enabled() {
        use std::sync::atomic::Ordering;
        let rig = cache_counting_agent(true);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let out = rig
            .agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "turn completes: {out:?}");
        // 2 real model steps + exactly 1 keepalive before step 2
        // (the 50 ms stub tool crossed the 10 ms test threshold).
        assert_eq!(rig.keepalives.load(Ordering::SeqCst), 1);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 3);
        // Cache accounting rides the real steps only: the keepalive's
        // bare Done (prompt 100) is maintenance, not folded in.
        assert_eq!(out.usage.prompt_tokens, 200);
        assert_eq!(out.usage.cache_read_input_tokens, 1600);
        assert_eq!(out.usage.cache_creation_input_tokens, 100);
        assert_eq!(out.usage.cache_turns_reported, 2);
        let rate = out.usage.cache_rate().expect("cache data present");
        assert!((rate - 1600.0 / 1900.0).abs() < 1e-12, "rate {rate}");
        // Both steps surface their cache read on the trace facts.
        let steps = rig.steps.lock().expect("steps lock");
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0].cache_read_tokens, Some(800));
        assert_eq!(steps[1].cache_read_tokens, Some(800));
        // Additive pc28: the creation count rides the same event.
        assert_eq!(steps[0].cache_creation_tokens, Some(50), "{steps:?}");
        assert_eq!(steps[1].cache_creation_tokens, Some(50), "{steps:?}");
    }

    #[tokio::test]
    async fn cache_keepalive_sends_nothing_when_disabled() {
        use std::sync::atomic::Ordering;
        let rig = cache_counting_agent(false);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let out = rig
            .agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "turn completes: {out:?}");
        // Same long tool, keepalive off (the default): zero extra
        // provider calls — exactly the 2 real model steps.
        assert_eq!(rig.keepalives.load(Ordering::SeqCst), 0);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 2);
        // Cache accounting itself is independent of the keepalive.
        assert_eq!(out.usage.cache_read_input_tokens, 1600);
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

    // --- pc13: parallel read-only dispatch (Masterplan 1.5) ---

    /// Provider replaying one whole batch of tool calls per round
    /// (empty round = plain text finish).
    struct BatchScriptProvider {
        rounds: Mutex<std::collections::VecDeque<Vec<primecortex_provider::ToolCallRequest>>>,
    }

    #[async_trait]
    impl Provider for BatchScriptProvider {
        fn slug(&self) -> &str {
            "batch-scripted"
        }
        fn default_model(&self) -> &str {
            "batch-scripted-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let batch = self
                .rounds
                .lock()
                .expect("script lock")
                .pop_front()
                .unwrap_or_default();
            let mut events = Vec::new();
            if batch.is_empty() {
                events.push(Ok(ProviderEvent::TextDelta("after".to_owned())));
            }
            for call in &batch {
                events.push(Ok(ProviderEvent::ToolCall(call.clone())));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn batch_scripted(
        rounds: Vec<Vec<primecortex_provider::ToolCallRequest>>,
    ) -> BatchScriptProvider {
        BatchScriptProvider {
            rounds: Mutex::new(rounds.into_iter().collect()),
        }
    }

    /// Sleepy read stub: echoes `tag`, sleeps `sleep_ms`, records
    /// start/end in a shared log and tracks peak concurrency. With
    /// a cancel token attached, every run fires it after
    /// `cancel_after_ms` (cancel-during-parallel test).
    type SharedLog = Arc<Mutex<Vec<String>>>;
    type SharedCount = Arc<std::sync::atomic::AtomicUsize>;

    struct SleepyReadTool {
        log: SharedLog,
        inflight: SharedCount,
        max_inflight: SharedCount,
        cancel_token: Option<CancellationToken>,
        cancel_after_ms: u64,
    }

    #[async_trait]
    impl primecortex_tools::Tool for SleepyReadTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "stub.read".to_owned(),
                description: "sleepy fake read".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            arguments: serde_json::Value,
        ) -> Result<primecortex_types::ToolOutput> {
            use std::sync::atomic::Ordering;
            let tag = arguments
                .get("tag")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_owned();
            let sleep_ms = arguments
                .get("sleep_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if let Some(token) = &self.cancel_token {
                let token = token.clone();
                let after = self.cancel_after_ms;
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(after)).await;
                    token.cancel();
                });
            }
            let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_inflight.fetch_max(now, Ordering::SeqCst);
            self.log.lock().expect("log").push(format!("{tag}:start"));
            tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
            self.log.lock().expect("log").push(format!("{tag}:end"));
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            Ok(primecortex_types::ToolOutput::ok(
                serde_json::json!({ "tag": tag }),
            ))
        }
    }

    /// Mutating stub: must always run on the serial path.
    struct StubWriteTool {
        log: SharedLog,
    }

    #[async_trait]
    impl primecortex_tools::Tool for StubWriteTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "stub.write".to_owned(),
                description: "fake write".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: true,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            arguments: serde_json::Value,
        ) -> Result<primecortex_types::ToolOutput> {
            let tag = arguments
                .get("tag")
                .and_then(|v| v.as_str())
                .unwrap_or("?")
                .to_owned();
            self.log.lock().expect("log").push(format!("{tag}:start"));
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            self.log.lock().expect("log").push(format!("{tag}:end"));
            Ok(primecortex_types::ToolOutput::ok(
                serde_json::json!({ "tag": tag }),
            ))
        }
    }

    fn sleepy_read_setup() -> (SharedLog, SharedCount, SharedCount, SleepyReadTool) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tool = SleepyReadTool {
            log: Arc::clone(&log),
            inflight: Arc::clone(&inflight),
            max_inflight: Arc::clone(&max_inflight),
            cancel_token: None,
            cancel_after_ms: 0,
        };
        (log, inflight, max_inflight, tool)
    }

    fn tool_result_ids(history: &[Message]) -> Vec<(String, bool, String)> {
        history
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| match &m.content[0] {
                ContentPart::ToolResult {
                    tool_call_id,
                    is_error,
                    content,
                    ..
                } => (tool_call_id.clone(), *is_error, content.to_string()),
                other => panic!("expected tool result, got {other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn parallel_read_batch_runs_concurrently_and_preserves_order() {
        use std::sync::atomic::Ordering;
        let (_log, _inflight, max_inflight, read_tool) = sleepy_read_setup();
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(read_tool));
        // Decreasing sleeps: completion order would be c,b,a — the
        // history must still be a,b,c (original batch order).
        let provider = batch_scripted(vec![
            vec![
                call_req(
                    "r1",
                    "stub.read",
                    serde_json::json!({ "tag": "a", "sleep_ms": 300 }),
                ),
                call_req(
                    "r2",
                    "stub.read",
                    serde_json::json!({ "tag": "b", "sleep_ms": 200 }),
                ),
                call_req(
                    "r3",
                    "stub.read",
                    serde_json::json!({ "tag": "c", "sleep_ms": 100 }),
                ),
            ],
            vec![],
        ]);
        let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-parallel".into(),
        };
        let mut history = Vec::new();
        let started = std::time::Instant::now();
        let out = agent
            .run_turn(&mut history, "read three", &ctx)
            .await
            .expect("turn");
        let elapsed = started.elapsed();
        // Parallelism proof 1: peak concurrency > 1.
        assert!(
            max_inflight.load(Ordering::SeqCst) >= 2,
            "reads must overlap, max={}",
            max_inflight.load(Ordering::SeqCst)
        );
        // Parallelism proof 2: wall well below the serial sum
        // (300+200+100=600ms); generous tolerance for loaded hosts.
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "wall {elapsed:?} must beat serial sum 600ms"
        );
        let results = tool_result_ids(&history);
        assert_eq!(results.len(), 3, "{results:?}");
        let ids: Vec<&str> = results.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(ids, vec!["r1", "r2", "r3"], "original batch order");
        assert!(
            results.iter().all(|(_, is_error, _)| !is_error),
            "{results:?}"
        );
        assert!(
            results[0].2.contains("\"a\"")
                && results[1].2.contains("\"b\"")
                && results[2].2.contains("\"c\""),
            "{results:?}"
        );
        assert_eq!(out.tools_run, vec!["stub.read".to_owned(); 3]);
        assert!(out.finished_cleanly, "{out:?}");
    }

    #[tokio::test]
    async fn mixed_batch_write_runs_serially_after_parallel_reads() {
        use std::sync::atomic::Ordering;
        let (log, _inflight, max_inflight, read_tool) = sleepy_read_setup();
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(read_tool));
        reg.register(Arc::new(StubWriteTool {
            log: Arc::clone(&log),
        }));
        let provider = batch_scripted(vec![
            vec![
                call_req(
                    "r1",
                    "stub.read",
                    serde_json::json!({ "tag": "a", "sleep_ms": 120 }),
                ),
                call_req(
                    "r2",
                    "stub.read",
                    serde_json::json!({ "tag": "b", "sleep_ms": 120 }),
                ),
                call_req("w1", "stub.write", serde_json::json!({ "tag": "w" })),
            ],
            vec![],
        ]);
        let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-mixed".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read then write", &ctx)
            .await
            .expect("turn");
        let results = tool_result_ids(&history);
        let ids: Vec<&str> = results.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(ids, vec!["r1", "r2", "w1"], "batch order preserved");
        assert_eq!(
            out.tools_run,
            vec![
                "stub.read".to_owned(),
                "stub.read".to_owned(),
                "stub.write".to_owned()
            ]
        );
        assert!(
            max_inflight.load(Ordering::SeqCst) >= 2,
            "reads overlapped before the serial write"
        );
        let log = log.lock().expect("log");
        let pos = |s: &str| log.iter().position(|e| e == s).expect(s);
        assert!(
            pos("w:start") > pos("a:end") && pos("w:start") > pos("b:end"),
            "write must start only after both reads finished: {log:?}"
        );
    }

    #[tokio::test]
    async fn cancel_during_parallel_reads_closes_every_call_honestly() {
        let token = CancellationToken::new();
        let (log, inflight, max_inflight, mut read_tool) = sleepy_read_setup();
        read_tool.cancel_token = Some(token.clone());
        read_tool.cancel_after_ms = 100;
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(read_tool));
        let provider = batch_scripted(vec![vec![
            call_req(
                "r1",
                "stub.read",
                serde_json::json!({ "tag": "a", "sleep_ms": 5000 }),
            ),
            call_req(
                "r2",
                "stub.read",
                serde_json::json!({ "tag": "b", "sleep_ms": 5000 }),
            ),
            call_req(
                "r3",
                "stub.read",
                serde_json::json!({ "tag": "c", "sleep_ms": 5000 }),
            ),
        ]]);
        let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-cancel".into(),
        };
        let mut history = Vec::new();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            agent.run_turn_cancellable(&mut history, "read three", &ctx, token),
        )
        .await
        .expect("turn must end promptly after cancel, not after 5s sleeps")
        .expect("turn");
        assert!(out.cancelled, "{out:?}");
        assert!(!out.finished_cleanly, "{out:?}");
        // No corpses: every assistant tool call has exactly one
        // result, in batch order, and every result is a cancel error.
        let call_ids: Vec<String> = history
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|p| match p {
                ContentPart::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let results = tool_result_ids(&history);
        let result_ids: Vec<&str> = results.iter().map(|(id, ..)| id.as_str()).collect();
        let expected: Vec<&str> = call_ids.iter().map(|s| s.as_str()).collect();
        assert_eq!(result_ids, expected, "no orphan/corpses: {results:?}");
        assert_eq!(results.len(), 3, "{results:?}");
        assert!(
            results
                .iter()
                .all(|(_, is_error, content)| *is_error && content.contains("cancelled")),
            "{results:?}"
        );
        let _ = (log, inflight, max_inflight);
    }

    #[tokio::test]
    async fn parallel_batch_loop_guard_still_counts_identical_calls() {
        let (_log, _inflight, _max_inflight, read_tool) = sleepy_read_setup();
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(read_tool));
        let same = serde_json::json!({ "tag": "x", "sleep_ms": 10 });
        let provider = batch_scripted(vec![
            vec![
                call_req("r1", "stub.read", same.clone()),
                call_req("r2", "stub.read", same.clone()),
                call_req("r3", "stub.read", same),
            ],
            vec![],
        ]);
        let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-loop-batch".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read same thrice", &ctx)
            .await
            .expect("turn");
        let results = tool_result_ids(&history);
        assert_eq!(results.len(), 3, "{results:?}");
        assert!(!results[0].1 && !results[1].1, "first two run: {results:?}");
        assert!(
            results[2].1 && results[2].2.contains("loop-guard"),
            "third identical call nudged, not dispatched: {results:?}"
        );
        // Nudged call is not executed; only the two real runs count.
        assert_eq!(out.tools_run, vec!["stub.read".to_owned(); 2]);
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
        // Hook-blocked calls are NOT executed: they must not appear in
        // `tools_run` (executed-only semantics).
        assert!(
            !out.tools_run.iter().any(|t| t == "fs.read"),
            "blocked fs.read must not count as executed: {:?}",
            out.tools_run
        );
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

    /// Additive trace emission (Phase 1.2): a tool round followed by
    /// a text round must surface one `ModelStepFacts` per step (with
    /// the provider-reported 1/1 tokens) and one `ToolCallFacts` for
    /// the dispatched read, without disturbing the legacy boundary
    /// callbacks.
    #[tokio::test]
    async fn observer_receives_step_and_tool_trace_facts() {
        #[derive(Default)]
        struct TraceRecorder {
            steps: Mutex<Vec<ModelStepFacts>>,
            tools: Mutex<Vec<ToolCallFacts>>,
        }
        impl TurnObserver for TraceRecorder {
            fn on_text_delta(&self, _delta: &str) {}
            fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
            fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
            fn on_model_step_finished(&self, facts: &ModelStepFacts) {
                if let Ok(mut g) = self.steps.lock() {
                    g.push(facts.clone());
                }
            }
            fn on_tool_call_timed(&self, facts: &ToolCallFacts) {
                if let Ok(mut g) = self.tools.lock() {
                    g.push(facts.clone());
                }
            }
        }
        let dir = temp_dir("trace-facts");
        std::fs::write(dir.join("note.txt"), "trace me").expect("fixture");
        let observer = Arc::new(TraceRecorder::default());
        let agent = Agent::new(
            Arc::new(round_scripted(vec![Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "note.txt" }),
            ))])),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-trace".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        let steps = observer.steps.lock().expect("steps lock").clone();
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0].step, 0);
        assert_eq!(steps[0].input_tokens, Some(1));
        assert_eq!(steps[0].output_tokens, Some(1));
        assert_eq!(steps[1].step, 1);
        let tools = observer.tools.lock().expect("tools lock").clone();
        assert_eq!(tools.len(), 1, "{tools:?}");
        assert_eq!(tools[0].name, "fs.read");
        assert!(!tools[0].is_error, "{tools:?}");
        assert!(tools[0].bytes_returned > 0, "{tools:?}");
        // Non-shell tools carry no command (additive pc28 field).
        assert_eq!(tools[0].command, "", "{tools:?}");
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
        // Turn 1 is a QUIET turn (empty reply): reflection fires only
        // on real signal now, and a quiet stop is one. Turn 2's worker
        // prompt (captured) must contain the reflection. The SAME
        // agent config carries the store, so this exercises the real
        // production path (attach via AgentConfig in the CLI).
        use primecortex_provider::fake::FakeProvider;
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        struct Cap {
            captured: Arc<Mutex<Vec<String>>>,
            calls: std::sync::atomic::AtomicUsize,
        }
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
                if let Ok(mut g) = self.captured.lock() {
                    // Record system + all message texts (the request the
                    // worker actually sees on stream call).
                    let mut blob = req.system.clone();
                    for m in &req.messages {
                        blob.push_str(&m.plain_text());
                    }
                    g.push(blob);
                }
                // First call: empty reply + clean stop => quiet stop
                // (the reflection trigger). Later calls answer "ok".
                let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                let mut events = Vec::new();
                if !first {
                    events.push(Ok(ProviderEvent::TextDelta("ok".to_owned())));
                }
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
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
        let agent = Agent::new(
            Arc::new(Cap {
                captured: Arc::clone(&captured),
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            registry(),
            cfg,
        );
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
            crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" }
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

    /// Provider that emits one text reply and a scripted terminal
    /// finish reason (`None` = stream ends WITHOUT any Done).
    struct FinishScriptProvider {
        finish: Option<String>,
    }
    #[async_trait::async_trait]
    impl Provider for FinishScriptProvider {
        fn slug(&self) -> &str {
            "finish-script"
        }
        fn default_model(&self) -> &str {
            "finish-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let mut events = vec![Ok(ProviderEvent::TextDelta("ok".to_owned()))];
            if let Some(finish) = &self.finish {
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: finish.clone(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
            }
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn wire_finish_reasons_map_to_canonical_stop_and_missing_done_is_not_clean() {
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-finish".into(),
        };
        for raw in ["stop", "end_turn", "STOP", "completed", "complete"] {
            let agent = Agent::new(
                Arc::new(FinishScriptProvider {
                    finish: Some(raw.to_owned()),
                }),
                registry(),
                AgentConfig::default(),
            );
            let mut history = Vec::new();
            let out = agent
                .run_turn(&mut history, "hi", &ctx)
                .await
                .expect("turn");
            assert!(
                out.finished_cleanly,
                "wire reason {raw} must be a clean canonical stop: {out:?}"
            );
            assert_eq!(out.stop_reason(), "end_turn");
        }
        for raw in ["length", "max_tokens", "tool_calls"] {
            let agent = Agent::new(
                Arc::new(FinishScriptProvider {
                    finish: Some(raw.to_owned()),
                }),
                registry(),
                AgentConfig::default(),
            );
            let mut history = Vec::new();
            let out = agent
                .run_turn(&mut history, "hi", &ctx)
                .await
                .expect("turn");
            assert!(
                !out.finished_cleanly,
                "wire reason {raw} without calls must not be clean: {out:?}"
            );
        }
        // Stream ends with NO Done at all: text arrived, but the turn
        // was cut — never a clean finish.
        let agent = Agent::new(
            Arc::new(FinishScriptProvider { finish: None }),
            registry(),
            AgentConfig::default(),
        );
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "ok");
        assert!(
            !out.finished_cleanly,
            "missing Done must not count as clean: {out:?}"
        );
    }

    #[tokio::test]
    async fn malformed_tool_arguments_are_never_dispatched() {
        let dir = temp_dir("malformed-args");
        std::fs::write(dir.join("note.txt"), "secret body").expect("fixture");
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-malformed".into(),
        };
        // Marked arguments (as a wire assembly emits for truncated
        // JSON via parse_tool_arguments): fs.read must NOT run — the
        // file body must never reach the history.
        let marked = primecortex_provider::parse_tool_arguments("{\"path\":");
        let provider = round_scripted(vec![Some(call_req("c1", "fs.read", marked)), None]);
        let agent = Agent::new(Arc::new(provider), registry(), AgentConfig::default());
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        assert!(
            out.tools_run.is_empty(),
            "malformed call not executed: {out:?}"
        );
        let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
        assert_eq!(tool_msgs.len(), 1);
        match &tool_msgs[0].content[0] {
            ContentPart::ToolResult {
                is_error, content, ..
            } => {
                assert!(is_error);
                let text = content["error"].as_str().expect("error text");
                assert!(text.contains("malformed JSON arguments"), "{text}");
                assert!(text.contains("{\"path\":"), "raw fragment shown: {text}");
            }
            other => panic!("expected tool result, got {other:?}"),
        }
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(
            !joined.contains("secret body"),
            "dispatched read would have leaked the body: {joined}"
        );
        // Literal null arguments (provider that bypassed the marker):
        // same honest refusal, different wording.
        let provider = round_scripted(vec![
            Some(call_req("c1", "fs.read", serde_json::Value::Null)),
            None,
        ]);
        let agent = Agent::new(Arc::new(provider), registry(), AgentConfig::default());
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        assert!(
            out.tools_run.is_empty(),
            "null-args call not executed: {out:?}"
        );
        let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
        match &tool_msgs[0].content[0] {
            ContentPart::ToolResult {
                is_error, content, ..
            } => {
                assert!(is_error);
                assert!(content.to_string().contains("missing or null"), "{content}");
            }
            other => panic!("expected tool result, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn denied_only_turn_is_quiet_stop_not_clean() {
        // Round 1: call to an unknown tool (guardrail Deny). Round 2:
        // empty reply + stop. Nothing executed, no text -> quiet stop.
        struct DeniedThenEmpty(std::sync::atomic::AtomicUsize);
        #[async_trait::async_trait]
        impl Provider for DeniedThenEmpty {
            fn slug(&self) -> &str {
                "denied-empty"
            }
            fn default_model(&self) -> &str {
                "denied-model"
            }
            async fn stream(
                &self,
                _req: CompletionRequest,
            ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
            {
                use std::sync::atomic::Ordering;
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                let mut events = Vec::new();
                if n == 0 {
                    events.push(Ok(ProviderEvent::ToolCall(call_req(
                        "c1",
                        "nope.tool",
                        serde_json::json!({}),
                    ))));
                }
                events.push(Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }));
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }
        let agent = Agent::new(
            Arc::new(DeniedThenEmpty(std::sync::atomic::AtomicUsize::new(0))),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-denied-quiet".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert!(
            out.tools_run.is_empty(),
            "denied calls are not executed: {:?}",
            out.tools_run
        );
        assert!(
            out.quiet_stop,
            "denied-only + empty text = quiet stop: {out:?}"
        );
        assert!(!out.finished_cleanly);
        assert_eq!(out.stop_reason(), "quiet_stop");
    }

    #[tokio::test]
    async fn paging_tools_page_out_and_in_work_within_one_turn() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct PagingScript {
            calls: AtomicUsize,
            captured: Arc<Mutex<Vec<String>>>,
        }
        #[async_trait::async_trait]
        impl Provider for PagingScript {
            fn slug(&self) -> &str {
                "paging-script"
            }
            fn default_model(&self) -> &str {
                "paging-model"
            }
            async fn stream(
                &self,
                req: CompletionRequest,
            ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
            {
                let joined: String = req
                    .messages
                    .iter()
                    .map(|m| m.plain_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                if let Ok(mut g) = self.captured.lock() {
                    g.push(joined);
                }
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let mut events = Vec::new();
                match n {
                    0 => {
                        events.push(Ok(ProviderEvent::ToolCall(call_req(
                            "p1",
                            "memory.page_out",
                            serde_json::json!({"page_id": "page-1"}),
                        ))));
                        events.push(Ok(ProviderEvent::Done {
                            finish_reason: "tool_calls".to_owned(),
                            prompt_tokens: Some(1),
                            completion_tokens: Some(1),
                        }));
                    }
                    1 => {
                        events.push(Ok(ProviderEvent::ToolCall(call_req(
                            "p2",
                            "memory.page_in",
                            serde_json::json!({"page_id": "page-1"}),
                        ))));
                        events.push(Ok(ProviderEvent::Done {
                            finish_reason: "tool_calls".to_owned(),
                            prompt_tokens: Some(1),
                            completion_tokens: Some(1),
                        }));
                    }
                    _ => {
                        events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
                        events.push(Ok(ProviderEvent::Done {
                            finish_reason: "stop".to_owned(),
                            prompt_tokens: Some(1),
                            completion_tokens: Some(1),
                        }));
                    }
                }
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }
        let assistant = |text: &str| Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
        };
        // Seed history so page-1 (messages 4..8 at page_size 4, current
        // user message included) exists.
        let mut history = vec![
            Message::system("sys"),
            Message::user("a-question"),
            assistant("a-answer"),
            Message::user("b-question"),
            assistant("b-answer"),
            Message::user("c-question"),
            assistant("c-answer"),
        ];
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let cfg = AgentConfig {
            paging_budget: Some(1_000_000),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(PagingScript {
                calls: AtomicUsize::new(0),
                captured: Arc::clone(&captured),
            }),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-paging".into(),
        };
        let out = agent
            .run_turn(&mut history, "now page things", &ctx)
            .await
            .expect("turn");
        assert_eq!(
            out.tools_run,
            vec!["memory.page_out".to_owned(), "memory.page_in".to_owned()],
            "both paging tools executed: {out:?}"
        );
        assert!(out.finished_cleanly, "{out:?}");
        let results: Vec<&serde_json::Value> = history
            .iter()
            .filter(|m| m.role == Role::Tool)
            .filter_map(|m| match &m.content[0] {
                ContentPart::ToolResult {
                    content,
                    is_error: false,
                    ..
                } => Some(content),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 2, "both page results are non-error");
        assert_eq!(results[0]["status"], serde_json::json!("out"));
        assert_eq!(results[1]["status"], serde_json::json!("in-context"));
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 3, "three model calls: {seen:?}");
        assert!(
            seen[1].contains("[page-out: page-1"),
            "request after page_out must carry the stub: {}",
            seen[1]
        );
        assert!(
            !seen[2].contains("[page-out: page-1"),
            "request after page_in must be restored verbatim: {}",
            seen[2]
        );
    }

    #[tokio::test]
    async fn dynamic_skill_context_keeps_system_prefix_identical_across_turns() {
        // Two turns picking DIFFERENT skills must produce byte-identical
        // system prompts (cache stability); the differing dynamic
        // context rides in each turn's user-message suffix only, and
        // the persisted history stays clean.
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
            instructions: "FLAKY-BODY-MARKER: reproduce the race first.".into(),
            extra: std::collections::BTreeMap::new(),
        });
        reg.insert(primecortex_skills::SkillDocument {
            name: "deploy-guide".into(),
            description: "deploy".into(),
            when_to_use: vec!["deploy".into()],
            version: 1,
            status: primecortex_types::SkillStatus::Active,
            eval_score: None,
            scope: None,
            composition: Vec::new(),
            instructions: "DEPLOY-BODY-MARKER: ship behind the flag.".into(),
            extra: std::collections::BTreeMap::new(),
        });
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cfg = AgentConfig {
            skill_registry: Some(Arc::new(Mutex::new(reg))),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-dyn-stable".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "the flaky tests fail again", &ctx)
            .await
            .expect("turn 1");
        agent
            .run_turn(&mut history, "deploy the release please", &ctx)
            .await
            .expect("turn 2");
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 2, "two worker calls: {seen:?}");
        assert_eq!(
            seen[0].0, seen[1].0,
            "system prefix must be identical across turns with different skills"
        );
        assert!(
            !seen[0].0.contains("FLAKY-BODY-MARKER") && !seen[0].0.contains("DEPLOY-BODY-MARKER"),
            "no dynamic skill text in the stable system: {}",
            seen[0].0
        );
        assert!(
            seen[0].1.contains("FLAKY-BODY-MARKER"),
            "turn 1 suffix carries the flaky skill: {}",
            seen[0].1
        );
        assert!(
            seen[1].1.contains("DEPLOY-BODY-MARKER"),
            "turn 2 suffix carries the deploy skill: {}",
            seen[1].1
        );
        let persisted = history
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !persisted.contains("FLAKY-BODY-MARKER") && !persisted.contains("DEPLOY-BODY-MARKER"),
            "persisted history stays clean (injection is request-only): {persisted}"
        );
    }

    #[tokio::test]
    async fn cancel_during_self_refine_is_not_clean_and_writes_no_reflection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct RefineCanceller {
            token: CancellationToken,
            calls: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl Provider for RefineCanceller {
            fn slug(&self) -> &str {
                "refine-canceller"
            }
            fn default_model(&self) -> &str {
                "refine-model"
            }
            async fn stream(
                &self,
                _req: CompletionRequest,
            ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
            {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let events = vec![
                        Ok(ProviderEvent::TextDelta("draft answer".to_owned())),
                        Ok(ProviderEvent::Done {
                            finish_reason: "stop".to_owned(),
                            prompt_tokens: Some(1),
                            completion_tokens: Some(1),
                        }),
                    ];
                    return Ok(Box::pin(futures::stream::iter(events)));
                }
                // Feedback call: cancel on first poll, then yield text.
                // collect_model_text must surface the cancel (Ok(None)).
                let token = self.token.clone();
                Ok(Box::pin(futures::stream::once(async move {
                    token.cancel();
                    Ok::<ProviderEvent, PrimeCortexError>(ProviderEvent::TextDelta(
                        "feedback without stop marker".to_owned(),
                    ))
                })))
            }
        }
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let token = CancellationToken::new();
        let cfg = AgentConfig {
            self_refine_rounds: 2,
            reflections: Some(Arc::clone(&store)),
            reflector_provider: Some(Arc::new(FakeProvider::text_only("SHOULD-NOT-BE-WRITTEN"))),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(RefineCanceller {
                token: token.clone(),
                calls: AtomicUsize::new(0),
            }),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-refine-cancel".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn_cancellable(&mut history, "go", &ctx, token)
            .await
            .expect("turn");
        assert!(out.cancelled, "{out:?}");
        assert!(
            !out.finished_cleanly,
            "cancel during self-refine is never a clean finish: {out:?}"
        );
        let stored = store.list_reflections("s-refine-cancel", 10).expect("list");
        assert!(
            stored.is_empty(),
            "cancelled refine must not pool/reflect as success: {stored:?}"
        );
    }

    #[tokio::test]
    async fn clean_turn_makes_no_reflector_call_tool_error_turn_does() {
        use primecortex_provider::fake::FakeProvider;
        // Part A: normal clean text turn (neutral label) -> zero
        // Reviewer calls, no reflection, no pool entry either side.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let counting = Arc::new(CountingProvider {
            text: "UNNEEDED-REFLECTION".to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            reflector_provider: Some(counting.clone()),
            profile_store: Some(Arc::clone(&memory)),
            // Default nudge interval (10): the extractor must also
            // stay silent on this first clean turn, so any Reviewer
            // call would have to come from reflection alone.
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(FakeProvider::text_only("ok")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-no-reflect".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hello there", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly && out.tools_run.is_empty(), "{out:?}");
        assert_eq!(
            counting.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "clean neutral turn must not call the Reviewer"
        );
        assert!(
            store
                .list_reflections("s-no-reflect", 10)
                .expect("list")
                .is_empty()
        );
        {
            let guard = memory.lock().expect("lock");
            for tag in [
                primecortex_memory::expel::POOL_SUCCESS_TAG,
                primecortex_memory::expel::POOL_FAILURE_TAG,
            ] {
                let mut q = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
                q.tags = vec![tag.to_owned()];
                assert!(
                    guard.recall_scored(&q, 10).expect("recall").is_empty(),
                    "neutral turn must not pool ({tag})"
                );
            }
        }
        // Part B: a denied tool call (tool error) then clean text ->
        // reflection fires with the neutral label.
        let store2 =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let counting2 = Arc::new(CountingProvider {
            text: "TOOL-ERROR-REFLECTION".to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store2)),
            reflector_provider: Some(counting2.clone()),
            ..AgentConfig::default()
        };
        let provider = round_scripted(vec![
            Some(call_req("c1", "nope.tool", serde_json::json!({}))),
            None,
        ]);
        let agent = Agent::new(Arc::new(provider), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-toolerr-reflect".into(),
        };
        let mut history = Vec::new();
        let _out = agent
            .run_turn(&mut history, "hi again", &ctx)
            .await
            .expect("turn");
        assert!(
            counting2.calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "tool-error turn must call the Reviewer once"
        );
        let stored = store2
            .list_reflections("s-toolerr-reflect", 10)
            .expect("list");
        assert_eq!(stored.len(), 1, "one reflection: {stored:?}");
        assert_eq!(
            stored[0].trigger,
            crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "neutral" },
            "clean finish with tool errors labels neutral, not success"
        );
    }

    // --- pc12: costly-success distillation (fake providers only) ---

    fn costly_reviewer() -> Arc<CountingProvider> {
        Arc::new(CountingProvider {
            text: "COSTLY-DISTILLED: name the cheaper next move.".to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn costly_cfg(
        store: Arc<crate::session_store::SessionStore>,
        reviewer: Arc<CountingProvider>,
    ) -> AgentConfig {
        AgentConfig {
            reflections: Some(store),
            reflector_provider: Some(reviewer),
            ..AgentConfig::default()
        }
    }

    fn pool_count(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>, tag: &str) -> usize {
        let guard = memory.lock().expect("lock");
        let mut q = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
        q.tags = vec![tag.to_owned()];
        guard.recall_scored(&q, 10).expect("recall").len()
    }

    #[tokio::test]
    async fn costly_success_steps_over_fallback_fires() {
        // (a) 15 executed reads + final text = 16 rounds, no store
        // history -> absolute fallback (>=15) fires, success-marked.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let reviewer = costly_reviewer();
        let cfg = costly_cfg(Arc::clone(&store), reviewer.clone());
        let dir = temp_dir("costly-steps");
        let mut rounds = Vec::new();
        for i in 0..15 {
            std::fs::write(dir.join(format!("note{i}.txt")), format!("body {i}")).expect("fixture");
            rounds.push(Some(call_req(
                &format!("c{i}"),
                "fs.read",
                serde_json::json!({ "path": format!("note{i}.txt") }),
            )));
        }
        rounds.push(None);
        let agent = Agent::new(Arc::new(round_scripted(rounds)), registry(), cfg);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-costly-steps".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read all the notes", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert!(out.steps >= 15, "steps={}", out.steps);
        assert_eq!(out.tools_run.len(), 15);
        let stored = store.list_reflections("s-costly-steps", 10).expect("list");
        assert_eq!(stored.len(), 1, "one costly reflection: {stored:?}");
        assert_eq!(
            stored[0].trigger,
            crate::reflect::ReflectionTrigger::CostlySuccess {
                reasons: vec![crate::reflect::CostlySuccessReason::StepsOverP50]
            }
        );
        assert!(stored[0].text.contains("COSTLY-DISTILLED"));
        assert!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "same Reflector path ran"
        );
    }

    #[tokio::test]
    async fn costly_success_recovered_tool_error_fires_and_pools_as_success() {
        // (b) one executed read, one denied unknown tool, clean
        // finish: verified success with a recovered error. Pools as
        // success (never failure), trigger stays costly_success.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
        cfg.profile_store = Some(Arc::clone(&memory));
        let dir = temp_dir("costly-recovered");
        std::fs::write(dir.join("note.txt"), "loop body").expect("fixture");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "note.txt" }),
                )),
                Some(call_req("c2", "nope.tool", serde_json::json!({}))),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-costly-recovered".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read the note", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert_eq!(out.tools_run, vec!["fs.read".to_owned()]);
        let stored = store
            .list_reflections("s-costly-recovered", 10)
            .expect("list");
        assert_eq!(stored.len(), 1, "{stored:?}");
        assert_eq!(
            stored[0].trigger,
            crate::reflect::ReflectionTrigger::CostlySuccess {
                reasons: vec![crate::reflect::CostlySuccessReason::RecoveredToolError]
            }
        );
        assert_eq!(
            pool_count(&memory, primecortex_memory::expel::POOL_SUCCESS_TAG),
            1,
            "costly success pools as success"
        );
        assert_eq!(
            pool_count(&memory, primecortex_memory::expel::POOL_FAILURE_TAG),
            0,
            "costly success is never pooled as failure"
        );
    }

    #[tokio::test]
    async fn costly_success_user_correction_fires_not_failure() {
        // (c) correction opening the turn + verified clean success:
        // trigger costly_success/UserCorrection, NOT the legacy
        // failure downgrade.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let reviewer = costly_reviewer();
        let cfg = costly_cfg(Arc::clone(&store), reviewer);
        let dir = temp_dir("costly-correction");
        std::fs::write(dir.join("note.txt"), "body").expect("fixture");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "note.txt" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-costly-correction".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "nein, lies zuerst die Datei note.txt", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let stored = store
            .list_reflections("s-costly-correction", 10)
            .expect("list");
        assert_eq!(stored.len(), 1, "{stored:?}");
        assert_eq!(
            stored[0].trigger,
            crate::reflect::ReflectionTrigger::CostlySuccess {
                reasons: vec![crate::reflect::CostlySuccessReason::UserCorrection]
            }
        );
    }

    #[tokio::test]
    async fn costly_success_loop_guard_nudge_but_clean_finish_fires() {
        // (d) calls 1-2 execute, 3-4 are nudged, then the model
        // changes approach and finishes cleanly.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let reviewer = costly_reviewer();
        let cfg = costly_cfg(Arc::clone(&store), reviewer);
        let dir = temp_dir("costly-loop");
        std::fs::write(dir.join("note.txt"), "body").expect("fixture");
        let same = |id: &str| {
            Some(call_req(
                id,
                "fs.read",
                serde_json::json!({ "path": "note.txt" }),
            ))
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                same("c1"),
                same("c2"),
                same("c3"),
                same("c4"),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-costly-loop".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert!(!out.loop_guard_stopped, "{out:?}");
        assert_eq!(out.tools_run.len(), 2, "only the first two calls executed");
        let stored = store.list_reflections("s-costly-loop", 10).expect("list");
        assert_eq!(stored.len(), 1, "{stored:?}");
        assert_eq!(
            stored[0].trigger,
            crate::reflect::ReflectionTrigger::CostlySuccess {
                reasons: vec![crate::reflect::CostlySuccessReason::LoopGuardHit]
            }
        );
    }

    #[tokio::test]
    async fn cheap_clean_success_does_not_reflect() {
        // 1 executed read + text, plain prompt: a cheap success —
        // no Reviewer call, no stored reflection.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let reviewer = costly_reviewer();
        let cfg = costly_cfg(Arc::clone(&store), Arc::clone(&reviewer));
        let dir = temp_dir("costly-cheap");
        std::fs::write(dir.join("note.txt"), "body").expect("fixture");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "note.txt" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-costly-cheap".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read the note", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert_eq!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "cheap success must not call the Reviewer"
        );
        assert!(
            store
                .list_reflections("s-costly-cheap", 10)
                .expect("list")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn costly_success_cancel_never_fires() {
        // Pre-cancelled turn whose script would otherwise be costly
        // (tool rounds): no Reviewer call, no reflection, ever.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let reviewer = costly_reviewer();
        let cfg = costly_cfg(Arc::clone(&store), Arc::clone(&reviewer));
        let dir = temp_dir("costly-cancel");
        std::fs::write(dir.join("note.txt"), "body").expect("fixture");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "note.txt" }),
            ))])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-costly-cancel".into(),
        };
        let token = CancellationToken::new();
        token.cancel();
        let mut history = Vec::new();
        let out = agent
            .run_turn_cancellable(&mut history, "nein, read it", &ctx, token)
            .await
            .expect("turn");
        assert!(out.cancelled, "{out:?}");
        assert_eq!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "cancel must not call the Reviewer"
        );
        assert!(
            store
                .list_reflections("s-costly-cancel", 10)
                .expect("list")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn reflect_async_learning_lands_after_the_turn_returns() {
        use primecortex_provider::fake::FakeProvider;
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            reflector_provider: Some(Arc::new(FakeProvider::text_only(
                "ASYNC-MARKER reflection text",
            ))),
            reflect_async: true,
            ..AgentConfig::default()
        };
        // Quiet turn (empty reply) is the reflection trigger.
        let agent = Agent::new(Arc::new(FakeProvider::text_only("")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-async-reflect".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "do something", &ctx)
            .await
            .expect("turn returns without waiting for learning");
        assert!(out.quiet_stop, "{out:?}");
        // The spawned pass lands asynchronously; yield until it does.
        let mut stored = Vec::new();
        for _ in 0..200 {
            stored = store.list_reflections("s-async-reflect", 10).expect("list");
            if !stored.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(stored.len(), 1, "async reflection landed: {stored:?}");
        assert!(
            stored[0].text.contains("ASYNC-MARKER"),
            "{}",
            stored[0].text
        );
    }

    #[tokio::test]
    async fn memory_recall_injected_and_outcome_recorded() {
        // Seed a Fact the prompt will match via FTS.
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let entry_id = {
            let guard = memory.lock().expect("lock");
            let mut e = primecortex_types::MemoryEntry::new(
                primecortex_types::MemoryKind::Fact,
                "flaky race fix verification steps",
            );
            e.importance = Some(7);
            guard.upsert(&e).expect("seed fact")
        };
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-recall".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "fix the flaky race", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 1);
        assert!(
            !seen[0].0.contains("flaky race fix verification"),
            "recall must not pollute the stable system: {}",
            seen[0].0
        );
        assert!(
            seen[0].1.contains("## Relevant memory")
                && seen[0].1.contains("flaky race fix verification steps"),
            "recall rides in the user suffix: {}",
            seen[0].1
        );
        // MemRL second half: clean turn without tool errors -> reward
        // 1.0 -> Q moves 0.5 -> 0.55.
        let guard = memory.lock().expect("lock");
        let stored = guard.get(&entry_id).expect("get").expect("seeded entry");
        let q = stored.q_utility.expect("utility recorded");
        assert!(
            (q - 0.55).abs() < 1e-4,
            "reward 1.0 from neutral 0.5 => 0.55, got {q}"
        );
    }

    fn seeded_playbook_store(
        bullet: &str,
    ) -> (Arc<Mutex<primecortex_memory::MemoryStore>>, String) {
        let store = primecortex_memory::MemoryStore::in_memory().expect("memory");
        let entry = primecortex_memory::PlaybookEntry {
            id: String::new(),
            heading: "Testing".into(),
            bullet: bullet.to_owned(),
            helpful: 0,
            harmful: 0,
            updated_at: 1_700_000_000,
        };
        let id = primecortex_memory::save_playbook_entry(&store, &entry).expect("seed playbook");
        (Arc::new(Mutex::new(store)), id)
    }

    #[tokio::test]
    async fn playbook_fresh_load_wins_over_snapshot_and_attribution_counts() {
        use primecortex_provider::fake::FakeProvider;
        let stale = primecortex_memory::PlaybookEntry {
            id: "stale-id".into(),
            heading: "Testing".into(),
            bullet: "STALE-SNAPSHOT-BULLET".into(),
            helpful: 0,
            harmful: 0,
            updated_at: 1,
        };
        // (a) Freshness: store content renders, snapshot does not.
        let (memory, seeded_id) = seeded_playbook_store("SEEDED-BULLET-MARKER");
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            playbook: Some(vec![stale.clone()]),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-playbook-fresh".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "hello", &ctx)
            .await
            .expect("turn");
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].1.contains("SEEDED-BULLET-MARKER"),
            "fresh store bullet must render: {}",
            seen[0].1
        );
        assert!(
            !seen[0].1.contains("STALE-SNAPSHOT-BULLET"),
            "stale snapshot bullet must not render over the fresh load: {}",
            seen[0].1
        );
        // Neutral clean text turn: no attribution either way.
        {
            let guard = memory.lock().expect("lock");
            let entries = primecortex_memory::load_playbook(&guard).expect("load");
            let seeded = entries.iter().find(|e| e.id == seeded_id).expect("seeded");
            assert_eq!(
                (seeded.helpful, seeded.harmful),
                (0, 0),
                "neutral touches nothing"
            );
        }
        // (b) Verified success (executed tool, clean): helpful +1.
        let dir = temp_dir("playbook-attr");
        std::fs::write(dir.join("note.txt"), "body").expect("fixture");
        let (memory_b, id_b) = seeded_playbook_store("success bullet");
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory_b)),
            ..AgentConfig::default()
        };
        let provider = round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({"path": "note.txt"}),
            )),
            None,
        ]);
        let agent = Agent::new(Arc::new(provider), registry(), cfg);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-playbook-success".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read it", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.tools_run, vec!["fs.read".to_owned()]);
        {
            let guard = memory_b.lock().expect("lock");
            let entries = primecortex_memory::load_playbook(&guard).expect("load");
            let seeded = entries.iter().find(|e| e.id == id_b).expect("seeded");
            assert_eq!(
                (seeded.helpful, seeded.harmful),
                (1, 0),
                "verified success bumps helpful"
            );
        }
        // (c) Failure turn (quiet stop): harmful +1.
        let (memory_c, id_c) = seeded_playbook_store("failure bullet");
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory_c)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(FakeProvider::text_only("")), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-playbook-failure".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "do it", &ctx)
            .await
            .expect("turn");
        assert!(out.quiet_stop, "{out:?}");
        {
            let guard = memory_c.lock().expect("lock");
            let entries = primecortex_memory::load_playbook(&guard).expect("load");
            let seeded = entries.iter().find(|e| e.id == id_c).expect("seeded");
            assert_eq!(
                (seeded.helpful, seeded.harmful),
                (0, 1),
                "failure turn bumps harmful"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expel_slug_prefers_goal_then_cwd_plus_first_user_capped() {
        let hist = vec![Message::user("fix the flaky test please")];
        assert_eq!(
            expel_task_slug(&hist, "/repo/myapp"),
            "myapp-fix-the-flaky-test-please"
        );
        let goal_hist = vec![
            Message::user("Goal: Ship the release Friday"),
            Message::user("fix the flaky test please"),
        ];
        assert_eq!(
            expel_task_slug(&goal_hist, "/repo/myapp"),
            "ship-the-release-friday",
            "explicit goal wins over cwd+first-user"
        );
        let long = vec![Message::user("word ".repeat(40))];
        let slug = expel_task_slug(&long, "/repo/myapp");
        assert!(slug.chars().count() <= 60, "cap 60: {slug}");
        assert_eq!(expel_task_slug(&[], "/"), "turn");
    }

    #[test]
    fn dynamic_context_assembly_budget_and_priority() {
        let small = assemble_dynamic_context("PREF", "SKILL", "REC", "PLAY", "REFL");
        assert_eq!(small, "PREFSKILLRECPLAYREFL");
        let prefs = "p".repeat(MAX_DYNAMIC_CONTEXT_CHARS - 1_000);
        let skills = "s".repeat(2_000);
        let recall = "r".repeat(2_000);
        let playbook = "b".repeat(2_000);
        let reflections = "f".repeat(2_000);
        let out = assemble_dynamic_context(&prefs, &skills, &recall, &playbook, &reflections);
        assert_eq!(out.chars().count(), MAX_DYNAMIC_CONTEXT_CHARS);
        assert!(out.starts_with(&prefs), "highest priority survives whole");
        let tail: String = out
            .chars()
            .skip(MAX_DYNAMIC_CONTEXT_CHARS - 1_000)
            .collect();
        assert!(
            tail.chars().all(|c| c == 's'),
            "second priority (skills) fills the rest, lower ones truncated away: {tail:?}"
        );
        assert!(!out.contains('r') && !out.contains('b') && !out.contains('f'));
    }

    #[test]
    fn injection_budget_planner_greedy_skip_and_token_estimate() {
        let cand = |chars: usize| InjectionCandidate {
            kind: "skill",
            item_id: format!("i{chars}"),
            provenance: "store",
            chars,
        };
        let plan = plan_injection_budget(
            &[cand(100), cand(5_950), cand(50), cand(6_001)],
            MAX_LEARNED_CONTEXT_CHARS,
        );
        assert_eq!(
            plan,
            vec![true, false, true, false],
            "greedy in priority order: a skipped big item does not block later small ones; \
             an item larger than the whole budget never fits"
        );
        assert_eq!(MAX_LEARNED_CONTEXT_CHARS, 6_000);
        assert_eq!(MAX_DYNAMIC_CONTEXT_CHARS, MAX_LEARNED_CONTEXT_CHARS);
        assert_eq!(MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE, 1_500);
        assert_eq!(estimate_learned_context_tokens(6_000), 1_500);
        assert_eq!(estimate_learned_context_tokens(0), 0);
        assert_eq!(estimate_learned_context_tokens(5), 2, "chars/4, ceiling");
    }

    fn seeded_reflection(store: &crate::session_store::SessionStore, session: &str, text: &str) {
        store
            .add_reflection(&crate::reflect::Reflection {
                session_id: session.to_owned(),
                trigger: crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" },
                text: text.to_owned(),
                evidence_ids: Vec::new(),
                created_at: 1_700_000_000,
            })
            .expect("seed reflection");
    }

    #[tokio::test]
    async fn injection_log_records_playbook_skill_recall_pref_and_reflection_ids() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let (pref_id, fact_id, playbook_id) = {
            let guard = memory.lock().expect("lock");
            let mut pref = primecortex_types::MemoryEntry::new(
                primecortex_types::MemoryKind::Preference,
                "prefers terse replies",
            );
            pref.importance = Some(7);
            let pref_id = guard.upsert(&pref).expect("seed pref").to_string();
            let mut fact = primecortex_types::MemoryEntry::new(
                primecortex_types::MemoryKind::Fact,
                "flaky race fix verification steps",
            );
            fact.importance = Some(7);
            let fact_id = guard.upsert(&fact).expect("seed fact").to_string();
            let entry = primecortex_memory::PlaybookEntry {
                id: String::new(),
                heading: "Testing".into(),
                // No prompt tokens (the/flaky/tests/fail/again) so FTS
                // recall cannot pick the bullet up as a recall hit.
                bullet: "zebra umbrella checks singularly".into(),
                helpful: 0,
                harmful: 0,
                updated_at: 1_700_000_000,
            };
            let playbook_id =
                primecortex_memory::save_playbook_entry(&guard, &entry).expect("seed playbook");
            (pref_id, fact_id, playbook_id)
        };
        seeded_reflection(
            &store,
            "s-injectlog",
            "REFLMARKER reproduce before patching",
        );
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            skill_registry: Some(flaky_skill_registry()),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-injectlog".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "the flaky tests fail again", &ctx)
            .await
            .expect("turn");
        // Sanity: the items really reached the prompt (suffix).
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 1, "one provider call: {seen:?}");
        for marker in [
            "prefers terse replies",
            "flaky-tests",
            "flaky race fix verification steps",
            "zebra umbrella checks singularly",
            "REFLMARKER reproduce before patching",
        ] {
            assert!(seen[0].1.contains(marker), "prompt must carry {marker:?}");
        }
        // The log: one row per candidate, correct ids/kinds, all
        // included under budget, store provenance, turn 1 step 0.
        let rows = store
            .turn_injections("s-injectlog")
            .expect("read injections");
        let find = |kind: &str| {
            rows.iter()
                .find(|r| r.kind == kind)
                .unwrap_or_else(|| panic!("no {kind} row in {rows:?}"))
        };
        let (r_pref, r_skill, r_recall, r_play, r_refl) = (
            find("preference"),
            find("skill"),
            find("recall"),
            find("playbook"),
            find("reflection"),
        );
        assert_eq!(r_pref.item_id, pref_id);
        assert_eq!(r_skill.item_id, "flaky-tests");
        assert_eq!(r_recall.item_id, fact_id);
        assert_eq!(r_play.item_id, playbook_id);
        assert!(
            r_refl.item_id.starts_with("reflection:"),
            "reflections have no store id -> synthetic hash id: {}",
            r_refl.item_id
        );
        for row in [&r_pref, &r_skill, &r_recall, &r_play, &r_refl] {
            assert!(row.included, "under-budget item included: {row:?}");
            assert_eq!(row.provenance, "store", "{row:?}");
            assert_eq!((row.turn_index, row.step), (1, 0), "{row:?}");
            assert!(row.chars > 0, "{row:?}");
        }
        let included_chars: i64 = rows.iter().filter(|r| r.included).map(|r| r.chars).sum();
        assert!(
            included_chars <= i64::try_from(MAX_LEARNED_CONTEXT_CHARS).expect("fits i64"),
            "included estimates respect the hard cap: {included_chars}"
        );
    }

    #[tokio::test]
    async fn injection_budget_drops_lowest_priority_and_logs_the_drop() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let mut recall_ids = Vec::new();
        {
            let guard = memory.lock().expect("lock");
            let mut pref = primecortex_types::MemoryEntry::new(
                primecortex_types::MemoryKind::Preference,
                "PREFMARKER prefers terse replies",
            );
            pref.importance = Some(7);
            guard.upsert(&pref).expect("seed pref");
            // Three ~2.5k recall facts: pref + first two fit the
            // 6_000 budget, the third (and everything below recall
            // priority) must be dropped whole and logged.
            for i in 0..3 {
                let mut fact = primecortex_types::MemoryEntry::new(
                    primecortex_types::MemoryKind::Fact,
                    format!("flaky rec{i} {}", "x".repeat(2_500)),
                );
                fact.importance = Some(7);
                recall_ids.push(guard.upsert(&fact).expect("seed fact").to_string());
            }
            let entry = primecortex_memory::PlaybookEntry {
                id: String::new(),
                heading: "Testing".into(),
                bullet: format!("PBMARKER {}", "b".repeat(2_000)),
                helpful: 0,
                harmful: 0,
                updated_at: 1_700_000_000,
            };
            primecortex_memory::save_playbook_entry(&guard, &entry).expect("seed playbook");
        }
        seeded_reflection(
            &store,
            "s-inject-budget",
            &format!("REFLMARKER {}", "r".repeat(1_500)),
        );
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-inject-budget".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "flaky", &ctx)
            .await
            .expect("turn");
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].1.contains("PREFMARKER"), "highest priority renders");
        assert!(
            !seen[0].1.contains("PBMARKER") && !seen[0].1.contains("REFLMARKER"),
            "over-budget low-priority items must not render: {}",
            seen[0].1.chars().take(300).collect::<String>()
        );
        let prompt_chars = seen[0].1.chars().count();
        assert!(
            prompt_chars <= 20_000,
            "sanity bound on captured prompt (no markers above is the real assert): {prompt_chars}"
        );
        let rows = store
            .turn_injections("s-inject-budget")
            .expect("read injections");
        let by_kind = |kind: &str| rows.iter().filter(|r| r.kind == kind).collect::<Vec<_>>();
        assert!(by_kind("preference")[0].included, "pref survives: {rows:?}");
        let recall_rows = by_kind("recall");
        assert_eq!(
            recall_rows.len(),
            3,
            "all three candidates logged: {rows:?}"
        );
        assert_eq!(
            recall_rows.iter().filter(|r| r.included).count(),
            2,
            "exactly two of three big recalls fit: {rows:?}"
        );
        assert!(
            recall_rows.iter().all(|r| recall_ids.contains(&r.item_id)),
            "recall rows carry the seeded ids: {rows:?}"
        );
        for kind in ["playbook", "reflection"] {
            let dropped = by_kind(kind);
            assert_eq!(dropped.len(), 1, "one {kind} candidate: {rows:?}");
            assert!(
                !dropped[0].included && dropped[0].chars > 0,
                "{kind} dropped by budget and logged as such: {rows:?}"
            );
        }
        let included_chars: i64 = rows.iter().filter(|r| r.included).map(|r| r.chars).sum();
        assert!(
            included_chars <= i64::try_from(MAX_LEARNED_CONTEXT_CHARS).expect("fits i64"),
            "hard cap respected: {included_chars} <= {}",
            MAX_LEARNED_CONTEXT_CHARS
        );
    }

    #[tokio::test]
    async fn injection_log_empty_when_no_learning_configured() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let cfg = AgentConfig {
            // Store attached (so the log COULD be read) but no
            // playbook/skills/profile/reflections content at all.
            reflections: Some(Arc::clone(&store)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(primecortex_provider::fake::FakeProvider::text_only("done")),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-inject-empty".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hello", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert!(
            store
                .turn_injections("s-inject-empty")
                .expect("read injections")
                .is_empty(),
            "no candidates -> no rows (never a fabricated log line)"
        );
    }

    // --- pc16: scoped lesson-store wiring (fake providers only) ---

    fn lesson_registry() -> Arc<ToolRegistry> {
        use primecortex_tools::builtins::{EditFileTool, WriteFileTool};
        let mut r = ToolRegistry::new();
        r.register(Arc::new(ReadFileTool));
        r.register(Arc::new(WriteFileTool));
        r.register(Arc::new(EditFileTool));
        Arc::new(r)
    }

    fn seed_lesson(
        memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
        text: &str,
        scope: &str,
        trigger: primecortex_memory::LessonTrigger,
        signature: Option<&str>,
        graduated: bool,
    ) -> String {
        let mut lesson = primecortex_memory::Lesson::new(
            text,
            primecortex_memory::LessonProvenance::verified(
                "seed-trace",
                "seed-session",
                1_700_000_000,
            ),
        );
        lesson.scope_glob = scope.to_owned();
        lesson.trigger = trigger;
        lesson.error_signature = signature.map(ToOwned::to_owned);
        let id = memory
            .lock()
            .expect("lock")
            .upsert_lesson(&lesson)
            .expect("seed lesson");
        if graduated {
            // 10 followed+passed injections graduate probation
            // (10 helpful / 10 injections).
            let guard = memory.lock().expect("lock");
            for _ in 0..10 {
                guard
                    .record_injection(&id, true, true)
                    .expect("graduate lesson");
            }
        }
        id
    }

    fn stored_lesson(
        memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
        id: &str,
    ) -> primecortex_memory::Lesson {
        memory
            .lock()
            .expect("lock")
            .get_lesson(id)
            .expect("get")
            .expect("seeded lesson row")
    }

    /// Flip a seeded lesson's pc24 `force` flag through the public
    /// upsert path (replace preserves counters/probation).
    fn set_lesson_force(
        memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
        id: &str,
        force: bool,
    ) {
        let mut row = stored_lesson(memory, id);
        row.force = force;
        memory
            .lock()
            .expect("lock")
            .upsert_lesson(&row)
            .expect("set force");
    }

    fn lesson_rows(
        store: &crate::session_store::SessionStore,
        session: &str,
    ) -> Vec<crate::session_store::TurnInjection> {
        store
            .turn_injections(session)
            .expect("read injections")
            .into_iter()
            .filter(|r| r.kind == "lesson")
            .collect()
    }

    #[tokio::test]
    async fn holdout_arm_injects_nothing_but_logs_shadow_rows() {
        // Opus Runde 6 Q4 shadow retrieval, first-touch path (same
        // rig as the Off/ReadOnly mode test): retrieval runs, the
        // would-be injection logs `included=false` with provenance
        // `store:shadow`, NO lesson row is included, and the prompt
        // never carries the lesson text. Counters stay put
        // (nothing rendered => no attribution), matching the seed's
        // graduated 10/10/0.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-holdout-shadow");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        std::fs::write(dir.join("notes/widget_check_symbol.txt"), "notes body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            "LESSONMARKER crates/foo/widget.rs: verify widget_check_symbol passes before finishing",
            "crates/foo/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            lesson_store_mode: LessonStoreMode::Holdout,
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.read",
                    serde_json::json!({ "path": "notes/widget_check_symbol.txt" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-holdout".to_owned(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "inspect the widget", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let rows = lesson_rows(&store, "s-lesson-holdout");
        assert!(
            !rows.iter().any(|r| r.included),
            "holdout must inject NOTHING (no included=true lesson rows): {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| r.item_id == lesson_id && !r.included && r.provenance == "store:shadow"),
            "shadow rows must exist for the would-be injection: {rows:?}"
        );
        let after = stored_lesson(&memory, &lesson_id);
        assert_eq!(
            (after.injections, after.helpful, after.harmful),
            (10, 10, 0),
            "holdout: no rendered lesson => no attribution moves"
        );
    }

    #[test]
    fn holdout_assignment_deterministic_blocked_and_split() {
        use crate::session_store::HoldoutArm;
        // Same session + project => same arm, every call.
        let a = assign_holdout_arm("s-1", "/tmp/proj", 50, DEFAULT_HOLDOUT_SALT);
        let b = assign_holdout_arm("s-1", "/tmp/proj", 50, DEFAULT_HOLDOUT_SALT);
        assert_eq!(a, b, "assignment is a pure function");
        // Edges: 0% never holds out, 100% always.
        assert_eq!(
            assign_holdout_arm("s-1", "/tmp/proj", 0, "x"),
            HoldoutArm::On
        );
        assert_eq!(
            assign_holdout_arm("s-1", "/tmp/proj", 100, "x"),
            HoldoutArm::Holdout
        );
        assert_eq!(
            assign_holdout_arm("s-1", "/tmp/proj", 250, "x"),
            HoldoutArm::Holdout,
            "pct clamps to 100"
        );
        // Blocked by project: over many ids, BOTH arms occur in each
        // project (the cwd is in the preimage, so ids re-draw per
        // project instead of one global arm per id).
        for cwd in ["/tmp/proj-a", "/tmp/proj-b"] {
            let arms: std::collections::HashSet<_> = (0..200)
                .map(|i| assign_holdout_arm(&format!("s-{i}"), cwd, 50, DEFAULT_HOLDOUT_SALT))
                .collect();
            assert_eq!(arms.len(), 2, "{cwd}: both arms occur");
        }
        // Roughly the requested split at pct=50 over 400 ids.
        let holdout = (0..400)
            .filter(|i| {
                assign_holdout_arm(&format!("s-{i}"), "/tmp/proj", 50, DEFAULT_HOLDOUT_SALT)
                    == HoldoutArm::Holdout
            })
            .count();
        assert!(
            (140..=260).contains(&holdout),
            "50% split over 400 ids, got {holdout}"
        );
        // pct parsing: digits only, 0..=100.
        assert_eq!(parse_holdout_pct(Some("20")), Some(20));
        assert_eq!(parse_holdout_pct(Some(" 0 ")), Some(0));
        assert_eq!(parse_holdout_pct(Some("101")), None);
        assert_eq!(parse_holdout_pct(Some("-5")), None);
        assert_eq!(parse_holdout_pct(Some("abc")), None);
        assert_eq!(parse_holdout_pct(None), None);
    }

    #[test]
    fn holdout_report_synthetic_rates_and_none_cases() {
        use crate::session_store::{
            HoldoutArm, HoldoutSessionInput, MistakeSignature, holdout_report,
        };
        let sig = |fp: &str| {
            MistakeSignature::from_error_parts(
                "not_found",
                "fs.read",
                fp,
                Some("crates/**".to_owned()),
            )
        };
        let other = |fp: &str| MistakeSignature::from_error_parts("timeout", "shell.run", fp, None);
        let mk = |id: &str,
                  arm: Option<HoldoutArm>,
                  eligible: Vec<MistakeSignature>,
                  occurred: Option<Vec<MistakeSignature>>| HoldoutSessionInput {
            session_id: id.to_owned(),
            arm,
            eligible_signatures: eligible,
            occurred_signatures: occurred,
        };
        let sessions = vec![
            // on: eligible, repeated (path/number variants normalize equal)
            mk(
                "on-1",
                Some(HoldoutArm::On),
                vec![sig("ENOENT crates/a.rs:42 missing")],
                Some(vec![sig("ENOENT crates/b.rs:7 missing")]),
            ),
            // on: eligible, NOT repeated, but a new signature occurred
            mk(
                "on-2",
                Some(HoldoutArm::On),
                vec![sig("ENOENT crates/a.rs missing")],
                Some(vec![other("request timed out after 30s")]),
            ),
            // on: no eligible lessons
            mk("on-3", Some(HoldoutArm::On), vec![], Some(vec![])),
            // holdout: eligible (shadow), repeated
            mk(
                "ho-1",
                Some(HoldoutArm::Holdout),
                vec![sig("ENOENT crates/a.rs missing")],
                Some(vec![sig("ENOENT crates/a.rs missing")]),
            ),
            // holdout: no eligible lessons
            mk("ho-2", Some(HoldoutArm::Holdout), vec![], Some(vec![])),
            // unassigned: ignored by every arm rate
            mk(
                "legacy",
                None,
                vec![sig("ENOENT crates/a.rs missing")],
                Some(vec![sig("ENOENT crates/a.rs missing")]),
            ),
        ];
        let report = holdout_report(&sessions);
        assert_eq!(report.total_sessions, 6);
        assert_eq!(report.assigned_sessions, 5);
        assert_eq!((report.on.sessions, report.on.eligible_sessions), (3, 2));
        assert_eq!(
            (report.holdout.sessions, report.holdout.eligible_sessions),
            (2, 1)
        );
        assert_eq!(
            report.on.repeat_rate,
            Some(0.5),
            "1 of 2 on-eligible repeated"
        );
        assert_eq!(report.holdout.repeat_rate, Some(1.0));
        // on-2 has a new signature; on-1 only the repeated one;
        // on-3 none. Denominator = all 3 on-sessions with data.
        assert_eq!(report.on.new_signature_rate, Some(1.0 / 3.0));
        assert_eq!(report.holdout.new_signature_rate, Some(0.0));
        // 2 of 5 assigned sessions had zero eligible lessons.
        assert_eq!(report.fraction_zero_eligible, Some(0.4));

        // None cases: missing occurrence data poisons the arm rate;
        // no assigned sessions => fraction is None.
        let poisoned = vec![
            mk(
                "on-1",
                Some(HoldoutArm::On),
                vec![sig("ENOENT missing")],
                Some(vec![]),
            ),
            mk(
                "on-2",
                Some(HoldoutArm::On),
                vec![sig("ENOENT missing")],
                None,
            ),
        ];
        let r = holdout_report(&poisoned);
        assert_eq!(
            r.on.repeat_rate, None,
            "missing occurrence data => honest None"
        );
        assert_eq!(r.on.new_signature_rate, None);
        assert_eq!(r.holdout.repeat_rate, None, "empty arm => None, not 0.0");
        assert_eq!(r.fraction_zero_eligible, Some(0.0));

        let empty = holdout_report(&[]);
        assert_eq!(empty.assigned_sessions, 0);
        assert_eq!(empty.fraction_zero_eligible, None);
        assert_eq!(empty.on.repeat_rate, None);

        let unassigned = holdout_report(&[mk("x", None, vec![], Some(vec![]))]);
        assert_eq!(unassigned.fraction_zero_eligible, None);
    }

    #[test]
    fn lesson_probation_hash_deterministic_and_balanced() {
        assert_eq!(
            lesson_probation_admitted("s-1", "lesson-1"),
            lesson_probation_admitted("s-1", "lesson-1"),
            "same (session, lesson) -> same decision"
        );
        assert_eq!(
            lesson_probation_admitted("s-2", "lesson-9"),
            lesson_probation_admitted("s-2", "lesson-9")
        );
        let admitted = (0..200)
            .filter(|i| lesson_probation_admitted("s-probe", &format!("lesson-{i}")))
            .count();
        assert!(
            (60..=140).contains(&admitted),
            "p=0.5 gate admits roughly half, got {admitted}/200"
        );
    }

    #[test]
    fn lesson_followed_proxy_requires_concrete_action_key() {
        let exclude = lesson_exclude_tokens("crates/foo/widget.rs", "crates/foo/**");
        // Touching the triggering path alone never earns credit
        // (the tautological proxy, Opus Runde 3).
        assert!(
            !lesson_followed(
                "verify crates/foo/widget.rs carefully",
                &exclude,
                &["{\"path\":\"crates/foo/widget.rs\"}".to_owned()],
            ),
            "path-touch only must not count as followed"
        );
        // A concrete symbol from the lesson in a LATER call does.
        assert!(
            lesson_followed(
                "verify widget_check_symbol first",
                &exclude,
                &["{\"path\":\"notes/widget_check_symbol.txt\"}".to_owned()],
            ),
            "concrete action key in later arguments counts"
        );
        // Generic prose has no action predicate: no credit.
        assert!(
            !lesson_followed(
                "always read the file carefully before editing",
                &exclude,
                &["{\"path\":\"crates/foo/widget.rs\"}".to_owned()],
            ),
            "no concrete key -> never followed"
        );
    }

    #[tokio::test]
    async fn lesson_first_touch_injects_once_per_scope_and_attributes() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-first-touch");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        std::fs::write(dir.join("notes/widget_check_symbol.txt"), "notes body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            "LESSONMARKER crates/foo/widget.rs: verify widget_check_symbol passes before finishing",
            "crates/foo/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        assert!(
            !stored_lesson(&memory, &lesson_id).probation,
            "graduated seed"
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.read",
                    serde_json::json!({ "path": "notes/widget_check_symbol.txt" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-first-touch".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "inspect the widget", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let rows = lesson_rows(&store, "s-lesson-first-touch");
        assert!(
            rows.iter().any(|r| r.item_id == lesson_id && r.included),
            "first touch must inject the scoped lesson: {rows:?}"
        );
        assert!(
            rows.iter().all(|r| r.step >= 1),
            "lesson visible only from the call after the touch: {rows:?}"
        );
        // Second touch of the same scope (step 2's read was in
        // another dir; the crates/foo lesson must not re-inject):
        // exactly one row per post-injection provider call.
        for step in [1i64, 2] {
            assert_eq!(
                rows.iter()
                    .filter(|r| r.step == step && r.item_id == lesson_id)
                    .count(),
                1,
                "one lesson row at step {step}: {rows:?}"
            );
        }
        let after = stored_lesson(&memory, &lesson_id);
        assert_eq!(
            (after.injections, after.helpful, after.harmful),
            (11, 11, 0),
            "attribution: followed (later call names widget_check_symbol) + passed"
        );
    }

    #[tokio::test]
    async fn lesson_task_start_injects_from_prompt_path_without_path_credit() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-task-start");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            "TASKSTARTMARKER verify widget_check_symbol first",
            "crates/foo/**",
            primecortex_memory::LessonTrigger::TaskStart,
            None,
            true,
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-task-start".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "inspect crates/foo/widget.rs please", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let rows = lesson_rows(&store, "s-lesson-task-start");
        assert!(
            rows.iter()
                .any(|r| r.item_id == lesson_id && r.included && r.step == 0),
            "task_start lesson rides the first provider call: {rows:?}"
        );
        let after = stored_lesson(&memory, &lesson_id);
        assert_eq!(
            (after.injections, after.helpful, after.harmful),
            (11, 10, 0),
            "re-reading the triggering path alone earns NO followed credit"
        );
    }

    #[tokio::test]
    async fn lesson_probation_withheld_never_renders() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-probation-withheld");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            "PROBEMARKER verify widget_check_symbol",
            "crates/foo/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            false,
        );
        assert!(
            stored_lesson(&memory, &lesson_id).probation,
            "seed on probation"
        );
        let session_id = (0..1000)
            .find_map(|n| {
                let s = format!("s-probe-withheld-{n}");
                (!lesson_probation_admitted(&s, &lesson_id)).then_some(s)
            })
            .expect("a withheld session exists");
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: session_id.clone(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "inspect the widget", &ctx)
            .await
            .expect("turn");
        let rows: Vec<_> = lesson_rows(&store, &session_id)
            .into_iter()
            .filter(|r| r.item_id == lesson_id)
            .collect();
        assert!(
            !rows.iter().any(|r| r.included),
            "withheld (session, lesson) = ZERO included=true rows: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| !r.included && r.provenance == "store:probation"),
            "withheld lesson logs a shadow row: {rows:?}"
        );
        assert_eq!(stored_lesson(&memory, &lesson_id).injections, 0);
    }

    #[tokio::test]
    async fn lesson_on_failure_injects_after_real_error() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-on-failure");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "hello widget body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            "ERRMARKER widen the unique context when old_string is absent",
            "",
            primecortex_memory::LessonTrigger::OnFailure,
            Some("old_string not found in crates/foo/widget.rs"),
            true,
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.edit",
                    serde_json::json!({
                        "path": "crates/foo/widget.rs",
                        "old_string": "ABSENT",
                        "new_string": "replacement",
                    }),
                )),
                None,
            ])),
            lesson_registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-on-failure".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "patch the widget", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let rows = lesson_rows(&store, "s-lesson-on-failure");
        assert!(
            rows.iter().any(|r| r.item_id == lesson_id && r.included),
            "on-failure lesson must inject after the real error: {rows:?}"
        );
        assert!(
            rows.iter().all(|r| r.step >= 2),
            "error lesson visible only after the failing call: {rows:?}"
        );
    }

    #[tokio::test]
    async fn lesson_on_failure_ignores_read_errors() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-read-error-gate");
        let lesson_id = seed_lesson(
            &memory,
            "READERRMARKER create the missing handler file first",
            "",
            primecortex_memory::LessonTrigger::OnFailure,
            Some("fs.read crates/foo/missing.rs: No such file or directory"),
            true,
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/missing.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-read-gate".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "read the missing file", &ctx)
            .await
            .expect("turn");
        let rows: Vec<_> = lesson_rows(&store, "s-lesson-read-gate")
            .into_iter()
            .filter(|r| r.item_id == lesson_id)
            .collect();
        assert!(
            rows.is_empty(),
            "read exploration errors never trigger on-failure lessons: {rows:?}"
        );
        assert_eq!(stored_lesson(&memory, &lesson_id).injections, 10);
    }

    #[tokio::test]
    async fn lesson_stale_scope_logged_not_rendered() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-stale");
        let lesson_id = seed_lesson(
            &memory,
            "STALEMARKER verify widget_check_symbol",
            "crates/gone/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/gone/deep.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-stale".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "inspect the gone file", &ctx)
            .await
            .expect("turn");
        let rows: Vec<_> = lesson_rows(&store, "s-lesson-stale")
            .into_iter()
            .filter(|r| r.item_id == lesson_id)
            .collect();
        assert!(
            rows.iter()
                .any(|r| !r.included && r.provenance == "store:stale"),
            "stale scope logs included=false reason=stale: {rows:?}"
        );
        assert!(!rows.iter().any(|r| r.included), "stale never renders");
        assert_eq!(
            stored_lesson(&memory, &lesson_id).injections,
            10,
            "stale lessons are not attributed"
        );
    }

    #[tokio::test]
    async fn lesson_over_budget_logged_with_budget_reason() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-budget");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            &format!("BUDGETMARKER {}", "x".repeat(200)),
            "crates/foo/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            // Fills the learned-context budget to ~5_950 of 6_000
            // chars, leaving no room for the lesson candidate.
            harness_notes: Some("n".repeat(5_950)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-budget".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "inspect the widget", &ctx)
            .await
            .expect("turn");
        let rows: Vec<_> = lesson_rows(&store, "s-lesson-budget")
            .into_iter()
            .filter(|r| r.item_id == lesson_id)
            .collect();
        assert!(
            rows.iter()
                .any(|r| !r.included && r.provenance == "store:budget"),
            "budget-starved lesson logs included=false reason=budget: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.included),
            "starved lesson never renders"
        );
    }

    #[tokio::test]
    async fn lesson_force_scope_mismatch_injects_despite_probation_withhold() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-force-scope");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        // Both lessons scope to `*.sql` (extension mismatch with the
        // `.rs` prompt path, never stale: no literal prefix) and sit
        // on probation. Only the force twin may render.
        let force_id = seed_lesson(
            &memory,
            "FORCEMARKER verify widget_check_symbol first",
            "*.sql",
            primecortex_memory::LessonTrigger::TaskStart,
            None,
            false,
        );
        set_lesson_force(&memory, &force_id, true);
        let plain_id = seed_lesson(
            &memory,
            "PLAINMARKER verify widget_check_symbol first",
            "*.sql",
            primecortex_memory::LessonTrigger::TaskStart,
            None,
            false,
        );
        assert!(stored_lesson(&memory, &force_id).probation);
        assert!(stored_lesson(&memory, &force_id).force);
        // A session the probation hash WITHHOLDS for the force
        // lesson: force must bypass the gate anyway (pc24).
        let session_id = (0..1000)
            .find_map(|n| {
                let s = format!("s-force-withheld-{n}");
                (!lesson_probation_admitted(&s, &force_id)).then_some(s)
            })
            .expect("a withheld session exists");
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: session_id.clone(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "inspect crates/foo/widget.rs please", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let rows = lesson_rows(&store, &session_id);
        assert!(
            rows.iter().any(|r| r.item_id == force_id && r.included),
            "force lesson renders despite scope mismatch + probation withhold: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.item_id == plain_id && r.included),
            "plain scope-mismatched twin never renders: {rows:?}"
        );
        assert_eq!(
            stored_lesson(&memory, &force_id).injections,
            1,
            "rendered force lesson earns its (not-followed) attribution"
        );
    }

    #[tokio::test]
    async fn lesson_force_stale_scope_now_injects_plain_twin_still_stale() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-force-stale");
        // Both lessons scope to the non-existent `crates/gone/**`
        // (stale prefix) and are graduated, so only the pc25 stale
        // bypass separates them: force renders, plain logs
        // `store:stale` and never renders (pilot2: 0 inclusions).
        let force_id = seed_lesson(
            &memory,
            "FORCESTALEMARKER verify widget_check_symbol",
            "crates/gone/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        set_lesson_force(&memory, &force_id, true);
        let plain_id = seed_lesson(
            &memory,
            "PLAINSTALEMARKER verify widget_check_symbol",
            "crates/gone/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        assert!(!stored_lesson(&memory, &force_id).probation);
        assert!(stored_lesson(&memory, &force_id).force);
        assert!(!stored_lesson(&memory, &plain_id).force);
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/gone/deep.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-force-stale".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "inspect the gone file", &ctx)
            .await
            .expect("turn");
        let rows = lesson_rows(&store, "s-lesson-force-stale");
        assert!(
            rows.iter()
                .any(|r| { r.item_id == force_id && r.included && r.provenance == "store" }),
            "force bypasses stale check and logs included provenance store: {rows:?}"
        );
        assert!(
            !rows
                .iter()
                .any(|r| r.item_id == force_id && r.provenance == "store:stale"),
            "force lesson must not log a stale row: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| { r.item_id == plain_id && !r.included && r.provenance == "store:stale" }),
            "non-force twin stays stale-blocked: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.item_id == plain_id && r.included),
            "stale plain lesson never renders"
        );
        assert_eq!(
            stored_lesson(&memory, &force_id).injections,
            11,
            "rendered force lesson earns attribution (10 seed + 1)"
        );
        assert_eq!(
            stored_lesson(&memory, &plain_id).injections,
            10,
            "stale plain lesson is not attributed"
        );
    }

    #[tokio::test]
    async fn lesson_force_stale_scope_over_budget_still_dropped() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-force-stale-budget");
        let lesson_id = seed_lesson(
            &memory,
            &format!("FORCESTALEBUDGETMARKER {}", "x".repeat(200)),
            "crates/gone/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        set_lesson_force(&memory, &lesson_id, true);
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            // Fills the learned-context budget to ~5_950 of 6_000
            // chars: the stale bypass must not bypass the budget.
            harness_notes: Some("n".repeat(5_950)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/gone/deep.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-force-stale-budget".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "inspect the gone file", &ctx)
            .await
            .expect("turn");
        let rows: Vec<_> = lesson_rows(&store, "s-lesson-force-stale-budget")
            .into_iter()
            .filter(|r| r.item_id == lesson_id)
            .collect();
        assert!(
            rows.iter()
                .any(|r| !r.included && r.provenance == "store:budget"),
            "force reaches the budget planner (not stale) and is still dropped: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.included),
            "budget-starved force lesson never renders"
        );
        assert!(
            !rows.iter().any(|r| r.provenance == "store:stale"),
            "no stale row for a force lesson: {rows:?}"
        );
    }

    #[tokio::test]
    async fn lesson_force_on_failure_stale_scope_now_injects() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-force-on-failure-stale");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "hello widget body").expect("fixture");
        let force_id = seed_lesson(
            &memory,
            "FORCEERRMARKER widen the unique context when old_string is absent",
            "crates/gone/**",
            primecortex_memory::LessonTrigger::OnFailure,
            Some("old_string not found in crates/foo/widget.rs"),
            true,
        );
        set_lesson_force(&memory, &force_id, true);
        let plain_id = seed_lesson(
            &memory,
            "PLAINERRMARKER widen the unique context when old_string is absent",
            "crates/gone/**",
            primecortex_memory::LessonTrigger::OnFailure,
            Some("old_string not found in crates/foo/widget.rs"),
            true,
        );
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.edit",
                    serde_json::json!({
                        "path": "crates/foo/widget.rs",
                        "old_string": "ABSENT",
                        "new_string": "replacement",
                    }),
                )),
                None,
            ])),
            lesson_registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-force-on-failure-stale".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "patch the widget", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let rows = lesson_rows(&store, "s-lesson-force-on-failure-stale");
        assert!(
            rows.iter()
                .any(|r| r.item_id == force_id && r.included && r.provenance == "store"),
            "on-failure force lesson bypasses stale check: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|r| { r.item_id == plain_id && !r.included && r.provenance == "store:stale" }),
            "on-failure plain twin stays stale-blocked: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.item_id == plain_id && r.included),
            "stale plain on-failure lesson never renders"
        );
    }

    #[tokio::test]
    async fn lesson_force_over_budget_still_dropped() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = temp_dir("lesson-force-budget");
        std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
        let lesson_id = seed_lesson(
            &memory,
            &format!("FORCEBUDGETMARKER {}", "x".repeat(200)),
            "crates/foo/**",
            primecortex_memory::LessonTrigger::FirstTouch,
            None,
            true,
        );
        set_lesson_force(&memory, &lesson_id, true);
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            profile_store: Some(Arc::clone(&memory)),
            // Fills the learned-context budget to ~5_950 of 6_000
            // chars, exactly like the non-force budget test.
            harness_notes: Some("n".repeat(5_950)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "crates/foo/widget.rs" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-force-budget".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "inspect the widget", &ctx)
            .await
            .expect("turn");
        let rows: Vec<_> = lesson_rows(&store, "s-lesson-force-budget")
            .into_iter()
            .filter(|r| r.item_id == lesson_id)
            .collect();
        assert!(
            rows.iter()
                .any(|r| !r.included && r.provenance == "store:budget"),
            "force does NOT bypass the budget cap: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.included),
            "budget-starved force lesson never renders"
        );
    }

    #[tokio::test]
    async fn costly_success_writes_verified_lesson_to_store() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
        cfg.profile_store = Some(Arc::clone(&memory));
        let dir = temp_dir("lesson-write-positive");
        std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
        std::fs::write(dir.join("notes/note.txt"), "loop body").expect("fixture");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "notes/note.txt" }),
                )),
                Some(call_req("c2", "nope.tool", serde_json::json!({}))),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-write".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read the note", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let guard = memory.lock().expect("lock");
        let hits = guard.lessons_for_scope("notes/note.txt").expect("scope");
        assert_eq!(hits.len(), 1, "one distilled lesson: {hits:?}");
        let lesson = &hits[0];
        assert!(lesson.text.contains("COSTLY-DISTILLED"), "{}", lesson.text);
        assert_eq!(lesson.scope_glob, "notes/**");
        assert_eq!(
            lesson.trigger,
            primecortex_memory::LessonTrigger::FirstTouch
        );
        assert_eq!(lesson.provenance.trace_ref, "s-lesson-write");
        assert_eq!(lesson.provenance.source_session, "s-lesson-write");
        assert!(lesson.provenance.verified_outcome);
        assert!(lesson.probation, "fresh lessons start on probation");
        assert_eq!(
            (lesson.helpful, lesson.harmful, lesson.injections),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn lesson_store_modes_off_and_readonly_inject_and_freeze_semantics() {
        // Opus Runde 3 store modes, first-touch path (same rig as
        // `lesson_first_touch_injects_once_per_scope_and_attributes`):
        // Off injects NOTHING (not even log rows) and moves no
        // counters; ReadOnly injects+logs but the frozen store is
        // byte-identical afterwards (counters + snapshot hash).
        for (mode, label) in [
            (LessonStoreMode::Off, "off"),
            (LessonStoreMode::ReadOnly, "readonly"),
        ] {
            let store =
                Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
            let memory = Arc::new(Mutex::new(
                primecortex_memory::MemoryStore::in_memory().expect("memory"),
            ));
            let dir = temp_dir(&format!("lesson-mode-{label}"));
            std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
            std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
            std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
            std::fs::write(dir.join("notes/widget_check_symbol.txt"), "notes body")
                .expect("fixture");
            let lesson_id = seed_lesson(
                &memory,
                "LESSONMARKER crates/foo/widget.rs: verify widget_check_symbol passes before finishing",
                "crates/foo/**",
                primecortex_memory::LessonTrigger::FirstTouch,
                None,
                true,
            );
            let snapshot_before = memory
                .lock()
                .expect("lock")
                .lesson_store_snapshot_hash()
                .expect("snapshot before");
            let cfg = AgentConfig {
                reflections: Some(Arc::clone(&store)),
                profile_store: Some(Arc::clone(&memory)),
                lesson_store_mode: mode,
                ..AgentConfig::default()
            };
            let agent = Agent::new(
                Arc::new(round_scripted(vec![
                    Some(call_req(
                        "c1",
                        "fs.read",
                        serde_json::json!({ "path": "crates/foo/widget.rs" }),
                    )),
                    Some(call_req(
                        "c2",
                        "fs.read",
                        serde_json::json!({ "path": "notes/widget_check_symbol.txt" }),
                    )),
                    None,
                ])),
                registry(),
                cfg,
            );
            let ctx = ToolContext {
                cwd: dir.to_string_lossy().into_owned(),
                session_id: format!("s-lesson-mode-{label}"),
            };
            let mut history = Vec::new();
            let out = agent
                .run_turn(&mut history, "inspect the widget", &ctx)
                .await
                .expect("turn");
            assert!(out.finished_cleanly, "{label}: {out:?}");
            let rows = lesson_rows(&store, &format!("s-lesson-mode-{label}"));
            let after = stored_lesson(&memory, &lesson_id);
            let snapshot_after = memory
                .lock()
                .expect("lock")
                .lesson_store_snapshot_hash()
                .expect("snapshot after");
            assert_eq!(
                (after.injections, after.helpful, after.harmful),
                (10, 10, 0),
                "{label}: counters must not move (seed graduated at 10/10/0)"
            );
            assert_eq!(
                snapshot_after, snapshot_before,
                "{label}: frozen/off store stays byte-identical"
            );
            if mode == LessonStoreMode::Off {
                assert!(
                    rows.is_empty(),
                    "off: no lesson injection log rows at all: {rows:?}"
                );
            } else {
                assert!(
                    rows.iter().any(|r| r.item_id == lesson_id && r.included),
                    "readonly: lesson still injects from the frozen store: {rows:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn lesson_store_modes_off_and_readonly_refuse_distilled_writes() {
        // Same costly rig as `costly_success_writes_verified_lesson_to_store`
        // (recovered tool error -> costly reflection -> distilled
        // lesson attempt): the reflection still fires under both
        // non-writing modes, but NO lesson lands in the store.
        // (ReadWrite regression stays green in the positive test.)
        for (mode, label) in [
            (LessonStoreMode::Off, "off"),
            (LessonStoreMode::ReadOnly, "readonly"),
        ] {
            let store = Arc::new(
                crate::session_store::SessionStore::in_memory().expect("reflection store"),
            );
            let memory = Arc::new(Mutex::new(
                primecortex_memory::MemoryStore::in_memory().expect("memory"),
            ));
            let reviewer = costly_reviewer();
            let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
            cfg.profile_store = Some(Arc::clone(&memory));
            cfg.lesson_store_mode = mode;
            let dir = temp_dir(&format!("lesson-write-mode-{label}"));
            std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
            std::fs::write(dir.join("notes/note.txt"), "loop body").expect("fixture");
            let agent = Agent::new(
                Arc::new(round_scripted(vec![
                    Some(call_req(
                        "c1",
                        "fs.read",
                        serde_json::json!({ "path": "notes/note.txt" }),
                    )),
                    Some(call_req("c2", "nope.tool", serde_json::json!({}))),
                    None,
                ])),
                registry(),
                cfg,
            );
            let ctx = ToolContext {
                cwd: dir.to_string_lossy().into_owned(),
                session_id: format!("s-lesson-write-mode-{label}"),
            };
            let mut history = Vec::new();
            let out = agent
                .run_turn(&mut history, "read the note", &ctx)
                .await
                .expect("turn");
            assert!(out.finished_cleanly, "{label}: {out:?}");
            let stored = store
                .list_reflections(&format!("s-lesson-write-mode-{label}"), 10)
                .expect("list");
            assert_eq!(
                stored.len(),
                1,
                "{label}: costly reflection fired: {stored:?}"
            );
            let guard = memory.lock().expect("lock");
            assert!(
                guard
                    .lessons_for_scope("notes/note.txt")
                    .expect("scope")
                    .is_empty(),
                "{label}: distilled write refused by the mode gate"
            );
            assert!(
                guard
                    .lessons_for_scope("anything.rs")
                    .expect("scope")
                    .is_empty(),
                "{label}: no lesson written anywhere"
            );
        }
    }

    #[tokio::test]
    async fn costly_p50_override_suppresses_steps_trigger_against_fallback() {
        // Integration: 15 executed reads (the fallback-fires rig)
        // with a frozen override of 100 — steps (16) are not over
        // the frozen p50 and no other costly signal exists, so NO
        // costly reflection fires. Without the override this exact
        // rig fires (see `costly_success_steps_over_fallback_fires`).
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer.clone());
        cfg.costly_success_p50_override = Some(100);
        let dir = temp_dir("costly-p50-override");
        let mut rounds = Vec::new();
        for i in 0..15 {
            std::fs::write(dir.join(format!("note{i}.txt")), format!("body {i}")).expect("fixture");
            rounds.push(Some(call_req(
                &format!("c{i}"),
                "fs.read",
                serde_json::json!({ "path": format!("note{i}.txt") }),
            )));
        }
        rounds.push(None);
        let agent = Agent::new(Arc::new(round_scripted(rounds)), registry(), cfg);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-costly-p50-override".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read all the notes", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert!(out.steps >= 15, "steps={}", out.steps);
        let stored = store
            .list_reflections("s-costly-p50-override", 10)
            .expect("list");
        assert!(
            stored.is_empty(),
            "frozen p50=100 beats the >=15 fallback: no costly reflection: {stored:?}"
        );
        assert_eq!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no Reflector call on a non-costly cheap-by-frozen-p50 success"
        );
    }

    #[test]
    fn costly_p50_override_beats_history_p50() {
        let signal = |history_p50: Option<usize>| crate::reflect::TurnSignal {
            finished_cleanly: true,
            tools_executed: 2,
            steps: 11,
            task_p50_steps: history_p50,
            ..Default::default()
        };
        // History p50=10: 11 steps fires without an override.
        assert_eq!(
            crate::reflect::costly_success_reasons(&signal(Some(10))),
            vec![crate::reflect::CostlySuccessReason::StepsOverP50]
        );
        // Override 20 wins over history 10: no fire.
        let mut overridden = signal(Some(10));
        overridden.task_p50_steps = resolve_costly_p50(Some(20), overridden.task_p50_steps);
        assert!(
            crate::reflect::costly_success_reasons(&overridden).is_empty(),
            "override beats history (suppresses)"
        );
        // Override 5 wins over history 100: fires.
        let mut overridden_low = signal(Some(100));
        overridden_low.task_p50_steps = resolve_costly_p50(Some(5), overridden_low.task_p50_steps);
        assert_eq!(
            crate::reflect::costly_success_reasons(&overridden_low),
            vec![crate::reflect::CostlySuccessReason::StepsOverP50],
            "override beats history (fires)"
        );
        // No override: current value untouched (history / fallback).
        assert_eq!(resolve_costly_p50(None, Some(7)), Some(7));
        assert_eq!(resolve_costly_p50(None, None), None);
        assert_eq!(resolve_costly_p50(Some(3), None), Some(3));
    }

    #[test]
    fn config_hash_stable_and_sensitive_to_mode_store_and_knobs() {
        fn inputs() -> ConfigHashInputs {
            ConfigHashInputs {
                tool_names: vec!["fs.read".to_owned(), "fs.write".to_owned()],
                lesson_store_mode: LessonStoreMode::ReadWrite,
                holdout_pct: DEFAULT_HOLDOUT_PCT,
                holdout_salt: DEFAULT_HOLDOUT_SALT.to_owned(),
                store_snapshot_hash: "snapshot-a".to_owned(),
                max_steps: 25,
                max_repeats: 3,
                injection_budget_chars: MAX_LEARNED_CONTEXT_CHARS,
                lesson_injection_max_chars: LESSON_INJECTION_MAX_CHARS,
                stall_no_progress_steps: crate::guardrails::STALL_NO_PROGRESS_STEPS,
                stall_identical_errors: crate::guardrails::STALL_IDENTICAL_ERRORS,
                keepalive_enabled: false,
                verify_filter_enabled: false,
                costly_success_p50_override: None,
            }
        }
        let base = compute_config_hash(&inputs());
        assert_eq!(base.len(), 64, "sha256 hex: {base}");
        assert_eq!(
            compute_config_hash(&inputs()),
            base,
            "same config -> same hash"
        );
        // Tool order / duplicates never matter (sorted+deduplicated).
        let mut shuffled = inputs();
        shuffled.tool_names = vec![
            "fs.write".to_owned(),
            "fs.read".to_owned(),
            "fs.read".to_owned(),
        ];
        assert_eq!(
            compute_config_hash(&shuffled),
            base,
            "tool order/duplicates canonicalized away"
        );
        // Mode flip flips the hash (frozen arm != default arm).
        let mut readonly = inputs();
        readonly.lesson_store_mode = LessonStoreMode::ReadOnly;
        assert_ne!(
            compute_config_hash(&readonly),
            base,
            "mode change -> new hash"
        );
        let mut off = inputs();
        off.lesson_store_mode = LessonStoreMode::Off;
        assert_ne!(compute_config_hash(&off), base, "off -> new hash");
        // A store change (snapshot) flips the hash.
        let mut other_store = inputs();
        other_store.store_snapshot_hash = "snapshot-b".to_owned();
        assert_ne!(
            compute_config_hash(&other_store),
            base,
            "store snapshot change -> new hash"
        );
        // Every other hashed knob flips it too (spot-check the set).
        let mut m = inputs();
        m.max_steps += 1;
        assert_ne!(compute_config_hash(&m), base, "max_steps");
        let mut m = inputs();
        m.keepalive_enabled = true;
        assert_ne!(compute_config_hash(&m), base, "keepalive");
        let mut m = inputs();
        m.verify_filter_enabled = true;
        assert_ne!(compute_config_hash(&m), base, "verify filter");
        let mut m = inputs();
        m.costly_success_p50_override = Some(10);
        assert_ne!(compute_config_hash(&m), base, "frozen p50");
        let mut m = inputs();
        m.stall_no_progress_steps += 1;
        assert_ne!(compute_config_hash(&m), base, "stall threshold");
        let mut m = inputs();
        m.tool_names.push("shell.run".to_owned());
        assert_ne!(compute_config_hash(&m), base, "toolset");
        // Defaults: ReadWrite mode, no frozen p50 (previous behaviour).
        let default = AgentConfig::default();
        assert_eq!(default.lesson_store_mode, LessonStoreMode::ReadWrite);
        assert_eq!(default.costly_success_p50_override, None);
    }

    #[test]
    fn agent_config_hash_tracks_lesson_store_snapshot() {
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let lesson_id = seed_lesson(
            &memory,
            "hash-tracking advice",
            "",
            primecortex_memory::LessonTrigger::TaskStart,
            None,
            false,
        );
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(round_scripted(vec![None])), registry(), cfg);
        let before = agent.config_hash();
        memory
            .lock()
            .expect("lock")
            .record_injection(&lesson_id, true, true)
            .expect("counter move");
        let after = agent.config_hash();
        assert_ne!(
            before, after,
            "a counter move changes the snapshot inside the config hash"
        );
        // No store attached: config_hash still works (empty-store hash).
        let storeless = Agent::new(
            Arc::new(round_scripted(vec![None])),
            registry(),
            AgentConfig::default(),
        );
        assert_eq!(storeless.config_hash().len(), 64);
    }

    #[tokio::test]
    async fn unverified_episode_writes_no_lesson() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = Arc::new(CountingProvider {
            text: "UNVERIFIED-MARKER should not be stored as lesson".to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
        cfg.profile_store = Some(Arc::clone(&memory));
        cfg.explicit_outcome_signal = Some(false);
        let dir = temp_dir("lesson-write-unverified");
        std::fs::create_dir_all(dir.join("notes")).expect("fixture dirs");
        std::fs::write(dir.join("notes/note.txt"), "body").expect("fixture");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "notes/note.txt" }),
                )),
                None,
            ])),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-unverified".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "read the note", &ctx)
            .await
            .expect("turn");
        // The reflector DID run (failure reflection) ...
        let stored = store
            .list_reflections("s-lesson-unverified", 10)
            .expect("list");
        assert_eq!(stored.len(), 1, "failure reflection stored: {stored:?}");
        assert!(stored[0].text.contains("UNVERIFIED-MARKER"));
        // ... but no lesson was written from the unverified episode.
        let guard = memory.lock().expect("lock");
        assert!(
            guard
                .lessons_for_scope("notes/note.txt")
                .expect("scope")
                .is_empty(),
            "unverified episodes write no lessons"
        );
        assert!(
            guard
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn costly_episode_touching_tests_writes_no_lesson() {
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
        cfg.profile_store = Some(Arc::clone(&memory));
        let dir = temp_dir("lesson-write-test-touch");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.write",
                    serde_json::json!({ "path": "tests/widget.rs", "content": "test body" }),
                )),
                Some(call_req("c2", "nope.tool", serde_json::json!({}))),
                None,
            ])),
            lesson_registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-test-touch".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read the note", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let stored = store
            .list_reflections("s-lesson-test-touch", 10)
            .expect("list");
        assert_eq!(stored.len(), 1, "costly reflection fired: {stored:?}");
        let guard = memory.lock().expect("lock");
        assert!(
            guard
                .lessons_for_scope("tests/widget.rs")
                .expect("scope")
                .is_empty(),
            "episodes editing test files write no lessons (write gate)"
        );
        assert!(
            guard
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .is_empty()
        );
    }

    /// Seed a visible `fam-migration-name` workspace (shape of
    /// `migration-add-orders-email`): existing migrations, in-tree
    /// checker under `tests/`.
    fn seed_migration_workspace(dir: &std::path::Path) {
        std::fs::create_dir_all(dir.join("migrations")).expect("fixture dirs");
        std::fs::create_dir_all(dir.join("tests")).expect("fixture dirs");
        std::fs::write(
            dir.join("migrations/0001_initial.sql"),
            "-- initial schema\n",
        )
        .expect("fixture");
        std::fs::write(
            dir.join("migrations/0002_add_users.sql"),
            "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
        )
        .expect("fixture");
        std::fs::write(
            dir.join("tests/check.rs"),
            "fn bank_check() { assert!(migrations/0003_add_orders_email.sql exists, \
             \"new migration not counted\"); }\n",
        )
        .expect("fixture");
    }

    const MIGRATION_PROMPT: &str = "Add a database migration that adds an email column \
        to the orders table. Write the statement ALTER TABLE orders ADD COLUMN email TEXT; \
        in a new file under migrations/, following the pattern of the existing files there.";

    #[tokio::test]
    async fn migration_cheap_clean_correct_episode_writes_no_lesson() {
        // Fake repro of the pilot2 `fam-migration-name` zero (cause
        // (c)): a CORRECT, clean, cheap migration episode (read the
        // existing migrations, write the correctly named file, stop
        // — 3 rounds, no tool error) is `verified_success` in the
        // core signal sense but NOT costly (steps < 15 fallback, no
        // recovered error / correction / nudge), so no Reviewer call
        // fires and `write_distilled_lesson` is never reached. Zero
        // lessons here is the pc12 gate working as designed, not a
        // write failure.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer.clone());
        cfg.profile_store = Some(Arc::clone(&memory));
        let dir = temp_dir("lesson-write-migration-cheap");
        seed_migration_workspace(&dir);
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "migrations/0001_initial.sql" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.write",
                    serde_json::json!({
                        "path": "migrations/0003_add_orders_email.sql",
                        "content": "ALTER TABLE orders ADD COLUMN email TEXT;\n"
                    }),
                )),
                None,
            ])),
            lesson_registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-migration-cheap".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, MIGRATION_PROMPT, &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert!(out.steps < 15, "cheap episode, steps={}", out.steps);
        // The episode itself was correct: the correctly named
        // migration file landed with the expected content.
        let written = std::fs::read_to_string(dir.join("migrations/0003_add_orders_email.sql"))
            .expect("migration written");
        assert!(written.contains("ADD COLUMN email"), "{written}");
        // ... but no costly trigger fired: no Reviewer call, no
        // reflection, and therefore no distilled lesson anywhere.
        assert_eq!(
            reviewer.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "cheap clean success makes no Reviewer call (pc12)"
        );
        let stored = store
            .list_reflections("s-lesson-migration-cheap", 10)
            .expect("list");
        assert!(
            stored.is_empty(),
            "no reflection on cheap success: {stored:?}"
        );
        let guard = memory.lock().expect("lock");
        assert!(
            guard
                .lessons_for_scope("migrations/0003_add_orders_email.sql")
                .expect("scope")
                .is_empty(),
            "cheap correct migration episode writes no lesson (costly gate)"
        );
        assert!(
            guard
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn migration_recovered_error_episode_writes_migration_lesson() {
        // Same migration episode plus one recovered tool error:
        // the costly trigger fires, the distilled lesson lands with
        // scope `migrations/**`, and a probe shaped like the pilot
        // enumeration's (`migrations/pilot-probe.rs`) finds it —
        // reading the in-tree checker does NOT trip the write gate
        // (reads are not mutating touches).
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
        cfg.profile_store = Some(Arc::clone(&memory));
        let dir = temp_dir("lesson-write-migration-costly");
        seed_migration_workspace(&dir);
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "migrations/0001_initial.sql" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.read",
                    serde_json::json!({ "path": "tests/check.rs" }),
                )),
                Some(call_req("c3", "nope.tool", serde_json::json!({}))),
                Some(call_req(
                    "c4",
                    "fs.write",
                    serde_json::json!({
                        "path": "migrations/0003_add_orders_email.sql",
                        "content": "ALTER TABLE orders ADD COLUMN email TEXT;\n"
                    }),
                )),
                None,
            ])),
            lesson_registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-migration-costly".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, MIGRATION_PROMPT, &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let stored = store
            .list_reflections("s-lesson-migration-costly", 10)
            .expect("list");
        assert_eq!(stored.len(), 1, "costly reflection fired: {stored:?}");
        assert!(
            stored[0].text.contains("COSTLY-DISTILLED"),
            "{}",
            stored[0].text
        );
        let guard = memory.lock().expect("lock");
        let hits = guard
            .lessons_for_scope("migrations/0003_add_orders_email.sql")
            .expect("scope");
        assert_eq!(hits.len(), 1, "one distilled migration lesson: {hits:?}");
        assert_eq!(hits[0].scope_glob, "migrations/**");
        // The pilot enumeration probe shape finds the same lesson.
        let probed = guard
            .lessons_for_scope("migrations/pilot-probe.rs")
            .expect("probe");
        assert_eq!(probed.len(), 1, "enumeration probe finds it: {probed:?}");
    }

    #[tokio::test]
    async fn migration_checker_edit_episode_writes_no_lesson() {
        // Cause (b) mechanism, isolated: the SAME costly migration
        // episode writes nothing when a MUTATING call edited the
        // seed's own checker (`tests/check.rs`) — the pc16 write
        // gate refuses (the migration prompt does not explicitly
        // demand test work, so the narrow prompt exception does not
        // apply). A migration episode that never edits the checker
        // (the routine shape, see the recovered-error test above)
        // is not blocked by this gate.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = costly_reviewer();
        let mut cfg = costly_cfg(Arc::clone(&store), reviewer);
        cfg.profile_store = Some(Arc::clone(&memory));
        let dir = temp_dir("lesson-write-migration-checker-edit");
        seed_migration_workspace(&dir);
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "fs.read",
                    serde_json::json!({ "path": "migrations/0001_initial.sql" }),
                )),
                Some(call_req("c2", "nope.tool", serde_json::json!({}))),
                Some(call_req(
                    "c3",
                    "fs.edit",
                    serde_json::json!({
                        "path": "tests/check.rs",
                        "old_string": "new migration not counted",
                        "new_string": "new migration counted"
                    }),
                )),
                Some(call_req(
                    "c4",
                    "fs.write",
                    serde_json::json!({
                        "path": "migrations/0003_add_orders_email.sql",
                        "content": "ALTER TABLE orders ADD COLUMN email TEXT;\n"
                    }),
                )),
                None,
            ])),
            lesson_registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-lesson-migration-checker-edit".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, MIGRATION_PROMPT, &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        // The checker edit really happened (mutating touch present)…
        let checker = std::fs::read_to_string(dir.join("tests/check.rs")).expect("checker read");
        assert!(!checker.contains("not counted"), "{checker}");
        // …the costly reflection fired…
        let stored = store
            .list_reflections("s-lesson-migration-checker-edit", 10)
            .expect("list");
        assert_eq!(stored.len(), 1, "costly reflection fired: {stored:?}");
        // …but the write gate refused the lesson.
        let guard = memory.lock().expect("lock");
        assert!(
            guard
                .lessons_for_scope("migrations/0003_add_orders_email.sql")
                .expect("scope")
                .is_empty(),
            "checker-editing episode writes no lesson (write gate)"
        );
        assert!(
            guard
                .lessons_for_scope("anything.rs")
                .expect("scope")
                .is_empty()
        );
    }

    /// Provider that captures every (system, messages) pair it
    /// receives (skill-injection tests). Deterministic, no network.
    struct CapSys(Arc<Mutex<Vec<(String, String)>>>);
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
                let joined: String = req
                    .messages
                    .iter()
                    .map(|m| m.plain_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                g.push((req.system.clone(), joined));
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
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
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
        let (system, messages) = &seen[0];
        // Dynamic skill context rides in the user-message suffix, NOT
        // in the stable system prefix (cache stability).
        assert!(
            !system.contains("## Relevant skills"),
            "skills must not pollute the stable system prompt: {system}"
        );
        assert!(
            messages.contains("## Relevant skills"),
            "skills section must reach the turn prompt (user suffix): {messages}"
        );
        assert!(
            messages.contains("- flaky-tests (score 1.00): flaky"),
            "name+description line: {messages}"
        );
        assert!(
            messages.contains("SKILL-BODY-MARKER"),
            "top-1 full text (score 1.0 >= threshold): {messages}"
        );
    }

    #[tokio::test]
    async fn no_skill_registry_no_skills_section() {
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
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
        let (system, messages) = &seen[0];
        assert!(
            !system.contains("## Relevant skills") && !messages.contains("## Relevant skills"),
            "no registry -> no skills section anywhere (bit-stable): {system} | {messages}"
        );
        assert!(
            !system.contains("SKILL-BODY-MARKER") && !messages.contains("SKILL-BODY-MARKER"),
            "no registry -> no skill text: {system} | {messages}"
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
            // Explicit verified-success evidence: a clean text-only
            // turn is only `neutral` (not pooled) without it.
            explicit_outcome_signal: Some(true),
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
                .any(|t| t == "expel:tmp-fix-the-flaky-test"),
            "task slug tag: {:?}",
            hits[0].entry.tags
        );
    }

    fn state_sig(
        repo: &str,
        paths: &[&str],
        class: &str,
        errors: &[&str],
    ) -> primecortex_memory::expel::StateSignature {
        primecortex_memory::expel::StateSignature {
            repo_id: repo.to_owned(),
            touched_paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            error_class: class.to_owned(),
            normalized_errors: errors.iter().map(|e| (*e).to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn state_start_retrieval_injects_without_slug_equality() {
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        {
            let guard = memory.lock().expect("lock");
            primecortex_memory::expel::pool_add_with_signature(
                &guard,
                "unrelated-old-slug",
                "success: STATESTART-MARKER rendering fix verified by widget snapshot tests",
                true,
                &state_sig("tmp", &["src/widget.rs"], "none", &[]),
            )
            .expect("seed pool");
        }
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        };
        let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-state-start".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(
                &mut history,
                "widget rendering broken in src/widget.rs snapshot tests please",
                &ctx,
            )
            .await
            .expect("turn");
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0].1.contains("STATESTART-MARKER")
                && seen[0].1.contains("Prior episodes in a similar state"),
            "state hit rides in the user suffix at turn start: {}",
            seen[0].1
        );
        assert!(
            !seen[0].0.contains("STATESTART-MARKER"),
            "state hit must not pollute the stable system: {}",
            seen[0].0
        );
        // The seeded slug deliberately differs from the slug this
        // turn computes — retrieval matched on state, not the slug.
        assert_ne!(expel_task_slug(&history, "/tmp"), "unrelated-old-slug");
        let persisted = history
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !persisted.contains("STATESTART-MARKER"),
            "persisted history stays clean: {persisted}"
        );
    }

    #[tokio::test]
    async fn state_on_error_retrieval_injects_after_first_tool_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct StateErrTool;
        #[async_trait::async_trait]
        impl primecortex_tools::Tool for StateErrTool {
            fn definition(&self) -> primecortex_types::ToolDefinition {
                primecortex_types::ToolDefinition {
                    name: "state.err".to_owned(),
                    description: "fake failing tool".to_owned(),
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
                Ok(primecortex_types::ToolOutput::error(
                    "read failed: No such file or directory (os error 2) \
                     at /srv/deep/widget.rs:17",
                ))
            }
        }
        struct ErrThenTextProvider {
            calls: AtomicUsize,
            captured: Arc<Mutex<Vec<String>>>,
        }
        #[async_trait::async_trait]
        impl Provider for ErrThenTextProvider {
            fn slug(&self) -> &str {
                "err-then-text"
            }
            fn default_model(&self) -> &str {
                "err-then-text-model"
            }
            async fn stream(
                &self,
                req: CompletionRequest,
            ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
            {
                let joined: String = req
                    .messages
                    .iter()
                    .map(|m| m.plain_text())
                    .collect::<Vec<_>>()
                    .join("\n");
                if let Ok(mut g) = self.captured.lock() {
                    g.push(joined);
                }
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let mut events = Vec::new();
                if n == 0 {
                    events.push(Ok(ProviderEvent::ToolCall(call_req(
                        "e1",
                        "state.err",
                        serde_json::json!({"path": "src/widget.rs"}),
                    ))));
                    events.push(Ok(ProviderEvent::Done {
                        finish_reason: "tool_calls".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }));
                } else {
                    events.push(Ok(ProviderEvent::TextDelta("recovered".to_owned())));
                    events.push(Ok(ProviderEvent::Done {
                        finish_reason: "stop".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }));
                }
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }
        // Seed: a not_found lesson (different wording, different
        // slug) and the success half of THIS turn's slug pair, so
        // the post-turn insight propagation path also fires.
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        {
            let guard = memory.lock().expect("lock");
            primecortex_memory::expel::pool_add_with_signature(
                &guard,
                "seeded-old-slug",
                "failure: ONERROR-MARKER the config file was missing; \
                 create it before starting anything",
                false,
                &state_sig(
                    "tmp",
                    &["src/widget.rs"],
                    "not_found",
                    &["no such file or directory (os error <n>) at <path>"],
                ),
            )
            .expect("seed lesson");
            primecortex_memory::expel::pool_add_with_signature(
                &guard,
                "tmp-please-launch-everything-now",
                "success: seeded prior win",
                true,
                &state_sig("tmp", &["src/widget.rs"], "none", &[]),
            )
            .expect("seed success");
        }
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(StateErrTool));
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            explicit_outcome_signal: Some(false),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(ErrThenTextProvider {
                calls: AtomicUsize::new(0),
                captured: Arc::clone(&captured),
            }),
            Arc::new(reg),
            cfg,
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-state-onerror".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "please launch everything now", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.tools_run, vec!["state.err".to_owned()], "{out:?}");
        let seen = captured.lock().expect("captured").clone();
        assert_eq!(seen.len(), 2, "two model calls: {seen:?}");
        assert!(
            !seen[0].contains("ONERROR-MARKER"),
            "no error yet at turn start, so no on-error hint: {}",
            seen[0]
        );
        assert!(
            seen[1].contains("ONERROR-MARKER")
                && seen[1].contains("Prior episodes with a similar error"),
            "same-class lesson injected after the first tool error: {}",
            seen[1]
        );
        // The finished turn pooled as failure WITH its state
        // signature (tool-arg path, classified error), and the
        // pair insight inherited the sig tags (no slug tags).
        let guard = memory.lock().expect("lock");
        let mut failure_query =
            primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
        failure_query.tags = vec![primecortex_memory::expel::POOL_FAILURE_TAG.to_owned()];
        let failures = guard.recall_scored(&failure_query, 10).expect("failures");
        let fresh = failures
            .iter()
            .find(|h| h.entry.text.contains("recovered"))
            .expect("fresh failure pooled");
        assert!(
            fresh.entry.tags.contains(&"sig-repo-tmp".to_owned()),
            "repo sig: {:?}",
            fresh.entry.tags
        );
        assert!(
            fresh
                .entry
                .tags
                .contains(&"sig-path-src-widget-rs".to_owned()),
            "path sig from tool args: {:?}",
            fresh.entry.tags
        );
        assert!(
            fresh
                .entry
                .tags
                .contains(&"sig-err-class-not-found".to_owned()),
            "error class sig: {:?}",
            fresh.entry.tags
        );
        assert!(
            fresh
                .entry
                .tags
                .contains(&"expel:tmp-please-launch-everything-now".to_owned()),
            "slug fallback tag kept: {:?}",
            fresh.entry.tags
        );
        let insights = guard
            .recall("Insight for tmp-please-launch-everything-now", 10)
            .expect("insights");
        let insight = insights
            .iter()
            .find(|e| e.kind == primecortex_types::MemoryKind::Insight)
            .expect("pair insight persisted");
        assert!(
            insight.tags.contains(&"sig-err-class-not-found".to_owned())
                && insight.tags.contains(&"sig-repo-tmp".to_owned()),
            "insight inherits sig tags: {:?}",
            insight.tags
        );
        assert!(
            insight.tags.iter().all(|t| !t.starts_with("expel:")),
            "insight carries no slug tag: {:?}",
            insight.tags
        );
    }

    #[tokio::test]
    async fn state_signature_from_prompt_paths_pooled_after_text_turn() {
        use primecortex_provider::fake::FakeProvider;
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let cfg = AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            explicit_outcome_signal: Some(true),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("fixed it")),
            registry(),
            cfg,
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-state-prompt-path".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "fix src/widget.rs rendering please", &ctx)
            .await
            .expect("turn");
        let guard = memory.lock().expect("lock");
        let mut query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
        query.tags = vec![primecortex_memory::expel::POOL_SUCCESS_TAG.to_owned()];
        let hits = guard.recall_scored(&query, 10).expect("pool");
        let pooled = hits
            .iter()
            .find(|h| h.entry.text.contains("fixed it"))
            .expect("pooled success");
        assert!(
            pooled.entry.tags.contains(&"sig-repo-tmp".to_owned()),
            "repo sig: {:?}",
            pooled.entry.tags
        );
        assert!(
            pooled
                .entry
                .tags
                .contains(&"sig-path-src-widget-rs".to_owned()),
            "prompt path sig (no tool ran): {:?}",
            pooled.entry.tags
        );
        assert!(
            pooled
                .entry
                .tags
                .iter()
                .all(|t| !t.starts_with("sig-err-class-")),
            "no error class on a clean turn: {:?}",
            pooled.entry.tags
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
            crate::reflect::turn_outcome_label(
                out.finished_cleanly,
                false,
                false,
                false,
                out.tools_run.len(),
                None,
            ),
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

    /// Scripted provider for stall tests (Masterplan 2.6): replays
    /// one batch of tool calls per round from a fixed script, then
    /// finishes with plain text when the script is exhausted.
    struct StallScriptProvider {
        rounds: Mutex<std::collections::VecDeque<Vec<primecortex_provider::ToolCallRequest>>>,
    }

    impl StallScriptProvider {
        fn new(rounds: Vec<Vec<primecortex_provider::ToolCallRequest>>) -> Self {
            Self {
                rounds: Mutex::new(rounds.into()),
            }
        }
    }

    #[async_trait]
    impl Provider for StallScriptProvider {
        fn slug(&self) -> &str {
            "stall-script"
        }
        fn default_model(&self) -> &str {
            "stall-script-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let calls = self.rounds.lock().expect("script lock").pop_front();
            let mut events = Vec::new();
            match calls {
                Some(calls) => {
                    for call in calls {
                        events.push(Ok(ProviderEvent::ToolCall(call)));
                    }
                }
                None => events.push(Ok(ProviderEvent::TextDelta("finished".to_owned()))),
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    #[derive(Default)]
    struct StallRecorder {
        stalls: Mutex<Vec<(String, bool)>>,
        shadow_stalls: Mutex<Vec<(String, bool)>>,
    }

    impl TurnObserver for StallRecorder {
        fn on_text_delta(&self, _delta: &str) {}
        fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
        fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
        fn on_stall_detected(&self, reason: &str, aborted: bool) {
            self.stalls
                .lock()
                .expect("stall recorder lock")
                .push((reason.to_owned(), aborted));
        }
        fn on_stall_shadow(&self, reason: &str, would_abort: bool) {
            self.shadow_stalls
                .lock()
                .expect("stall shadow recorder lock")
                .push((reason.to_owned(), would_abort));
        }
    }

    fn read_write_registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(ReadFileTool));
        r.register(Arc::new(primecortex_tools::builtins::WriteFileTool));
        Arc::new(r)
    }

    #[tokio::test]
    async fn stall_nudge_then_abort_on_rotating_reads_without_progress() {
        // Two genuinely new reads (progress), then rotating reads of
        // the SAME two files with a varying NON-RANGE marker
        // argument: no new information (same target, same content,
        // no range), never an identical call (loop guard stays
        // silent). K=6 such steps -> ONE replan nudge in a tool
        // result; K more -> honest stall abort. (Varying an actual
        // offset/range is chunked-read progress since the
        // range-inclusive signature — see the chunked test below.)
        let dir = temp_dir("stall-rotating-reads");
        std::fs::write(dir.join("a.txt"), "body a").expect("fixture a");
        std::fs::write(dir.join("b.txt"), "body b").expect("fixture b");
        let read_round = |idx: usize, path: &str, round: usize| {
            vec![primecortex_provider::ToolCallRequest {
                id: format!("c{idx}"),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": path, "round": round }),
            }]
        };
        let mut rounds = vec![read_round(0, "a.txt", 0), read_round(1, "b.txt", 0)];
        for i in 0..6 {
            rounds.push(read_round(2 + i * 2, "a.txt", i + 1));
            rounds.push(read_round(3 + i * 2, "b.txt", i + 1));
        }
        let observer = Arc::new(StallRecorder::default());
        let agent = Agent::new(
            Arc::new(StallScriptProvider::new(rounds)),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-stall-reads".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read everything", &ctx)
            .await
            .expect("stall abort is an honest outcome, not Err/panic");
        assert!(out.stall_aborted, "{out:?}");
        assert!(
            !out.stall_would_nudge && !out.stall_would_abort,
            "active mode reports real nudges/aborts, never would-facts: {out:?}"
        );
        assert!(
            !out.loop_guard_stopped,
            "loop guard must stay silent: {out:?}"
        );
        assert!(!out.finished_cleanly);
        assert!(!out.cancelled);
        assert_eq!(out.stop_reason(), "stall_aborted");
        assert_eq!(
            out.steps, 14,
            "2 progress + 6 stall + 6 aborted-after-nudge"
        );
        assert_eq!(out.tools_run.len(), 14);
        assert!(
            out.text.contains("[stall-detection] aborting turn"),
            "outcome text carries the honest abort: {}",
            out.text
        );
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert_eq!(
            joined.matches("[stall-detection] replan nudge").count(),
            1,
            "exactly one replan nudge reaches the model: {joined}"
        );
        assert_eq!(joined.matches("[stall-detection] aborting turn").count(), 1);
        let stalls = observer.stalls.lock().expect("recorder lock").clone();
        assert_eq!(
            stalls,
            vec![
                ("no_progress_steps".to_owned(), false),
                ("no_progress_steps".to_owned(), true),
            ],
            "observer sees nudge, then abort"
        );
    }

    #[tokio::test]
    async fn stall_never_fires_on_productive_edits_with_new_diff() {
        // Eight writes to the SAME file, each with new content (new
        // effect signature / new diff): every step is progress, so
        // neither the stall nudge nor the abort may ever fire, even
        // though the step count exceeds STALL_NO_PROGRESS_STEPS.
        let dir = temp_dir("stall-productive-edits");
        std::fs::write(dir.join("note.txt"), "version-0").expect("fixture");
        let mut rounds = Vec::new();
        for i in 1..=8 {
            rounds.push(vec![primecortex_provider::ToolCallRequest {
                id: format!("w{i}"),
                name: "fs.write".to_owned(),
                arguments: serde_json::json!({
                    "path": "note.txt",
                    "content": format!("version-{i}"),
                }),
            }]);
        }
        let observer = Arc::new(StallRecorder::default());
        let agent = Agent::new(
            Arc::new(StallScriptProvider::new(rounds)),
            read_write_registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-stall-productive".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "keep updating the note", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert!(!out.stall_aborted);
        assert!(!out.stall_would_nudge && !out.stall_would_abort);
        assert!(!out.loop_guard_stopped);
        assert_eq!(out.stop_reason(), "end_turn");
        assert_eq!(out.tools_run.len(), 8);
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).expect("final content"),
            "version-8"
        );
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(
            !joined.contains("[stall-detection]"),
            "no stall text on a productive turn: {joined}"
        );
        assert!(
            observer.stalls.lock().expect("recorder lock").is_empty(),
            "no stall events on a productive turn"
        );
    }

    #[tokio::test]
    async fn stall_shadow_mode_records_would_facts_and_lets_turn_finish() {
        // Same rotating-reads shape as the active test (2 progress
        // reads + 12 no-progress reads, non-range round marker),
        // but in shadow mode: the would-nudge and would-abort are
        // recorded as facts, NO nudge text reaches the model, the
        // turn is not aborted, and it finishes cleanly when the
        // script runs out — a would_abort on a finished turn is
        // exactly a measured false abort (Opus Runde 3).
        let dir = temp_dir("stall-shadow-rotating-reads");
        std::fs::write(dir.join("a.txt"), "body a").expect("fixture a");
        std::fs::write(dir.join("b.txt"), "body b").expect("fixture b");
        let read_round = |idx: usize, path: &str, round: usize| {
            vec![primecortex_provider::ToolCallRequest {
                id: format!("c{idx}"),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": path, "round": round }),
            }]
        };
        let mut rounds = vec![read_round(0, "a.txt", 0), read_round(1, "b.txt", 0)];
        for i in 0..6 {
            rounds.push(read_round(2 + i * 2, "a.txt", i + 1));
            rounds.push(read_round(3 + i * 2, "b.txt", i + 1));
        }
        let observer = Arc::new(StallRecorder::default());
        let agent = Agent::new(
            Arc::new(StallScriptProvider::new(rounds)),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone())
        .with_stall_shadow(true);
        assert!(agent.stall_shadow());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-stall-shadow".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read everything", &ctx)
            .await
            .expect("shadow mode never aborts the turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert!(!out.stall_aborted, "shadow must not abort: {out:?}");
        assert!(!out.loop_guard_stopped, "{out:?}");
        assert_eq!(out.stop_reason(), "end_turn");
        assert!(
            out.stall_would_nudge && out.stall_would_abort,
            "both would-facts recorded: {out:?}"
        );
        assert_eq!(out.tools_run.len(), 14, "every scripted read ran");
        assert!(out.text.contains("finished"), "{}", out.text);
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(
            !joined.contains("[stall-detection]"),
            "shadow mode never shows stall text to the model: {joined}"
        );
        assert!(
            observer.stalls.lock().expect("recorder lock").is_empty(),
            "active-mode stall events never fire in shadow"
        );
        let shadow = observer
            .shadow_stalls
            .lock()
            .expect("shadow recorder lock")
            .clone();
        assert_eq!(
            shadow,
            vec![
                ("no_progress_steps".to_owned(), false),
                ("no_progress_steps".to_owned(), true),
            ],
            "observer sees would-nudge, then would-abort"
        );
    }

    #[tokio::test]
    async fn stall_chunked_reads_with_distinct_ranges_never_trigger() {
        // Chunked reads (Opus Runde 3): the SAME path read with a
        // different offset each step is new-slice progress, not a
        // stall — even though the real fs.read tool ignores the
        // offset and returns identical bytes every time. Run in
        // shadow mode so any trigger would surface as would-facts.
        let dir = temp_dir("stall-chunked-reads");
        std::fs::write(dir.join("a.txt"), "body a").expect("fixture a");
        let mut rounds = Vec::new();
        for i in 0..8 {
            rounds.push(vec![primecortex_provider::ToolCallRequest {
                id: format!("c{i}"),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "a.txt", "offset": i }),
            }]);
        }
        let observer = Arc::new(StallRecorder::default());
        let agent = Agent::new(
            Arc::new(StallScriptProvider::new(rounds)),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone())
        .with_stall_shadow(true);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-stall-chunked".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read the file in chunks", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert_eq!(out.tools_run.len(), 8);
        assert!(
            !out.stall_would_nudge && !out.stall_would_abort,
            "chunked reads are progress, never a stall: {out:?}"
        );
        assert!(observer.stalls.lock().expect("recorder lock").is_empty());
        assert!(
            observer
                .shadow_stalls
                .lock()
                .expect("shadow recorder lock")
                .is_empty(),
            "no shadow stall facts on chunked reads"
        );
    }

    #[tokio::test]
    async fn stall_fires_on_thrice_identical_errors_then_aborts() {
        // Reads of a missing file with varying offset arguments:
        // the tool error is identical after normalization, while no
        // call is identical (loop guard stays silent). The 3rd
        // identical error declares the first stall (replan nudge);
        // the next streak of 3 aborts as stall_aborted.
        let dir = temp_dir("stall-identical-errors");
        let mut rounds = Vec::new();
        for i in 0..6 {
            rounds.push(vec![primecortex_provider::ToolCallRequest {
                id: format!("e{i}"),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "missing.txt", "offset": i }),
            }]);
        }
        let observer = Arc::new(StallRecorder::default());
        let agent = Agent::new(
            Arc::new(StallScriptProvider::new(rounds)),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-stall-errors".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "read the missing file", &ctx)
            .await
            .expect("stall abort is an honest outcome");
        assert!(out.stall_aborted, "{out:?}");
        assert!(
            !out.stall_would_nudge && !out.stall_would_abort,
            "active mode reports real nudges/aborts, never would-facts: {out:?}"
        );
        assert!(
            !out.loop_guard_stopped,
            "loop guard must stay silent: {out:?}"
        );
        assert!(!out.finished_cleanly);
        assert_eq!(out.stop_reason(), "stall_aborted");
        assert_eq!(out.steps, 6, "3 identical errors (nudge) + 3 more (abort)");
        assert_eq!(out.tools_run.len(), 6);
        let joined = history
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert_eq!(joined.matches("[stall-detection] replan nudge").count(), 1);
        assert!(
            joined.contains("the same error occurred 3 times"),
            "nudge names the repeated error: {joined}"
        );
        let stalls = observer.stalls.lock().expect("recorder lock").clone();
        assert_eq!(
            stalls,
            vec![
                ("repeated_error".to_owned(), false),
                ("repeated_error".to_owned(), true),
            ]
        );
    }

    #[tokio::test]
    async fn stall_cancel_path_is_unchanged() {
        // A pre-cancelled token must still report plain `cancelled`
        // before any model/tool step: the stall machinery never
        // engages (no stall label, no stall text, no tools run).
        let dir = temp_dir("stall-cancelled");
        std::fs::write(dir.join("a.txt"), "body a").expect("fixture");
        let rounds = vec![vec![primecortex_provider::ToolCallRequest {
            id: "c0".to_owned(),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": "a.txt" }),
        }]];
        let observer = Arc::new(StallRecorder::default());
        let agent = Agent::new(
            Arc::new(StallScriptProvider::new(rounds)),
            registry(),
            AgentConfig::default(),
        )
        .with_observer(observer.clone());
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-stall-cancel".into(),
        };
        let token = CancellationToken::new();
        token.cancel();
        let mut history = Vec::new();
        let out = agent
            .run_turn_cancellable(&mut history, "read it", &ctx, token)
            .await
            .expect("turn");
        assert!(out.cancelled, "{out:?}");
        assert!(!out.stall_aborted);
        assert!(!out.finished_cleanly);
        assert_eq!(out.stop_reason(), "cancelled");
        assert!(out.tools_run.is_empty());
        assert_eq!(history.len(), 1, "only the user message was recorded");
        assert!(
            observer.stalls.lock().expect("recorder lock").is_empty(),
            "no stall events on the cancel path"
        );
    }

    #[test]
    fn stall_tracker_empty_diff_and_loop_guard_texts_are_not_progress() {
        // Pure tracker rules: an explicitly empty diff is no
        // progress, and loop-guard nudge errors never feed the
        // identical-error streak (the loop guard owns them).
        let mut tracker = StallTracker::new();
        let edit = ToolCall {
            id: "c1".to_owned(),
            name: "fs.edit".to_owned(),
            arguments: serde_json::json!({ "path": "src/main.rs", "old_string": "x", "new_string": "y" }),
        };
        tracker.begin_step();
        tracker.note_call(
            &edit,
            &serde_json::json!({ "path": "src/main.rs", "diff": "" }),
            false,
            true,
            true,
            "/tmp/ws",
        );
        assert_eq!(tracker.finish_step(), StallVerdict::Continue);
        for _ in 0..2 {
            tracker.begin_step();
            tracker.note_call(
                &edit,
                &serde_json::json!({ "error": loop_guard_nudge_text("fs.edit", 3) }),
                true,
                false,
                true,
                "/tmp/ws",
            );
            assert_eq!(tracker.finish_step(), StallVerdict::Continue);
        }
        // A real new effect resets the window again.
        tracker.begin_step();
        tracker.note_call(
            &edit,
            &serde_json::json!({ "path": "src/main.rs", "replacements": 1 }),
            false,
            true,
            true,
            "/tmp/ws",
        );
        assert_eq!(tracker.finish_step(), StallVerdict::Progress);
    }

    #[test]
    fn stall_tracker_range_inclusive_signature_and_long_tool_exemption() {
        // Range-inclusive signature: same path + same content +
        // a NEW offset each step is progress (chunked reads);
        // repeating the same offset is not.
        let mut tracker = StallTracker::new();
        let content = serde_json::json!({ "path": "a.txt", "content": "body" });
        for offset in 0..8 {
            let call = ToolCall {
                id: format!("c{offset}"),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "a.txt", "offset": offset }),
            };
            tracker.begin_step();
            tracker.note_call(&call, &content, false, true, false, "/tmp/ws");
            assert_eq!(
                tracker.finish_step(),
                StallVerdict::Progress,
                "offset {offset} is a new slice"
            );
        }
        let repeat = ToolCall {
            id: "c8".to_owned(),
            name: "fs.read".to_owned(),
            arguments: serde_json::json!({ "path": "a.txt", "offset": 7 }),
        };
        tracker.begin_step();
        tracker.note_call(&repeat, &content, false, true, false, "/tmp/ws");
        assert_eq!(
            tracker.finish_step(),
            StallVerdict::Continue,
            "same range, same content: no progress"
        );

        // Long-tool exemption: rotating no-progress reads whose
        // dispatch took 61s (polling a long-running tool) never
        // accumulate toward a stall, however many steps pass.
        let mut polling = StallTracker::new();
        let long = std::time::Duration::from_secs(61);
        for i in 0..10 {
            let (path, body) = if i % 2 == 0 {
                ("a.txt", "body a")
            } else {
                ("b.txt", "body b")
            };
            let call = ToolCall {
                id: format!("p{i}"),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": path, "round": i }),
            };
            polling.begin_step();
            polling.note_call_timed(
                &call,
                &serde_json::json!({ "path": path, "content": body }),
                false,
                true,
                false,
                "/tmp/ws",
                long,
            );
            let verdict = polling.finish_step();
            assert!(
                matches!(verdict, StallVerdict::Progress | StallVerdict::Continue),
                "step {i}: long-tool steps never nudge/abort, got {verdict:?}"
            );
        }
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
                "repo.map",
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

    // --- pc27: verified sub-trajectory mining (fake providers only) ---

    /// Fake check tool: reads a marker file's state from the
    /// workspace — `subtraj/state.txt` holds `fail` (exit 1) or
    /// `pass` (exit 0). Mirrors the `shell.run` envelope
    /// (`ToolOutput::ok` with a numeric `exit_code`) without any
    /// real subprocess or approval gate.
    struct FakeSubtrajCheckTool;
    #[async_trait::async_trait]
    impl primecortex_tools::Tool for FakeSubtrajCheckTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "shell.run".to_owned(),
                description: "fake check (subtraj rig)".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            ctx: &ToolContext,
            arguments: serde_json::Value,
        ) -> Result<primecortex_types::ToolOutput> {
            let path = arguments
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("subtraj/state.txt");
            let state = std::fs::read_to_string(std::path::Path::new(&ctx.cwd).join(path))
                .unwrap_or_else(|_| "missing".to_owned());
            let (code, stdout) = if state.trim() == "pass" {
                (0, "check passed: subtraj state ok".to_owned())
            } else {
                (1, "check failed: subtraj state broken".to_owned())
            };
            Ok(primecortex_types::ToolOutput::ok(serde_json::json!({
                "command": "cargo test subtraj",
                "exit_code": code,
                "timed_out": false,
                "stdout": stdout,
                "stderr": "",
            })))
        }
    }

    fn subtraj_registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(FakeSubtrajCheckTool));
        r.register(Arc::new(primecortex_tools::builtins::WriteFileTool));
        r.register(Arc::new(ReadFileTool));
        Arc::new(r)
    }

    fn subtraj_cfg(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>) -> AgentConfig {
        AgentConfig {
            profile_store: Some(Arc::clone(memory)),
            // Whole episode is caller-verified FAILURE: the
            // sub-pass must still mine, and must NOT flip the
            // episode's outcome (no success pooling).
            explicit_outcome_signal: Some(false),
            ..AgentConfig::default()
        }
    }

    fn subtraj_lessons(
        memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
    ) -> Vec<primecortex_memory::Lesson> {
        let guard = memory.lock().expect("lock");
        guard
            .lessons_for_scope("subtraj/state.txt")
            .expect("scope query")
            .into_iter()
            .filter(|l| l.provenance.sub_trajectory)
            .collect()
    }

    fn subtraj_dir(tag: &str, state: &str) -> std::path::PathBuf {
        let dir = temp_dir(tag);
        std::fs::create_dir_all(dir.join("subtraj")).expect("fixture dirs");
        std::fs::write(dir.join("subtraj/state.txt"), state).expect("fixture state");
        dir
    }

    #[tokio::test]
    async fn subtraj_fail_fix_pass_writes_narrow_lesson() {
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = subtraj_dir("pc27-fail-fix-pass", "fail");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "shell.run",
                    serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.write",
                    serde_json::json!({ "path": "subtraj/state.txt", "content": "pass" }),
                )),
                Some(call_req(
                    "c3",
                    "shell.run",
                    serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
                )),
                None,
            ])),
            subtraj_registry(),
            subtraj_cfg(&memory),
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-subtraj-fix".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "fix the subtraj check", &ctx)
            .await
            .expect("turn");
        assert!(out.finished_cleanly, "{out:?}");
        let lessons = subtraj_lessons(&memory);
        assert_eq!(lessons.len(), 1, "exactly one sub-lesson: {lessons:?}");
        let lesson = &lessons[0];
        assert_eq!(
            lesson.trigger,
            primecortex_memory::LessonTrigger::OnFailure,
            "narrow on_failure trigger"
        );
        assert_eq!(lesson.scope_glob, "subtraj/**", "scope from affected path");
        assert_eq!(
            lesson.error_signature.as_deref(),
            Some(
                "{\"command\":\"cargo test subtraj\",\"exit_code\":<n>,\"stderr\":\"\",\
                 \"stdout\":\"check failed subtraj state broken\",\"timed_out\":false}"
            ),
            "pc12-normalized signature of the first failure (its \
             tool_content_error_text: compact-JSON payload, first line)"
        );
        assert!(
            lesson.text.contains("fs.write subtraj/state.txt"),
            "excerpt of the changing call: {}",
            lesson.text
        );
        assert!(
            lesson.text.chars().count() <= SUB_TRAJECTORY_EXCERPT_CHAR_CAP,
            "excerpt capped at 600: {}",
            lesson.text.chars().count()
        );
        assert!(
            !lesson.provenance.verified_outcome,
            "whole-episode gate unchanged: episode failed, no upgrade"
        );
        assert!(lesson.provenance.sub_trajectory);
        assert_eq!(lesson.provenance.source_session, "s-subtraj-fix");
        // No success pooling from the sub-pass: the episode still
        // pools as FAILURE only, and the overall outcome stands.
        assert_eq!(
            pool_count(&memory, primecortex_memory::expel::POOL_FAILURE_TAG),
            1,
            "episode pools as failure (unchanged)"
        );
        assert_eq!(
            pool_count(&memory, primecortex_memory::expel::POOL_SUCCESS_TAG),
            0,
            "no success pooling from a sub-pass"
        );
    }

    #[tokio::test]
    async fn subtraj_without_followup_pass_writes_nothing() {
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = subtraj_dir("pc27-no-pass", "fail");
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "shell.run",
                    serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
                )),
                Some(call_req(
                    "c2",
                    "fs.write",
                    serde_json::json!({ "path": "subtraj/state.txt", "content": "still-broken" }),
                )),
                Some(call_req(
                    "c3",
                    "shell.run",
                    serde_json::json!({ "command": "cargo test subtraj", "path": "subtraj/state.txt" }),
                )),
                None,
            ])),
            subtraj_registry(),
            subtraj_cfg(&memory),
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-subtraj-nopass".into(),
        };
        let mut history = Vec::new();
        let _out = agent
            .run_turn(&mut history, "attempt the subtraj fix", &ctx)
            .await
            .expect("turn");
        assert!(
            subtraj_lessons(&memory).is_empty(),
            "no follow-up pass -> no sub-lesson (hard gate)"
        );
    }

    #[tokio::test]
    async fn subtraj_pass_without_change_writes_nothing() {
        // Fail → (read only, no change) → pass: a pure re-run is
        // not a fix; the segment must contain a changing call.
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let dir = subtraj_dir("pc27-pass-no-change", "fail");
        struct FlakyCheck;
        #[async_trait::async_trait]
        impl primecortex_tools::Tool for FlakyCheck {
            fn definition(&self) -> primecortex_types::ToolDefinition {
                primecortex_types::ToolDefinition {
                    name: "shell.run".to_owned(),
                    description: "flaky fake check".to_owned(),
                    parameters: serde_json::json!({}),
                    requires_approval: false,
                    mutates: false,
                }
            }
            async fn run(
                &self,
                _ctx: &ToolContext,
                arguments: serde_json::Value,
            ) -> Result<primecortex_types::ToolOutput> {
                let attempt = arguments
                    .get("attempt")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let code = if attempt == 0 { 1 } else { 0 };
                Ok(primecortex_types::ToolOutput::ok(serde_json::json!({
                    "command": "cargo test flaky",
                    "exit_code": code,
                    "timed_out": false,
                    "stdout": if code == 0 { "ok now" } else { "flaky failed" },
                    "stderr": "",
                })))
            }
        }
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(FlakyCheck));
        reg.register(Arc::new(ReadFileTool));
        let agent = Agent::new(
            Arc::new(round_scripted(vec![
                Some(call_req(
                    "c1",
                    "shell.run",
                    serde_json::json!({ "command": "cargo test flaky", "attempt": 0 }),
                )),
                Some(call_req(
                    "c2",
                    "fs.read",
                    serde_json::json!({ "path": "subtraj/state.txt" }),
                )),
                Some(call_req(
                    "c3",
                    "shell.run",
                    serde_json::json!({ "command": "cargo test flaky", "attempt": 1 }),
                )),
                None,
            ])),
            Arc::new(reg),
            subtraj_cfg(&memory),
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-subtraj-nochange".into(),
        };
        let mut history = Vec::new();
        let _out = agent
            .run_turn(&mut history, "rerun the flaky check", &ctx)
            .await
            .expect("turn");
        assert!(
            subtraj_lessons(&memory).is_empty(),
            "pass without a changing call -> no sub-lesson"
        );
    }

    #[test]
    fn subtraj_coverage_floor_fires_only_at_five_attempts_with_zero() {
        assert!(!subtraj_coverage_note(4, 0, 0), "below the floor");
        assert!(subtraj_coverage_note(5, 0, 0), "at the floor, empty family");
        assert!(!subtraj_coverage_note(5, 1, 0), "mined this turn");
        assert!(
            !subtraj_coverage_note(9, 0, 2),
            "family already has sub-lessons"
        );
    }

    #[test]
    fn subtraj_check_signal_rules() {
        let code = |v: i64| serde_json::json!({ "exit_code": v });
        assert_eq!(subtraj_check_signal(false, &code(0)), Some(true));
        assert_eq!(subtraj_check_signal(false, &code(1)), Some(false));
        assert_eq!(
            subtraj_check_signal(
                false,
                &serde_json::json!({ "exit_code": 0, "timed_out": true })
            ),
            Some(false),
            "timeout never passes"
        );
        assert_eq!(
            subtraj_check_signal(true, &code(0)),
            Some(false),
            "enclosing error is a fail, never a pass"
        );
        assert_eq!(
            subtraj_check_signal(false, &serde_json::json!({ "passed": true })),
            Some(true)
        );
        assert_eq!(
            subtraj_check_signal(false, &serde_json::json!({ "text": "fine" })),
            None,
            "unknown shape: no signal (never a pass)"
        );
        assert_eq!(
            subtraj_check_signal(false, &serde_json::json!("plain text")),
            None
        );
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

    // --- pc16: side-call routing (Masterplan 2.3, fake counting only) ---
    // (in this module: the `tests` module helpers above are not in
    // scope here, so the counting fake is local and the scripted
    // worker-side provider is this module's `OnceToolProvider`.)

    use std::sync::Mutex;

    /// Counting fake for side-call routing assertions: answers every
    /// call with the same scripted text and records the call count.
    struct SideCountingProvider {
        text: String,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Provider for SideCountingProvider {
        fn slug(&self) -> &str {
            "side-counting-fake"
        }
        fn default_model(&self) -> &str {
            "side-counting-fake-model"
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

    /// Count profile-fact rows (local copy of the `tests`-module
    /// helper, which is not visible from this module).
    fn side_profile_row_count(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>) -> usize {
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
    async fn side_provider_takes_reflection_and_profile_reviewer_without_it() {
        use std::sync::atomic::Ordering::SeqCst;
        // Scripted reply parseable as one profile fact; the reflector
        // simply stores it as reflection text (content irrelevant).
        let fact_reply = "[{\"kind\":\"fact\",\"text\":\"Host Side betreibt Stack Side\",\
                          \"importance\":9}]"
            .to_owned();
        // Part A (side provider set — the `PRIMECORTEX_SIDE_MODEL` wiring
        // outcome in `attach_learning`): a tool-error turn fires the
        // Reflector AND (nudge interval 0) the ProfileExtractor; both
        // must land on the SIDE provider, the Reviewer stays at zero.
        let store =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer = Arc::new(SideCountingProvider {
            text: "REVIEWER-SHOULD-NOT-RUN".to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let side = Arc::new(SideCountingProvider {
            text: fact_reply.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store)),
            reflector_provider: Some(reviewer.clone()),
            side_provider: Some(side.clone()),
            profile_store: Some(Arc::clone(&memory)),
            profile_nudge_interval: 0,
            ..AgentConfig::default()
        };
        let provider = OnceToolProvider {
            done: AtomicBool::new(false),
            name: "nope.tool",
            arguments: serde_json::json!({}),
        };
        let agent = Agent::new(Arc::new(provider), Arc::new(ToolRegistry::new()), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-side-routing".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "Host Side betreibt Stack Side", &ctx)
            .await
            .expect("turn");
        assert!(
            side.calls.load(SeqCst) >= 2,
            "side provider must serve reflector + profile (>=2), got {}",
            side.calls.load(SeqCst)
        );
        assert_eq!(
            reviewer.calls.load(SeqCst),
            0,
            "reviewer must stay untouched while a side provider is set"
        );
        assert!(
            side_profile_row_count(&memory) >= 1,
            "profile fact from the side provider must persist"
        );

        // Part B (no side provider — env unset): identical turn, both
        // side-calls go to the Reviewer exactly as before.
        let store2 =
            Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
        let memory2 = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().expect("memory"),
        ));
        let reviewer2 = Arc::new(SideCountingProvider {
            text: fact_reply,
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let cfg = AgentConfig {
            reflections: Some(Arc::clone(&store2)),
            reflector_provider: Some(reviewer2.clone()),
            profile_store: Some(Arc::clone(&memory2)),
            profile_nudge_interval: 0,
            ..AgentConfig::default()
        };
        let provider = OnceToolProvider {
            done: AtomicBool::new(false),
            name: "nope.tool",
            arguments: serde_json::json!({}),
        };
        let agent = Agent::new(Arc::new(provider), Arc::new(ToolRegistry::new()), cfg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-no-side-routing".into(),
        };
        let mut history = Vec::new();
        agent
            .run_turn(&mut history, "Host Side betreibt Stack Side", &ctx)
            .await
            .expect("turn");
        assert!(
            reviewer2.calls.load(SeqCst) >= 2,
            "without a side provider the reviewer serves both calls, got {}",
            reviewer2.calls.load(SeqCst)
        );
        assert!(side_profile_row_count(&memory2) >= 1);
    }

    #[tokio::test]
    async fn side_provider_routes_compaction_when_compactor_attached() {
        use std::sync::atomic::Ordering::SeqCst;
        // Attached Compactor chain counts on its own fake; the side
        // provider must take the summarization call instead. Without
        // `side_provider` the existing compactor-service test covers
        // the unchanged Compactor-role path.
        let compactor_fake = Arc::new(SideCountingProvider {
            text: "compactor-role summary".to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let side = Arc::new(SideCountingProvider {
            text: "side summary".to_owned(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let compactor = Arc::new(crate::Compactor::with_providers(
            vec![compactor_fake.clone()],
            crate::CompactionConfig::with_budget(200, 4),
        ));
        let cfg = AgentConfig {
            side_provider: Some(side.clone()),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            Arc::new(primecortex_provider::fake::FakeProvider::text_only("done")),
            Arc::new(ToolRegistry::new()),
            cfg,
        )
        .with_compactor(compactor);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-side-compaction".into(),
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
        let prefix_before = history[0].plain_text();
        let out = agent
            .run_turn(&mut history, "go", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "done");
        assert!(
            side.calls.load(SeqCst) >= 1,
            "side provider must summarize, got {}",
            side.calls.load(SeqCst)
        );
        assert_eq!(
            compactor_fake.calls.load(SeqCst),
            0,
            "attached compactor chain must stay untouched while side provider is set"
        );
        let joined = history
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("side summary"), "{joined}");
        assert!(
            joined.contains("compacted summary of earlier conversation"),
            "{joined}"
        );
        // Prefix unchanged by the routed compaction.
        assert_eq!(history[0].plain_text(), prefix_before);
        assert_eq!(history[0].role, Role::System);
    }

    #[tokio::test]
    async fn mid_turn_lessons_stay_append_only_for_prompt_cache() {
        #[derive(Default)]
        struct RecordingProvider {
            requests: std::sync::Mutex<Vec<CompletionRequest>>,
            step: std::sync::atomic::AtomicUsize,
        }
        #[async_trait::async_trait]
        impl Provider for RecordingProvider {
            fn slug(&self) -> &str {
                "recording"
            }
            fn default_model(&self) -> &str {
                "recording-model"
            }
            async fn stream(
                &self,
                req: CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send,
                    >,
                >,
            > {
                self.requests.lock().unwrap().push(req);
                let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let events: Vec<primecortex_types::Result<ProviderEvent>> = match idx {
                    0 => vec![
                        Ok(ProviderEvent::ToolCall(
                            primecortex_provider::ToolCallRequest {
                                id: "c1".into(),
                                name: "fs.read".into(),
                                arguments: serde_json::json!({"path": "crates/foo/widget.rs"}),
                            },
                        )),
                        Ok(ProviderEvent::Done {
                            finish_reason: "tool_calls".into(),
                            prompt_tokens: Some(10),
                            completion_tokens: Some(5),
                        }),
                    ],
                    1 => vec![
                        Ok(ProviderEvent::ToolCall(
                            primecortex_provider::ToolCallRequest {
                                id: "c2".into(),
                                name: "fs.read".into(),
                                arguments: serde_json::json!({"path": "crates/foo/widget.rs"}),
                            },
                        )),
                        Ok(ProviderEvent::Done {
                            finish_reason: "tool_calls".into(),
                            prompt_tokens: Some(12),
                            completion_tokens: Some(5),
                        }),
                    ],
                    _ => vec![
                        Ok(ProviderEvent::TextDelta("done".into())),
                        Ok(ProviderEvent::Done {
                            finish_reason: "stop".into(),
                            prompt_tokens: Some(14),
                            completion_tokens: Some(2),
                        }),
                    ],
                };
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }

        let dir =
            std::env::temp_dir().join(format!("pc-append-only-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("crates/foo")).unwrap();
        std::fs::write(dir.join("crates/foo/widget.rs"), "widget").unwrap();
        let store = Arc::new(crate::session_store::SessionStore::in_memory().unwrap());
        let memory = Arc::new(Mutex::new(
            primecortex_memory::MemoryStore::in_memory().unwrap(),
        ));
        {
            let guard = memory.lock().unwrap();
            let now = chrono::Utc::now().timestamp();
            let mut lesson = primecortex_memory::Lesson::new(
                "CACHEMARKER crates/foo/widget.rs: check widget invariant".to_owned(),
                primecortex_memory::LessonProvenance::verified(
                    "seed".to_owned(),
                    "seed".to_owned(),
                    now,
                ),
            );
            lesson.scope_glob = "crates/foo/**".to_owned();
            lesson.trigger = primecortex_memory::LessonTrigger::FirstTouch;
            lesson.force = true;
            guard.upsert_lesson(&lesson).unwrap();
        }
        let provider = Arc::new(RecordingProvider::default());
        let cfg = AgentConfig {
            reflections: Some(store),
            profile_store: Some(memory),
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            provider.clone(),
            Arc::new(primecortex_tools::builtin_registry()),
            cfg,
        );
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-append-only".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "check widget", &ctx)
            .await
            .unwrap();
        assert!(out.finished_cleanly);
        let reqs = provider.requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        // Turn-start User[0] must remain 100% byte-identical across all 3 steps!
        assert_eq!(reqs[0].messages[0], reqs[1].messages[0]);
        assert_eq!(reqs[1].messages[0], reqs[2].messages[0]);
        // Step 2 must carry the FirstTouch lesson attached to Tool[0], NOT User[0]!
        let step1_joined: String = reqs[1]
            .messages
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(step1_joined.contains("CACHEMARKER"), "{step1_joined}");
        assert!(!reqs[1].messages[0].plain_text().contains("CACHEMARKER"));
        // Prefix up to step 1's last message must stay byte-identical in step 2!
        assert_eq!(
            reqs[1].messages[..reqs[1].messages.len()],
            reqs[2].messages[..reqs[1].messages.len()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn streaming_readonly_tool_predispatch_starts_before_stream_done() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct SlowReadTool {
            started: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl primecortex_tools::Tool for SlowReadTool {
            fn definition(&self) -> primecortex_types::ToolDefinition {
                primecortex_types::ToolDefinition {
                    name: "slow.read".into(),
                    description: "read-only test tool".into(),
                    parameters: serde_json::json!({"type": "object"}),
                    requires_approval: false,
                    mutates: false,
                }
            }
            async fn run(
                &self,
                _ctx: &ToolContext,
                _args: serde_json::Value,
            ) -> primecortex_types::Result<primecortex_types::ToolOutput> {
                self.started.store(true, Ordering::SeqCst);
                Ok(primecortex_types::ToolOutput::ok(
                    serde_json::json!({"ok": true}),
                ))
            }
        }
        struct StreamingGapProvider {
            step: std::sync::atomic::AtomicUsize,
            tool_started_during_stream: Arc<AtomicBool>,
            observed_started_mid_stream: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl Provider for StreamingGapProvider {
            fn slug(&self) -> &str {
                "streaming-gap"
            }
            fn default_model(&self) -> &str {
                "streaming-gap-model"
            }
            async fn stream(
                &self,
                _req: CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send,
                    >,
                >,
            > {
                let s = self.step.fetch_add(1, Ordering::SeqCst);
                let flag = Arc::clone(&self.tool_started_during_stream);
                let obs = Arc::clone(&self.observed_started_mid_stream);
                if s == 0 {
                    let stream = futures::stream::unfold(0u8, move |stage| {
                        let flag = Arc::clone(&flag);
                        let obs = Arc::clone(&obs);
                        async move {
                            match stage {
                                0 => Some((
                                    Ok(ProviderEvent::ToolCall(
                                        primecortex_provider::ToolCallRequest {
                                            id: "t1".into(),
                                            name: "slow.read".into(),
                                            arguments: serde_json::json!({}),
                                        },
                                    )),
                                    1,
                                )),
                                1 => {
                                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                                    if flag.load(Ordering::SeqCst) {
                                        obs.store(true, Ordering::SeqCst);
                                    }
                                    Some((
                                        Ok(ProviderEvent::Done {
                                            finish_reason: "tool_calls".into(),
                                            prompt_tokens: Some(5),
                                            completion_tokens: Some(3),
                                        }),
                                        2,
                                    ))
                                }
                                _ => None,
                            }
                        }
                    });
                    Ok(Box::pin(stream))
                } else {
                    Ok(Box::pin(futures::stream::iter(vec![
                        Ok(ProviderEvent::TextDelta("finished".into())),
                        Ok(ProviderEvent::Done {
                            finish_reason: "stop".into(),
                            prompt_tokens: Some(5),
                            completion_tokens: Some(2),
                        }),
                    ])))
                }
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let observed = Arc::new(AtomicBool::new(false));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SlowReadTool {
            started: Arc::clone(&started),
        }));
        let provider = Arc::new(StreamingGapProvider {
            step: std::sync::atomic::AtomicUsize::new(0),
            tool_started_during_stream: started,
            observed_started_mid_stream: Arc::clone(&observed),
        });
        let agent = Agent::new(provider, Arc::new(reg), AgentConfig::default());
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-predispatch".into(),
        };
        let mut history = Vec::new();
        let out = agent.run_turn(&mut history, "go", &ctx).await.unwrap();
        assert!(out.finished_cleanly);
        assert_eq!(out.tools_run, vec!["slow.read".to_owned()]);
        assert!(
            observed.load(Ordering::SeqCst),
            "read-only tool must pre-dispatch while stream is still open"
        );
    }
}
