//! [`TurnOutcome`]: the result record of one agent turn.

use std::sync::Arc;

use super::*;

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
    /// Whether progress-based stall detection aborted the turn
    /// (Masterplan 2.6) after a replan nudge produced no further
    /// progress. `finished_cleanly` is `false` in that case and
    /// `stop_reason()` returns `"stall_aborted"`.
    pub stall_aborted: bool,
    /// Shadow mode only (Opus Runde 3): stall detection WOULD have
    /// sent its single replan nudge at some step of this turn.
    /// Always `false` in active mode, where the real nudge is
    /// visible in the transcript / `on_stall_detected`.
    pub stall_would_nudge: bool,
    /// Shadow mode only (Opus Runde 3): stall detection WOULD have
    /// aborted this turn. A turn with `stall_would_abort == true`
    /// that still finishes (verified-)successfully is a measured
    /// false abort — the denominator/numerator pair for the
    /// ≤2%-false-abort proof gate. Always `false` in active mode
    /// (see `stall_aborted`).
    pub stall_would_abort: bool,
    /// Whether the turn stopped because a configured token budget
    /// ([`AgentConfig::budget`]) was exceeded after a model call.
    /// `finished_cleanly` is `false` whenever this is `true` — a
    /// budget stop is never reported as success.
    pub budget_exhausted: bool,
    /// Whether persisting the turn through the session sink failed
    /// AFTER the turn itself succeeded (spec T7B item 10). The turn
    /// result stands either way — hosts surface this flag instead
    /// of losing a successful turn to a sink error. `false` when no
    /// sink is attached or the sink accepted the turn.
    pub persist_error: bool,
    /// Runaway-output telemetry for this turn (W5 T33): max
    /// reported step output, length finishes, degenerate aborts,
    /// truncation recoveries and the `output_truncated` /
    /// `degenerate_output` stop flags. Rendered into bench row
    /// notes and `primecortex run --mode json` done events by hosts.
    pub runaway: RunawayTelemetry,
}

impl TurnOutcome {
    /// ACP-style stop reason label for this outcome.
    #[must_use]
    pub fn stop_reason(&self) -> &'static str {
        if self.cancelled {
            "cancelled"
        } else if self.budget_exhausted {
            "budget_exhausted"
        } else if self.runaway.output_truncated {
            "output_truncated"
        } else if self.runaway.degenerate_output {
            "degenerate_output"
        } else if self.loop_guard_stopped {
            "loop_guard"
        } else if self.stall_aborted {
            "stall_aborted"
        } else if self.quiet_stop {
            "quiet_stop"
        } else if self.finished_cleanly {
            "end_turn"
        } else {
            "max_turn_requests"
        }
    }
}

/// The whole post-turn learning pass over owned/cloned handles (runs
/// inline by default, or in the `reflect_async` spawn). Best effort
/// throughout: every step swallows its errors — learning is never
/// control flow and must never fail or delay the returned outcome
/// beyond this pass itself. Cancelled turns never reach here (the
/// caller early-returns), and this fn re-checks defensively.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_learning_after_turn(
    reflections_store: Option<Arc<crate::session_store::SessionStore>>,
    reflector_provider: Option<Arc<dyn Provider>>,
    reflector_effort: String,
    profile_store: Option<Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    profile_counter: Arc<std::sync::Mutex<usize>>,
    profile_interval: usize,
    session_id: String,
    cwd: String,
    signal: crate::reflect::TurnSignal,
    history: Vec<Message>,
    injected_ids: Vec<String>,
    active_playbook_ids: Vec<String>,
    rendered_lessons: Vec<RenderedLesson>,
    lesson_call_log: Vec<String>,
    lesson_store_mode: LessonStoreMode,
    costly_success_p50_override: Option<usize>,
    tool_defs_mutates: std::collections::HashMap<String, bool>,
    structure: crate::agent::lessons::discovered::TurnStructure,
) {
    if signal.cancelled {
        return;
    }
    let mut signal = signal;
    // Costly-success gate (pc12): only a verified success can be
    // costly, and only then is the (bounded) store-history scan for
    // the task-class p50 worth doing. The effective label keeps
    // costly successes success-classified — marked via the
    // `costly_success` reflection trigger, NEVER pooled as failure.
    // Frozen p50 (Opus Runde 3): a configured override replaces the
    // history-derived median outright — the history scan is not
    // even run when the override is set.
    if signal.verified_success() {
        if costly_success_p50_override.is_none() && signal.task_p50_steps.is_none() {
            signal.task_p50_steps = historical_task_p50_steps(
                reflections_store.as_deref(),
                &session_id,
                &history,
                &cwd,
            );
        }
        signal.task_p50_steps =
            resolve_costly_p50(costly_success_p50_override, signal.task_p50_steps);
    }
    // T44 contrast families (b)/(c) key on the scope p50: a
    // discovered lesson writes under the TURN's structure scope,
    // so resolve that scope's p50 from the memory store before
    // the write passes. Same history derivation, scope-filtered
    // samples (sessions whose episodes touched this scope).
    if signal.task_p50_steps.is_none()
        && let Some(store) = &profile_store
        && let Ok(guard) = store.lock()
    {
        let probe_scope = &structure.workspace_scope;
        if !probe_scope.is_empty() {
            let stored = guard.all_lessons().unwrap_or_default();
            let mut samples: Vec<usize> = Vec::new();
            for l in &stored {
                if l.scope_glob == *probe_scope && l.injections > 0 {
                    samples.push(l.injections as usize);
                }
            }
            signal.task_p50_steps = crate::reflect::task_p50_steps(&samples);
        }
    }
    let costly_reasons = crate::reflect::costly_success_reasons(&signal);
    let label = if costly_reasons.is_empty() {
        signal.label()
    } else {
        "success"
    };
    // Reflection ONLY on verified signal (T9) AND only with a real
    // reviewer configured: no provider -> no call, nothing persisted
    // (the previous FakeProvider fallback persisted fake text).
    if crate::reflect::reflection_needed(&signal)
        && let (Some(store), Some(provider_ref)) = (&reflections_store, &reflector_provider)
    {
        let provider = Arc::clone(provider_ref);
        let reflector = crate::reflect::Reflector::new(provider)
            .with_reasoning_effort(reflector_effort.clone());
        // pc16 write path: a costly-success reflection distils into a
        // scoped lesson (verified episodes only — costly reasons
        // imply `verified_success`; the write helper re-checks, and
        // test/verifier-touching episodes are refused there).
        let mut distilled_lesson_text: Option<String> = None;
        if !costly_reasons.is_empty() {
            if let Ok(reflection) = reflector
                .reflect_costly_success_on_turn(
                    store,
                    &session_id,
                    &costly_reasons,
                    &history,
                    Vec::new(),
                )
                .await
            {
                distilled_lesson_text = Some(reflection.text);
            }
        } else {
            let outcome = if signal.user_correction && label == "success" {
                "failure"
            } else {
                label
            };
            let _ = reflector
                .reflect_on_turn(store, &session_id, outcome, &history, Vec::new())
                .await;
        }
        if let Some(text) = &distilled_lesson_text {
            write_distilled_lesson(
                profile_store.as_ref(),
                lesson_store_mode,
                &session_id,
                &cwd,
                &history,
                &signal,
                text,
            );
        }
    }
    // MemRL second half: reward/penalise the recall ids injected at
    // turn start (1.0 for a clean turn without tool errors, else 0).
    if !injected_ids.is_empty()
        && let Some(store) = &profile_store
        && let Ok(guard) = store.lock()
    {
        let reward = if signal.finished_cleanly && !signal.tool_errors {
            1.0f32
        } else {
            0.0f32
        };
        for id in &injected_ids {
            let _ = guard.record_memory_outcome(id, reward);
        }
    }
    // Playbook attribution for the bullets rendered this turn.
    attribute_playbook_outcome(profile_store.as_ref(), &active_playbook_ids, label);
    // pc16 lesson attribution: exactly the lessons rendered this
    // turn, strict action-predicate followed proxy, verified-success
    // as task_passed (see `attribute_rendered_lessons`).
    attribute_rendered_lessons(
        profile_store.as_ref(),
        lesson_store_mode,
        &rendered_lessons,
        &lesson_call_log,
        &signal,
    );
    extract_profile_after_turn(
        profile_store.as_ref(),
        reflector_provider.as_ref(),
        &reflector_effort,
        &profile_counter,
        profile_interval,
        &history,
        signal.finished_cleanly,
    )
    .await;
    expel_and_curate_after_turn(
        profile_store.as_ref(),
        reflector_provider.as_ref(),
        &session_id,
        lesson_store_mode,
        &history,
        &cwd,
        label,
        &signal,
    )
    .await;
    // pc27 sub-trajectory mining: runs on EVERY label (a failed or
    // neutral episode may still hold a verified fail→fix→pass
    // segment). It never relabels the turn: `label` above (and the
    // pool write inside `expel_and_curate_after_turn`) stay
    // untouched — no success pooling from a sub-pass. Cancelled
    // turns never reach here (`signal.cancelled` returned early).
    let segments = mine_sub_trajectories(&history, &cwd, &tool_defs_mutates);
    let written_sub = write_sub_trajectory_lessons(
        profile_store.as_ref(),
        lesson_store_mode,
        &session_id,
        &cwd,
        &history,
        &segments,
    );
    if written_sub > 0 {
        eprintln!(
            "primecortex: sub-trajectory lessons mined: {written_sub} \
             (session {session_id}, episode label remains {label})"
        );
    }
    // T32 discovered procedures: fail→changed-retry / verify
    // fail→pass / long-exploration patterns from THIS clean turn,
    // template-distilled unless a real reflector provider is
    // configured, fingerprint-scoped, guard-sanitized. Runs
    // independently of the verified-reflection gate above — that
    // independence is the point (browser/CLI discovery turns carry
    // no verification evidence).
    let written_disc = super::lessons::discovered::write_discovered_lessons(
        profile_store.as_ref(),
        lesson_store_mode,
        reflector_provider.as_ref(),
        &session_id,
        &cwd,
        &structure,
        &history,
        &signal,
    )
    .await;
    if written_disc > 0 {
        eprintln!(
            "primecortex: discovered-procedure lessons mined: {written_disc} \
             (session {session_id})"
        );
    }
    // pc27 coverage floor: ≥5 failed checks in this turn's family
    // (the expel task slug), nothing mined, and no sub-lesson
    // stored for the slug — warn once per qualifying turn.
    let failed_checks = subtraj_failed_check_count(&history);
    if failed_checks >= SUB_TRAJECTORY_COVERAGE_MIN_ATTEMPTS && written_sub == 0 {
        let slug = expel_task_slug(&history, &cwd);
        let stored_sub = profile_store
            .as_ref()
            .and_then(|store| store.lock().ok())
            .map(|guard| {
                guard
                    .lessons_for_scope("lesson-probe.rs")
                    .map(|hits| {
                        hits.iter()
                            .filter(|l| {
                                l.provenance.sub_trajectory
                                    && l.provenance.source_session == session_id
                            })
                            .count()
                    })
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        if subtraj_coverage_note(failed_checks, written_sub, stored_sub) {
            eprintln!(
                "primecortex: WARN sub-trajectory coverage floor: task family \
                 {slug} had {failed_checks} failed check(s) this turn and mined \
                 0 verified sub-lessons (floor {SUB_TRAJECTORY_COVERAGE_MIN_ATTEMPTS} attempts)"
            );
        }
    }
}

/// Playbook counter attribution: verified-success turns bump
/// `helpful`, failure turns bump `harmful`, neutral turns touch
/// nothing — for exactly the bullet ids rendered this turn. Uses
/// the existing store upsert (`save_playbook_entry` re-renders the
/// counters into the entry text) because the memory crate exposes
/// no dedicated outcome API yet; best effort, errors swallowed.
pub(super) fn attribute_playbook_outcome(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    active_ids: &[String],
    label: &str,
) {
    let bump_helpful = label == "success";
    if active_ids.is_empty() || !(bump_helpful || label == "failure") {
        return;
    }
    let Some(store) = profile_store else {
        return;
    };
    let Ok(guard) = store.lock() else {
        return;
    };
    let Ok(entries) = primecortex_memory::load_playbook(&guard) else {
        return;
    };
    let now = chrono::Utc::now().timestamp();
    for id in active_ids {
        if let Some(mut entry) = entries.iter().find(|e| &e.id == id).cloned() {
            if bump_helpful {
                entry.helpful += 1;
            } else {
                entry.harmful += 1;
            }
            entry.updated_at = now;
            let _ = primecortex_memory::save_playbook_entry(&guard, &entry);
        }
    }
}

/// Post-turn profile extraction (best effort, never fails the turn):
/// Hermes-style nudge — every Nth completed turn
/// (`profile_nudge_interval`, default 10; `0` = every turn).
/// LEARN-14: the interval rate-limits ALL turns — failure turns no
/// longer bypass it (a failure-heavy workload previously fired an
/// unbounded-rate extraction side call on every non-clean turn);
/// every turn advances the same counter. Loads the top related
/// existing facts for dedup, extracts via the Reviewer provider,
/// persists ADD-only (see [`crate::profile`]).
async fn extract_profile_after_turn(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    provider: Option<&Arc<dyn Provider>>,
    reasoning_effort: &str,
    counter: &std::sync::Mutex<usize>,
    interval_cfg: usize,
    history: &[Message],
    _finished_cleanly: bool,
) {
    let (Some(store), Some(provider)) = (profile_store, provider) else {
        return;
    };
    // `Mutex<MemoryStore>`: the store holds its state behind a
    // lock, so the raw store cannot sit in an `Arc` on the shared
    // Agent. Lock briefly per call below; a poisoned lock skips
    // extraction (best effort, never fails the turn).
    // NOTE: no FakeProvider fallback here (unlike reflection):
    // without a configured Reviewer there is no model call at all —
    // in fake mode the CLI still wires the deterministic fake as
    // Reviewer, whose non-JSON reply parses to nothing.
    let interval = interval_cfg.min(1_000);
    let should_run = if interval == 0 {
        true
    } else if let Ok(mut count) = counter.lock() {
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
    // Transcript tail first: keys the FTS dedup context. The store
    // lock is NOT held across the provider await (the guard is not
    // `Send`): recall → drop → extract → lock again only to persist.
    // A concurrent turn may interleave; ADD-only + dedup-at-persist
    // keeps that safe.
    let tail = crate::profile::transcript_tail(history);
    let existing = {
        let Ok(guard) = store.lock() else {
            return; // poisoned store lock: skip, never fail the turn
        };
        crate::profile::related_profile_context(&guard, &tail)
    };
    let extractor = crate::profile::ProfileExtractor::new(Arc::clone(provider))
        .with_reasoning_effort(reasoning_effort.to_owned());
    let facts = extractor.extract(&tail, &existing).await;
    if !facts.is_empty()
        && let Ok(guard) = store.lock()
    {
        let _ = crate::profile::persist_profile_facts(&guard, &facts);
    }
}

/// ExpeL pool + ACE curator after a non-cancelled turn (best effort,
/// deterministic core, never fails the turn):
///
/// - **ExpeL pool**: only `success`/`failure` labels pool (via
///   `primecortex_memory::expel::pool_add_with_signature`, slug tag
///   plus state-signature tags) with a compact lesson summary
///   derived from the turn itself — the pool summary itself is
///   deterministic. When the pool for this task then holds both
///   sides, ONE deterministic insight is persisted (deduped,
///   Wave 4 specificity-gated in `maybe_add_expel_insight`), and
///   the current turn's side completes a success/failure pair for
///   episode-grounded pair distillation (Wave 4 item 3b:
///   `maybe_distill_pair_lesson`, one Reviewer call, best-effort —
///   provider absence or parse failure silently keeps the
///   template-only behaviour; the async post-turn path is unchanged,
///   so this stays off the turn's critical path).
/// - **ACE curator**: runs regardless of label when the stored
///   playbook reports `needs_refine`, with candidates from the
///   deterministic `distill_lessons` fallback (`provider = None`).
///   Wave 4: that `provider = None` ACE path maintains
///   counters/pruning only — it must never produce injectable
///   lessons; injectable lessons come from pair distillation and
///   costly-success distillation, both store-side specificity-gated.
///
/// Requires `profile_store`; without it this is a no-op — also what
/// `PRIMECORTEX_LEARNING=0` produces at attach time. The store lock
/// is never held across an await.
#[allow(clippy::too_many_arguments)]
async fn expel_and_curate_after_turn(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    pair_provider: Option<&Arc<dyn Provider>>,
    session_id: &str,
    lesson_store_mode: LessonStoreMode,
    history: &[Message],
    cwd: &str,
    label: &str,
    signal: &crate::reflect::TurnSignal,
) {
    let Some(store) = profile_store else {
        return;
    };
    // LEARN-4: a `success` LABEL (clean finish + tools ran) is not
    // evidence — only a VERIFIED success (real check evidence or an
    // explicit checker pass) pools on the success side. Unverified
    // clean turns pool nothing (neutral), so ExpeL pairs and pair
    // distillation can never mint "verified" lessons from activity.
    let pool_success: Option<bool> = match label {
        "success" if signal.verified_success() => Some(true),
        "failure" => Some(false),
        _ => None, // neutral or unverified: never pooled
    };
    if let Some(success) = pool_success {
        // Slug stays the pair-comparison key (fallback); the state
        // signature (repo / touched paths / error class) rides along
        // as `sig-…` tags so future turns retrieve this episode by
        // situation — at turn start and on tool error — not by slug.
        let task = expel_task_slug(history, cwd);
        let summary = expel_turn_summary(history, label);
        let signature = state_signature_for_turn(history, cwd, signal);
        if let Ok(guard) = store.lock()
            && primecortex_memory::expel::pool_add_with_signature(
                &guard, &task, summary, success, &signature,
            )
            .is_ok()
        {
            maybe_add_expel_insight(&guard, &task);
        }
        // Wave 4 pair distillation: when the pool now holds both
        // sides, distill one injectable lesson from the pair
        // (best-effort; see `maybe_distill_pair_lesson`).
        maybe_distill_pair_lesson(
            store,
            pair_provider,
            session_id,
            lesson_store_mode,
            &task,
            label,
            history,
            cwd,
            signal,
        )
        .await;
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
    let tail = crate::profile::transcript_tail(history);
    let candidates = primecortex_memory::distill_lessons(&tail, label, None).await;
    if let Ok(guard) = store.lock() {
        let _ = primecortex_memory::curator_cycle(&guard, &candidates);
    }
}

/// Wave 4 pair distillation (item 3b): when the ExpeL pool for
/// `task` holds both a success and a failure entry, distill ONE
/// injectable lesson from the pair via
/// [`super::lessons::distill::distill_pair_lesson`] (episode-token
/// grounded) and `upsert_lesson` it with verified provenance from
/// the success episode. The current turn's side renders as a full
/// episode digest; the pooled other side contributes its summary
/// text. Pool entries carry no session id, so `trace_ref` is the
/// success pool entry id and `source_session` is the current
/// session only when the current turn IS the success side (else
/// the success entry id — documented honest fallback, never a
/// fabricated session). Best effort throughout: no provider,
/// frozen/off mode, no complete pair, provider/parse failure or a
/// refused upsert silently keep today's template-only behaviour.
/// The store lock is never held across the provider await.
#[allow(clippy::too_many_arguments)]
async fn maybe_distill_pair_lesson(
    store: &Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>,
    pair_provider: Option<&Arc<dyn Provider>>,
    session_id: &str,
    lesson_store_mode: LessonStoreMode,
    task: &str,
    label: &str,
    history: &[Message],
    cwd: &str,
    signal: &crate::reflect::TurnSignal,
) {
    let Some(provider) = pair_provider else {
        return;
    };
    if !lesson_store_mode.allows_writes() {
        return;
    }
    // LEARN-4: pair distillation mints VERIFIED provenance, so the
    // success side must be THIS turn, verified. A pooled success
    // entry from an earlier unverified turn carries no evidence
    // flag — when the current turn is the failure side we refuse
    // rather than laundering that entry into a verified lesson.
    if label != "success" || !signal.verified_success() {
        return;
    }
    let pair = {
        let Ok(guard) = store.lock() else {
            return;
        };
        expel_pair_entries(&guard, task)
    };
    let Some((success, failure)) = pair else {
        return;
    };
    let current_digest = crate::reflect::render_episode_digest(history);
    let (success_digest, failure_digest) = if label == "success" {
        (current_digest, failure.text.clone())
    } else {
        (success.text.clone(), current_digest)
    };
    let Some(mechanism) =
        super::lessons::distill::distill_pair_lesson(&success_digest, &failure_digest, provider)
            .await
    else {
        return;
    };
    let touched = state_signature_for_turn(history, cwd, signal).touched_paths;
    let scope_glob = validated_pair_scope_hint(mechanism.scope_hint.as_deref(), &touched);
    let probe = touched
        .first()
        .cloned()
        .unwrap_or_else(|| "lesson-probe.rs".to_owned());
    let Ok(guard) = store.lock() else {
        return;
    };
    let normalized_new = primecortex_memory::normalize_text(&mechanism.rule);
    if let Ok(existing) = guard.lessons_for_scope(&probe)
        && existing
            .iter()
            .any(|l| primecortex_memory::normalize_text(&l.text) == normalized_new)
    {
        return; // identical pair lesson already stored for this scope
    }
    let source_session = if label == "success" {
        session_id.to_owned()
    } else {
        success.id.to_string()
    };
    // T44: ledger consult + structure for pair-distilled lessons.
    // A pair is by construction contrast (success vs failure of the
    // same task) — recorded as in-turn recovery evidence.
    if let Ok(Some(prior)) = guard.ledger_lookup(
        &primecortex_memory::rejected_text_hash(&mechanism.rule),
        &scope_glob,
    ) {
        tracing::debug!(
            scope = %scope_glob,
            reason = %prior.reason,
            "pair-distilled lesson dropped: present in rejected ledger"
        );
        return;
    }
    let mut lesson = primecortex_memory::Lesson::new(
        mechanism.rule.clone(),
        primecortex_memory::LessonProvenance::verified(
            success.id.to_string(),
            source_session,
            chrono::Utc::now().timestamp(),
        ),
    );
    lesson.scope_glob = scope_glob.clone();
    lesson.trigger = primecortex_memory::LessonTrigger::parse(&mechanism.trigger);
    lesson.error_signature = mechanism.error_hint.clone();
    let mut structure = primecortex_memory::parse_when_prefix(&mechanism.rule);
    if structure.is_empty() {
        structure.situation = "this task's success/failure pair".to_owned();
        structure.action = mechanism.rule.clone();
    }
    structure.why = "success/failure pair contrast".to_owned();
    structure.add_contrast(primecortex_memory::CONTRAST_IN_TURN_RECOVERY);
    lesson.structure = structure;
    lesson.text = primecortex_memory::render_structured(&lesson.structure, &mechanism.rule);
    let _ = guard.upsert_lesson(&lesson);
}

/// Scope for a pair-distilled lesson (LEARN-4): the provider's
/// `scope_hint` is accepted only when it is grounded in this
/// episode — non-empty, not a bare global (`**`/`*`), and matching
/// at least one touched path. Anything else (absent, global, or a
/// never-matching invention) falls back to the touched-derived
/// scope ([`lesson_scope_from_touched`]).
pub(super) fn validated_pair_scope_hint(hint: Option<&str>, touched: &[String]) -> String {
    let derived = lesson_scope_from_touched(touched);
    let Some(hint) = hint.map(str::trim).filter(|h| !h.is_empty()) else {
        return derived;
    };
    if hint == "**" || hint == "*" {
        return derived;
    }
    if touched
        .iter()
        .any(|p| primecortex_memory::lessons::scope_matches(hint, p))
    {
        hint.to_owned()
    } else {
        derived
    }
}

#[cfg(test)]
mod tests {
    use super::validated_pair_scope_hint;

    // LEARN-4: provider-chosen scopes are grounded or replaced.
    #[test]
    fn pair_scope_hint_grounded_or_derived() {
        let touched = vec!["migrations/0003_add_orders_email.sql".to_owned()];
        assert_eq!(
            validated_pair_scope_hint(Some("migrations/**"), &touched),
            "migrations/**",
            "hint matching a touched path is kept"
        );
        assert_eq!(
            validated_pair_scope_hint(Some("**"), &touched),
            "migrations/**",
            "bare global hint falls back to the derived scope"
        );
        assert_eq!(
            validated_pair_scope_hint(Some("evil/**"), &touched),
            "migrations/**",
            "never-matching hint falls back to the derived scope"
        );
        assert_eq!(
            validated_pair_scope_hint(None, &touched),
            "migrations/**",
            "absent hint derives from touched paths"
        );
        assert_eq!(
            validated_pair_scope_hint(Some("**"), &[]),
            "",
            "no touched paths and a global hint derive the global scope"
        );
    }
}
