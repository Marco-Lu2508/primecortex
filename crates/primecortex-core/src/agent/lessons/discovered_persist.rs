//! Discovered-procedure store write (T44 part): guard ->
//! ledger -> specificity -> structure/contrast assembly ->
//! upsert + evidence rows. Split out of `discovered_write`
//! (templates/distillation/guard stay there) for the
//! file-size cap.

use std::sync::Arc;

use primecortex_memory::lessons::LessonStoreMode;
use primecortex_provider::Provider;
use primecortex_types::Message;

use super::super::*;
use super::discovered::TurnStructure;
use super::discovered_detect::detect_discovered;
use super::discovered_write::{distill_live, final_answer_of, scope_for, template_lesson};

/// Write discovered-procedure lessons for one cleanly finished
/// turn (T32 write path): detection → template/reflector draft →
/// guard → specificity → `upsert_lesson` under the turn-start
/// structure fingerprint, provenance `sub_trajectory`, trigger
/// `task_start` (so a matching next instance sees it in its
/// FIRST request). The instrument-edit refusal mirrors the other
/// lesson writers. Best effort throughout; returns how many
/// patterns were stored (a dedupe hit counts as stored).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_discovered_lessons(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    lesson_store_mode: LessonStoreMode,
    provider: Option<&Arc<dyn Provider>>,
    session_id: &str,
    cwd: &str,
    structure: &TurnStructure,
    history: &[Message],
    signal: &crate::reflect::TurnSignal,
) -> usize {
    if !lesson_store_mode.allows_writes()
        || !signal.finished_cleanly
        || signal.cancelled
        || signal.steps_exhausted
        || signal.loop_guard_stopped
        || signal.quiet_stop
    {
        return 0;
    }
    let Some(store) = profile_store else {
        return 0;
    };
    let facts = detect_discovered(history, cwd);
    if facts.is_empty() {
        return 0;
    }
    let mutating = episode_mutating_touched_paths(history, cwd);
    if mutating.iter().any(|p| path_is_test_or_verifier(p))
        && !prompt_explicitly_requests_tests(history)
    {
        return 0;
    }
    let task_prompt = history
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map_or_else(String::new, Message::plain_text);
    let final_answer = final_answer_of(history);
    let now = chrono::Utc::now().timestamp();
    let mut written = 0usize;
    for fact in &facts {
        let draft = distill_live(fact, provider, history).await;
        // Guard the draft; a refused draft (secret/answer leak)
        // falls back to the deterministic template, itself guarded.
        let text = super::discovered_guard::guard_discovered_text_with_prompt(
            &draft,
            &final_answer,
            cwd,
            &task_prompt,
        )
        .or_else(|| {
            super::discovered_guard::guard_discovered_text_with_prompt(
                &template_lesson(fact),
                &final_answer,
                cwd,
                &task_prompt,
            )
        });
        let Some(text) = text else {
            continue;
        };
        let scope_glob = scope_for(structure, fact, history);
        // T44: ledger consult (silent drop with a debug line) —
        // a previously refused proposal of this exact text in this
        // scope is never re-proposed, whatever pattern produced it.
        {
            let text_hash = primecortex_memory::rejected_text_hash(&text);
            if let Ok(guard) = store.lock()
                && let Ok(Some(prior)) = guard.ledger_lookup(&text_hash, &scope_glob)
            {
                tracing::debug!(
                    text_hash = %text_hash,
                    scope = %scope_glob,
                    reason = %prior.reason,
                    "discovered lesson dropped: present in rejected ledger"
                );
                continue;
            }
        }
        let verdict =
            primecortex_memory::lessons::check_lesson_specificity(&text, &scope_glob, None);
        if !verdict.passed {
            if let Ok(guard) = store.lock() {
                let _ = guard.ledger_reject(
                    &text,
                    &scope_glob,
                    primecortex_memory::REJECT_SPECIFICITY,
                    &verdict.reason,
                );
            }
            continue;
        }
        // T44 structured lesson: situation/action/why + evidence,
        // generalised (task prompt is the parameter source) and
        // contrast-gated (auto lessons without contrast evidence
        // store as candidates — never injected).
        let generalised = primecortex_memory::generalise_lesson_text(&text, &task_prompt);
        let contrast = super::discovered_structure::contrast_for(fact, signal);
        let mut structure = super::discovered_structure::structure_for(
            fact,
            session_id,
            history,
            contrast,
            signal.steps,
        );
        // T44: generalise the structured parts themselves (the
        // rendered text is rebuilt from them, so an instance value
        // inside `action` must slot there, not only in `text`).
        structure.situation =
            primecortex_memory::generalise_lesson_text(&structure.situation, &task_prompt);
        structure.action =
            primecortex_memory::generalise_lesson_text(&structure.action, &task_prompt);
        // T44 item 3c: recurrence — the same normalised lesson
        // proposed by another session in this scope.
        let normalized = primecortex_memory::normalize_text(&generalised);
        if let Ok(guard) = store.lock()
            && let Ok(prior) = primecortex_memory::same_scope_recurrences(
                &guard,
                &scope_glob,
                &normalized,
                session_id,
            )
            && prior >= 1
        {
            structure.add_contrast(primecortex_memory::CONTRAST_RECURRENCE);
        }
        let mut lesson = primecortex_memory::Lesson::new(
            generalised.clone(),
            primecortex_memory::LessonProvenance::sub_trajectory(
                session_id.to_owned(),
                session_id.to_owned(),
                now,
            ),
        );
        lesson.scope_glob = scope_glob.clone();
        lesson.trigger = primecortex_memory::LessonTrigger::TaskStart;
        lesson.structure = structure;
        lesson.text = primecortex_memory::render_structured(&lesson.structure, &generalised);
        if !lesson.structure.has_contrast() {
            lesson.injectable = false;
        }
        let mut guard_opt = None;
        if let Ok(guard) = store.lock() {
            guard_opt = Some(guard);
        }
        let Some(guard) = guard_opt else {
            continue;
        };
        match guard.upsert_lesson(&lesson) {
            Ok(stored_id) if !stored_id.is_empty() => {
                lesson.id = stored_id;
                // Evidence rows behind the structured claims.
                let slice = super::discovered_structure::slice_evidence(history);
                if let Some(evidence) = &lesson.structure.evidence {
                    let _ = guard.append_lesson_evidence(&primecortex_memory::LessonEvidenceRow {
                        lesson_id: lesson.id.clone(),
                        session_id: evidence.session_id.clone(),
                        turn: evidence.turn,
                        seq: 0,
                        first_step: evidence.first_step,
                        last_step: evidence.last_step,
                        call_hashes: slice.call_hashes,
                        recorded_at: now,
                    });
                }
                // T51 cause 1: a candidate is NOT a rejection —
                // no ledger row. Re-proposals merge by recurrence
                // in the store (see `upsert_lesson` candidate arm)
                // and promote when a second session arrives.
                written += 1;
            }
            Ok(_) => {} // ledger-empty id: dropped silently above
            Err(e) => {
                if std::env::var("PC_GUARD_PROBE").is_ok() {
                    eprintln!("PERSIST_UPSERT_ERR: {e} :: text={:?}", lesson.text);
                }
            }
        }
    }
    written
}
