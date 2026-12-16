//! Pair distillation + scope-p50 resolution (moved out of
//! `outcome.rs` for the size cap): `maybe_distill_pair_lesson`
//! with its T44 ledger consult and structure assembly, and the
//! scope-p50 helper the post-turn pass calls before the writes.

use std::sync::Arc;

use primecortex_memory::lessons::LessonStoreMode;
use primecortex_provider::Provider;
use primecortex_types::Message;

use super::learning::expel_pair_entries;
use super::lessons::inject::state_signature_for_turn;
use super::outcome::validated_pair_scope_hint;

/// Resolve the scope p50 for contrast gating (T44 families
/// (b)/(c)): the turn's structure scope samples. Extracted from
/// `run_learning_after_turn` (size cap); behaviour unchanged.
pub(super) fn resolve_scope_p50(
    signal: &mut crate::reflect::TurnSignal,
    profile_store: &Option<Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    structure: &crate::agent::lessons::discovered::TurnStructure,
) {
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
pub(super) async fn maybe_distill_pair_lesson(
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
