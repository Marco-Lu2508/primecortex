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
//! Independent review (W6 T45): at a clean final acceptance in a
//! workspace-changing turn, one fresh-context critic call (same
//! model, no tools) judges only the task, the changed files'
//! unified diffs (turn-start snapshots, truncated) and the
//! executed commands — never the agent's prose. `issues`
//! inject one system-style note and one more agent round;
//! `AgentConfig::review` (`off|auto|on`, default `auto` with
//! verified/answer-only skips) and `review_rounds` (1..=2) gate
//! it. See [`critic::review_decision`] for the exact rule.
//!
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
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent, Usage, UsageAccounting};
/// Harness profile type (defined in the tools crate, which the core
/// depends on — re-exported here so core-only callers need no second
/// crate path).
pub use primecortex_tools::HarnessProfile;
use primecortex_types::{
    ContentPart, Message, PrimeCortexError, Result, Role, SessionId, ToolCall,
};
use std::sync::Arc;
mod after_turn;
mod approval;
mod config;
mod core;
pub mod critic;
pub use critic::ReviewMode;
mod critic_facts;
mod critic_request;
mod critic_run;
mod dynamic_context;
mod feedback_in_session;
pub mod gate;
mod guards;
mod learning;
mod lessons;
pub(crate) use lessons::discovered_guard::contains_secret_like;
mod observer;
mod outcome;
pub(super) mod outcome_pairing;
mod runaway;
mod runaway_step;
mod runaway_stop;
mod turn;
mod turn_setup;
mod vision;

use approval::dispatch_tool_speculative;
pub use config::{
    AgentBudget, AgentConfig, ConfigHashInputs, DEFAULT_MAX_SESSION_TOKENS,
    DEFAULT_MAX_TURN_TOKENS, compute_config_hash,
};
use config::{MAX_PROFILE_PREFS_IN_PROMPT, verify_filter_enabled_from_env};
pub use core::Agent;
use dynamic_context::*;
pub use dynamic_context::{
    INJECTION_BUDGET_TOKENS_PER_SESSION, LEARNED_CONTEXT_CHARS_PER_TOKEN_ESTIMATE,
    MAX_DYNAMIC_CONTEXT_CHARS, MAX_LEARNED_CONTEXT_CHARS, MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE,
    estimate_learned_context_tokens,
};
pub use gate::AgentCallGate;
use guards::*;
pub use guards::{
    CACHE_KEEPALIVE_THRESHOLD, LOOP_GUARD_ABORT_AT, LOOP_GUARD_NUDGE_AT,
    MAX_PARALLEL_TOOL_CONCURRENCY, STALL_IDENTICAL_ERRORS, STALL_LONG_TOOL_EXEMPT,
    STALL_NO_PROGRESS_STEPS, StallMode, StallTracker, StallVerdict, TOOL_SEARCH_ABORT_AT,
    TOOL_SEARCH_BUDGET, canonical_arguments, is_quiet_stop, loop_guard_abort_text,
    loop_guard_nudge_text, stall_abort_text, stall_nudge_text, tool_call_signature,
    tool_search_budget_abort_text, tool_search_budget_text,
};
use learning::*;
pub(crate) use lessons::discovered_guard::guard_discovered_text;
pub use lessons::episodes::{capture_episode, retrieve_episodes, store_episode};
pub use lessons::episodes_config::EpisodesMode;
pub use lessons::episodes_window::retrieve_episodes_window;
pub use lessons::fact_durability::{DurabilityVerdict, gate_fact_durability};
pub use lessons::feedback_config::FeedbackReflectionMode;
pub use lessons::feedback_store::apply_feedback_reflection;
pub use lessons::holdout::{
    DEFAULT_HOLDOUT_PCT, DEFAULT_HOLDOUT_SALT, apply_holdout_assignment, assign_holdout_arm,
    parse_holdout_pct,
};
use lessons::inject::*;
pub use lessons::inject::{
    LESSON_INJECTION_MAX_CHARS, LESSON_INJECTION_TOP_K, LESSON_INJECTION_TOP_K_ERROR_EXACT,
    LESSON_INJECTION_TURN_BUDGET_CHARS,
};
pub use lessons::selection::{select_lessons_by_utility, token_overlap};
pub(crate) use lessons::signatures::tool_content_error_text;
pub use lessons::signatures::{build_lesson_signature_map, lesson_mistake_signature};
use lessons::subtraj::*;
pub use lessons::verdict::{SessionVerdict, SessionVerdictReport, record_session_verdict};
use observer::SELF_REFINE_STOP_MARKER;
pub use observer::{
    Approver, AsyncApprover, MAX_SELF_REFINE_ROUNDS, ModelStepFacts, ReviewFacts,
    SharedAsyncApprover, ToolCallFacts, TurnObserver, self_refine_continues,
};
use outcome::*;
pub use outcome::{SharedTurnObserver, TurnOutcome};
pub use primecortex_memory::{Episode, EpisodeOutcome};
pub use runaway::{
    DEFAULT_MAX_OUTPUT_TOKENS, DEGENERATE_CHAR_RUN, DEGENERATE_CORRECTIVE_NOTE,
    DEGENERATE_LINE_REPEATS, DEGENERATE_LINE_WINDOW, DEGENERATE_WHITESPACE_RUN,
    DEGENERATE_WORD_NGRAM, DEGENERATE_WORD_REPEATS, DEGENERATE_WORD_WINDOW, DegenerateGuard,
    MAX_TRUNCATION_RECOVERIES, RunawayTelemetry, estimate_aborted_tokens, is_length_finish,
    truncated_continuation_text, truncated_tool_call_text,
};
use runaway_step::{DegenerateGuards, RunawayStepState, corrective_system};
use runaway_stop::RunawayArgs;
use vision::{promote_latest_tool_vision_to_media, prune_old_tool_vision_urls};

#[cfg(test)]
mod tests;
