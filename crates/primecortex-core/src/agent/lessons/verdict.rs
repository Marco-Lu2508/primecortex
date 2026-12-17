//! T46 external session verdicts: apply one passed/failed
//! outcome (with steps) to every lesson rendered in a session,
//! once (idempotent). Lives in core because it needs both the
//! session store (injection rows + transcript calls) and the
//! memory store (lessons + utility keyspace).

use primecortex_memory::{LessonOutcomeClass, MemoryStore};
use primecortex_types::{ContentPart, PrimeCortexError, Result};

use super::followed::lesson_followed_for;
use super::inject::lesson_exclude_tokens;
use crate::session_store::SessionStore;

/// One external verdict: did the session pass, in how many steps?
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionVerdict {
    /// Caller-reported outcome; `None` = unknown (T54: free-text
    /// feedback without a structured grade — counters untouched).
    pub outcome: Option<bool>,
    /// Steps consumed (`None` = unknown).
    pub steps: Option<i64>,
    /// External feedback text (T53; capped to 4 KB at the store
    /// boundary). `None` = the caller reported no feedback.
    pub feedback: Option<String>,
    /// Caller asks for a feedback-triggered reflection even
    /// though the verdict passed (T53 trigger rule 2). Failed
    /// verdicts reflect under `auto` without this flag.
    pub needs_reflection: bool,
}

/// Result of [`record_session_verdict`].
#[derive(Debug, Clone, PartialEq)]
pub struct SessionVerdictReport {
    /// False when a verdict already existed (no-op second call).
    pub applied: bool,
    /// Per-lesson classifications applied by this call.
    pub classified: Vec<(String, LessonOutcomeClass)>,
    /// Followed flags per lesson (diagnostics).
    pub followed: Vec<(String, bool)>,
}

/// Tool-call strings of one transcript in order:
/// `tool-name {arguments-json}` (the shape the followed proxy
/// matches against). Transcript is empty for bench sessions
/// (never saved) — callers then pass the live call log instead.
#[must_use]
pub fn transcript_call_strings(messages: &[primecortex_types::Message]) -> Vec<String> {
    let mut out = Vec::new();
    for message in messages {
        for part in &message.content {
            if let ContentPart::ToolCall {
                name, arguments, ..
            } = part
            {
                out.push(format!("{name} {arguments}"));
            }
        }
    }
    out
}

/// Apply attribution for one session verdict to every lesson
/// rendered (included injection rows) in `session_id`.
///
/// Idempotent: the verdict row is written first-mark; a second
/// call for the same session applies nothing and reports
/// `applied = false`.
///
/// Followed is detected with [`lesson_followed_v2`] over the
/// persisted transcript when one exists, else over
/// `live_call_log` (the in-memory `name args` strings of the
/// just-finished turn — the bench runner path). Baselines come
/// from earlier verdicted sessions where the lesson was not
/// rendered; with fewer than 2, `fallback_baseline` (the
/// task-p50 signal) is used, else the outcome is neutral
/// (except failed/ignored, which need no baseline).
pub fn record_session_verdict(
    memory: &MemoryStore,
    sessions: &SessionStore,
    session_id: &str,
    verdict: SessionVerdict,
    live_call_log: &[String],
    fallback_baseline: Option<f64>,
) -> Result<SessionVerdictReport> {
    if session_id.trim().is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "record_session_verdict: session_id must not be empty".to_owned(),
        ));
    }
    if memory.session_verdict(session_id)?.is_some() {
        return Ok(SessionVerdictReport {
            applied: false,
            classified: Vec::new(),
            followed: Vec::new(),
        });
    }
    // Rendered lessons: distinct included lesson injection rows,
    // in first-seen order (rows repeat per provider call).
    let mut rendered_ids: Vec<String> = Vec::new();
    let mut rendered_fact_ids: Vec<String> = Vec::new();
    for row in sessions.turn_injections(session_id)? {
        if row.kind == "lesson" && row.included && !rendered_ids.contains(&row.item_id) {
            rendered_ids.push(row.item_id.clone());
        }
        if (row.kind == "envfact" || row.kind == "recall")
            && row.included
            && !rendered_fact_ids.contains(&row.item_id)
        {
            rendered_fact_ids.push(row.item_id.clone());
        }
    }
    // Transcript calls (saved sessions only; bench sessions keep
    // no transcript, so the live log is the only channel there).
    let mut calls: Vec<String> = Vec::new();
    if let Ok((_session, messages)) = sessions.load_by_str(session_id) {
        calls = transcript_call_strings(&messages);
    }
    if calls.is_empty() {
        calls = live_call_log.to_vec();
    }
    let now = chrono::Utc::now().timestamp();
    // Write the idempotency marker first: a crash after this
    // point leaves the session verdicted (no double-count) even
    // if classification below stops early.
    let marker = primecortex_memory::SessionVerdictRow {
        session_id: session_id.to_owned(),
        passed: verdict.outcome,
        judged_outcome: None,
        steps: verdict.steps,
        rendered_lesson_ids: rendered_ids.clone(),
        feedback: verdict
            .feedback
            .as_deref()
            .map(|f| primecortex_types::text_utf8::truncate_bytes(f, 4096).to_owned()),
        recorded_at: now,
    };
    if !memory.put_session_verdict(&marker)? {
        return Ok(SessionVerdictReport {
            applied: false,
            classified: Vec::new(),
            followed: Vec::new(),
        });
    }
    // T57: one compact episode per verdict-with-feedback
    // (pure bookkeeping, no model call; judged outcome filled
    // in later by the reflection reporting path).
    {
        let (epi_cwd, epi_msgs) = match sessions.load_by_str(session_id) {
            Ok((sess, msgs)) => (sess.cwd.clone(), msgs),
            Err(_) => (String::new(), Vec::new()),
        };
        let _ = super::episodes::capture_episode(memory, &epi_cwd, session_id, &verdict, &epi_msgs);
    }
    // T58 contradiction demotion (caller-known outcomes):
    // rendered lessons/facts gain a contradiction on failure
    // or a re-confirmation on pass. Separate keyspace — the
    // utility counters below are untouched by this record.
    {
        let epi_cwd = sessions
            .load_by_str(session_id)
            .map(|(s, _)| s.cwd)
            .unwrap_or_default();
        let scope =
            primecortex_memory::workspace_scope(std::path::Path::new(&epi_cwd)).unwrap_or_default();
        let seq = memory.scope_sequence_for_scope(&scope).unwrap_or(1);
        let record_all = |memory: &MemoryStore, ids: &[String], contradicted: bool| {
            for id in ids {
                if contradicted {
                    let _ = memory.record_contradiction(id, seq);
                } else {
                    let _ = memory.record_reconfirmation(id, seq);
                }
            }
        };
        let all_ids: Vec<String> = rendered_ids
            .iter()
            .chain(rendered_fact_ids.iter())
            .cloned()
            .collect();
        match verdict.outcome {
            Some(false) => record_all(memory, &all_ids, true),
            Some(true) => record_all(memory, &all_ids, false),
            None => {}
        }
    }
    let mut classified: Vec<(String, LessonOutcomeClass)> = Vec::new();
    let mut followed_flags: Vec<(String, bool)> = Vec::new();
    // T54: unknown outcome touches NO utility counters (the
    // reviewer may judge later for reporting only).
    let rendered_ids: &[String] = if verdict.outcome.is_none() {
        &[]
    } else {
        &rendered_ids
    };
    for lesson_id in rendered_ids {
        let Some(lesson) = memory.get_lesson(lesson_id)? else {
            continue;
        };
        let exclude = lesson_exclude_tokens("", &lesson.scope_glob);
        let followed =
            lesson_followed_for(&lesson.text, &lesson.structure.action, &exclude, &calls);
        // T51 cause 4: ONLY the without-lesson baseline counts.
        // The `fallback_baseline` (task-p50, itself built from
        // sessions that had lessons) is no longer consulted for
        // harm: with <2 comparable sessions the outcome is
        // neutral, never harmful. Kept in the signature for API
        // stability; explicitly unused for classification.
        let _ = fallback_baseline;
        let baseline = memory.scope_baseline_before(lesson_id, now)?;
        let class = memory.record_lesson_verdict_outcome(
            lesson_id,
            followed,
            verdict.outcome,
            verdict.steps,
            baseline,
            now,
            session_id,
        )?;
        classified.push((lesson_id.clone(), class));
        followed_flags.push((lesson_id.clone(), followed));
    }
    Ok(SessionVerdictReport {
        applied: true,
        classified,
        followed: followed_flags,
    })
}
