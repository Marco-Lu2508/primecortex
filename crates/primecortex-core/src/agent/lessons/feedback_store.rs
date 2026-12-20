//! T53 feedback item storage: lesson/fact writes through the
//! T44/T52 gates and supersession. See `feedback_reflect.rs`
//! for the reviewer call and parsing.

use primecortex_memory::{Lesson, LessonProvenance, LessonStructure, MemoryStore};
use primecortex_types::Result;

use super::feedback_config::FeedbackReflectionMode;
use super::feedback_facts::store_feedback_fact;
use super::feedback_reflect::{
    FEEDBACK_REFLECTION_SYSTEM, FEEDBACK_REFLECTION_USER, FeedbackItem, FeedbackItemKind,
    FeedbackReflectionReport, JudgedOutcome, parse_feedback_reply, transcript_tail,
};
use super::verdict::SessionVerdict;
use crate::session_store::SessionStore;

/// Phase 1 (no store lock held): decide + run the reviewer
/// call. Returns the parsed items and tokens, or `None` when
/// the reflection must not run (mode gate / no reviewer / fake).
pub async fn run_feedback_reviewer(
    sessions: &SessionStore,
    session_id: &str,
    verdict: &SessionVerdict,
    history: &[primecortex_types::Message],
    mode: FeedbackReflectionMode,
    reviewer: Option<std::sync::Arc<dyn primecortex_provider::Provider>>,
    fake_live: bool,
) -> Option<(JudgedOutcome, Vec<FeedbackItem>, (u64, u64))> {
    let has_feedback = verdict
        .feedback
        .as_deref()
        .is_some_and(|f| !f.trim().is_empty());
    if !mode.triggers_outcome(verdict.outcome, verdict.needs_reflection, has_feedback) {
        return None;
    }
    let reviewer = reviewer?;
    if fake_live && reviewer.slug() == "fake" {
        eprintln!("primecortex: feedback reflection skipped (fake provider); nothing persisted");
        return None;
    }
    let owned_history: Vec<primecortex_types::Message>;
    let messages: &[primecortex_types::Message] = if history.is_empty() {
        match sessions.load_by_str(session_id) {
            Ok((_session, stored)) => {
                owned_history = stored;
                &owned_history
            }
            Err(_) => &[],
        }
    } else {
        history
    };
    let tail = transcript_tail(messages);
    let feedback = verdict.feedback.as_deref().unwrap_or_default();
    let outcome = match verdict.outcome {
        Some(true) => "passed",
        Some(false) => "failed",
        None => "unknown — judge from the feedback",
    };
    let user = FEEDBACK_REFLECTION_USER
        .replace("{outcome}", outcome)
        .replace("{feedback}", feedback)
        .replace("{tail}", &tail);
    let req = primecortex_provider::CompletionRequest {
        system: FEEDBACK_REFLECTION_SYSTEM.to_owned(),
        messages: vec![primecortex_types::Message::user(user)],
        tools: Vec::new(),
        reasoning_effort: String::new(),
        max_tokens: Some(primecortex_provider::side_call_budget()),
        response_format: None,
    };
    let outcome_call =
        primecortex_provider::run_side_call(&reviewer, req, "feedback-reflection").await;
    let reply = outcome_call.text;
    let tokens = (
        u64::from(outcome_call.prompt_tokens),
        u64::from(outcome_call.completion_tokens),
    );
    eprintln!(
        "primecortex: feedback reflection session={session_id} items_reply_chars={} tokens_in={} tokens_out={}",
        reply.len(),
        tokens.0,
        tokens.1
    );
    let (judged, mut items) = parse_feedback_reply(&reply);
    // T62: when caller outcome is unknown (not explicitly failed) and
    // the reviewer judged the feedback as unclear, clear items so bare
    // acknowledgment feedback never stores self-invented facts/lessons.
    if verdict.outcome.is_none() && !verdict.needs_reflection && judged == JudgedOutcome::Unclear {
        items.clear();
    }
    Some((judged, items, tokens))
}

/// Phase 2 (store lock held, no await): store parsed items.
pub fn store_feedback_items(
    memory: &MemoryStore,
    session_id: &str,
    cwd: &str,
    items: &[FeedbackItem],
    tokens: (u64, u64),
    judged: JudgedOutcome,
) -> Result<FeedbackReflectionReport> {
    // T54: record the judgment for reporting (never counters).
    let _ = memory.set_judged_outcome(session_id, judged.as_option());
    let mut report = FeedbackReflectionReport {
        ran: true,
        items_written: 0,
        lesson_id: None,
        fact_ids: Vec::new(),
        tokens,
        judged,
    };
    // T54 gating: a passed judgment stores FACT lines only
    // (facts-from-successes); lessons/corrections need a
    // failed judgment (or explicit caller failed verdict).
    let passed_judged = judged == JudgedOutcome::Passed;
    let max_facts = super::fact_merge::feedback_max_facts();
    let mut facts_seen = 0usize;
    let mut lessons_seen = 0usize;
    for item in items {
        if passed_judged && item.kind != FeedbackItemKind::Fact {
            continue;
        }
        // T56 caps: passed verdicts keep at most `max_facts`
        // fact items; other verdicts cap each type at 3.
        match item.kind {
            FeedbackItemKind::Fact | FeedbackItemKind::Correction => {
                facts_seen += 1;
                if passed_judged && facts_seen > max_facts {
                    continue;
                }
                if !passed_judged && facts_seen > 3 {
                    continue;
                }
            }
            FeedbackItemKind::Lesson => {
                lessons_seen += 1;
                if lessons_seen > 3 {
                    continue;
                }
            }
        }
        match item.kind {
            FeedbackItemKind::Lesson => {
                if let Some(id) = store_feedback_lesson(memory, item, session_id, cwd)? {
                    report.lesson_id = Some(id);
                    report.items_written += 1;
                }
            }
            FeedbackItemKind::Fact | FeedbackItemKind::Correction => {
                if let Some(id) = store_feedback_fact(memory, item, session_id, cwd)? {
                    report.fact_ids.push(id);
                    report.items_written += 1;
                }
            }
        }
    }
    Ok(report)
}

/// Run the verdict-triggered reflection for one session.
///
/// `history` is the session transcript (loaded from `sessions`
/// when the caller passes an empty slice and the store has the
/// session). `fake_live` is the CLI fake-mode guard: a `fake`
/// slug reviewer produces nothing (T9 honesty rule).
#[allow(clippy::too_many_arguments)]
pub async fn apply_feedback_reflection(
    memory: &MemoryStore,
    sessions: &SessionStore,
    session_id: &str,
    verdict: &SessionVerdict,
    history: &[primecortex_types::Message],
    cwd: &str,
    mode: FeedbackReflectionMode,
    reviewer: Option<std::sync::Arc<dyn primecortex_provider::Provider>>,
    fake_live: bool,
) -> Result<FeedbackReflectionReport> {
    let empty = FeedbackReflectionReport {
        ran: false,
        items_written: 0,
        lesson_id: None,
        fact_ids: Vec::new(),
        tokens: (0, 0),
        judged: JudgedOutcome::Unclear,
    };
    let Some((judged, items, tokens)) = run_feedback_reviewer(
        sessions, session_id, verdict, history, mode, reviewer, fake_live,
    )
    .await
    else {
        return Ok(empty);
    };
    let report = store_feedback_items(memory, session_id, cwd, &items, tokens, judged)?;
    // T58: judged outcomes drive contradiction demotion for
    // items rendered in this session (never utility counters).
    record_judged_contradictions(memory, sessions, session_id, cwd, judged);
    Ok(report)
}

/// Record contradictions (judged failed) / re-confirmations
/// (judged passed) for lesson+envfact items rendered in the
/// session, at the scope's current sequence.
fn record_judged_contradictions(
    memory: &MemoryStore,
    sessions: &SessionStore,
    session_id: &str,
    cwd: &str,
    judged: JudgedOutcome,
) {
    let contradicted = match judged {
        JudgedOutcome::Failed => true,
        JudgedOutcome::Passed => false,
        JudgedOutcome::Unclear => return,
    };
    let scope = primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
    let seq = memory.scope_sequence_for_scope(&scope).unwrap_or(1);
    if let Ok(rows) = sessions.turn_injections(session_id) {
        for row in rows.iter().filter(|r| {
            r.included && (r.kind == "lesson" || r.kind == "envfact" || r.kind == "recall")
        }) {
            if contradicted {
                let _ = memory.record_contradiction(&row.item_id, seq);
            } else {
                let _ = memory.record_reconfirmation(&row.item_id, seq);
            }
        }
    }
}

/// Store one lesson item through the T44 gates: secret/junk
/// guard, shared text validator, generalisation, then
/// `upsert_lesson` (provenance gate + specificity + ledger +
/// T52 dedupe all inside the store). External failure is
/// contrast evidence, so the lesson is injectable on probation.
fn store_feedback_lesson(
    memory: &MemoryStore,
    item: &FeedbackItem,
    session_id: &str,
    cwd: &str,
) -> Result<Option<String>> {
    let structure = primecortex_memory::parse_when_prefix(&item.text);
    let mut lesson = Lesson::new(
        item.text.clone(),
        LessonProvenance::sub_trajectory(
            "feedback-reflection",
            session_id,
            chrono::Utc::now().timestamp(),
        ),
    );
    if let Some(scope) = primecortex_memory::workspace_scope(std::path::Path::new(cwd)) {
        lesson.scope_glob = scope.clone();
        // T58: stamp the lesson with the scope sequence.
        if let Ok(seq) = memory.alloc_scope_seq(&scope) {
            lesson.verdict_seq = Some(seq);
        }
    }
    // External failure verdict = contrast evidence (T44 kinds).
    let mut structure = if structure.is_empty() {
        LessonStructure::default()
    } else {
        structure
    };
    structure.add_contrast(primecortex_memory::CONTRAST_EXTERNAL_FAILURE);
    if structure.evidence.is_none() {
        structure.evidence = Some(primecortex_memory::LessonEvidence {
            session_id: session_id.to_owned(),
            turn: 1,
            first_step: 0,
            last_step: 0,
        });
    }
    lesson.structure = structure;
    // Secret pre-check (T35 guard) before the store gates.
    if super::discovered_guard::contains_secret_like(&lesson.text) {
        return Ok(None);
    }
    match memory.upsert_lesson(&lesson) {
        Ok(id) => Ok(Some(id)),
        Err(_) => Ok(None),
    }
}
