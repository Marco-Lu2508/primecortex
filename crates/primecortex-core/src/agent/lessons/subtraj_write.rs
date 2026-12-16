//! Sub-trajectory lesson writing (T44): the ledger consult,
//! structure/evidence assembly and store write for mined
//! segments (split out of `subtraj.rs` for the file-size cap;
//! mining + attribution stay there).

use std::sync::Arc;

use primecortex_memory::lessons::LessonStoreMode;
use primecortex_types::Message;

use super::super::*;
use super::subtraj::SubTrajectory;

/// Persist mined sub-trajectories as narrow lessons (pc27 write
/// path): trigger `on_failure`, signature = the segment's
/// normalized first-failure signature, scope from the segment's
/// affected paths, text = the changing calls' excerpt. Provenance
/// is [`LessonProvenance::sub_trajectory`] — `verified_outcome`
/// stays `false`; the store admits the row through the sub flag
/// (the whole-episode gate is unchanged). Episodes whose mutating
/// calls touched test/verifier files write NOTHING (same
/// instrument-editing refusal as [`write_distilled_lesson`]).
/// Dedup: an identical (scope, signature, normalized text) lesson
/// already stored is not rewritten. Best effort throughout.
/// Returns the number of lessons actually written.
pub(in crate::agent) fn write_sub_trajectory_lessons(
    profile_store: Option<&Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    lesson_store_mode: LessonStoreMode,
    session_id: &str,
    cwd: &str,
    history: &[Message],
    segments: &[SubTrajectory],
) -> usize {
    if !lesson_store_mode.allows_writes() || segments.is_empty() {
        return 0;
    }
    let mutating = episode_mutating_touched_paths(history, cwd);
    if mutating.iter().any(|p| path_is_test_or_verifier(p))
        && !prompt_explicitly_requests_tests(history)
    {
        return 0;
    }
    let Some(store) = profile_store else {
        return 0;
    };
    let Ok(guard) = store.lock() else {
        return 0;
    };
    let now = chrono::Utc::now().timestamp();
    let mut written = 0usize;
    for segment in segments {
        // T35 item 3: shared validator gate before the write.
        if !primecortex_memory::lessons_quality::validate_lesson_text(&segment.text).passed {
            let _ = guard.ledger_reject(
                &segment.text,
                &segment.scope_glob,
                primecortex_memory::REJECT_QUALITY,
                "sub-trajectory validator refusal",
            );
            continue;
        }
        // T44 ledger consult: a matching refused proposal drops
        // silently here too.
        {
            let text_hash = primecortex_memory::rejected_text_hash(&segment.text);
            if let Ok(Some(prior)) = guard.ledger_lookup(&text_hash, &segment.scope_glob) {
                tracing::debug!(
                    text_hash = %text_hash,
                    scope = %segment.scope_glob,
                    reason = %prior.reason,
                    "sub-trajectory lesson dropped: present in rejected ledger"
                );
                continue;
            }
        }
        let normalized_new = primecortex_memory::normalize_text(&segment.text);
        let duplicate = guard
            .lessons_for_error(&segment.signature)
            .map(|hits| {
                hits.iter().any(|l| {
                    l.trigger == primecortex_memory::LessonTrigger::OnFailure
                        && l.scope_glob == segment.scope_glob
                        && primecortex_memory::normalize_text(&l.text) == normalized_new
                })
            })
            .unwrap_or(false);
        if duplicate {
            continue;
        }
        let mut lesson = primecortex_memory::Lesson::new(
            segment.text.clone(),
            primecortex_memory::LessonProvenance::sub_trajectory(
                session_id.to_owned(),
                session_id.to_owned(),
                now,
            ),
        );
        lesson.scope_glob = segment.scope_glob.clone();
        lesson.trigger = primecortex_memory::LessonTrigger::OnFailure;
        lesson.error_signature = Some(segment.signature.clone());
        // T44 structure + contrast (a): the segment IS an in-turn
        // fail→fix→pass contrast, by construction.
        lesson.structure = primecortex_memory::LessonStructure {
            situation: segment.situation.clone(),
            action: segment.action.clone(),
            why: "failed check, then fixed and passed in-turn".to_owned(),
            evidence: Some(primecortex_memory::LessonEvidence {
                session_id: session_id.to_owned(),
                turn: super::discovered_structure::turn_ordinal(history),
                first_step: segment.first_step,
                last_step: segment.last_step,
            }),
            contrast: vec![primecortex_memory::CONTRAST_IN_TURN_RECOVERY.to_owned()],
        };
        lesson.text = primecortex_memory::render_structured(&lesson.structure, &segment.text);
        match guard.upsert_lesson(&lesson) {
            Ok(stored_id) if !stored_id.is_empty() => {
                let _ = guard.append_lesson_evidence(&primecortex_memory::LessonEvidenceRow {
                    lesson_id: stored_id,
                    session_id: session_id.to_owned(),
                    turn: lesson.structure.evidence.as_ref().map_or(1, |e| e.turn),
                    seq: 0,
                    first_step: segment.first_step,
                    last_step: segment.last_step,
                    call_hashes: segment.call_hashes.clone(),
                    recorded_at: now,
                });
                written += 1;
            }
            _ => {}
        }
    }
    written
}
