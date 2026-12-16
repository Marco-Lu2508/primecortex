//! T46 utility store operations: verdict idempotency, scope
//! baselines, per-lesson counters and promotion/demotion reads.
//! See the module docs in `lesson_utility.rs` for the formulas.

use super::lesson_utility::{
    LessonOutcomeClass, LessonUtility, SessionVerdictRow, T_LESSON_UTILITY, T_SESSION_VERDICTS,
    classify_outcome, median_steps,
};
use crate::lessons::Lesson;
use crate::store::MemoryStore;
use crate::store::api::{db_err, entry_key, write_tx};
use primecortex_types::{PrimeCortexError, Result};

/// Demotion-to-ledger hook (T44 seam): `MemoryStore` implements
/// it by writing into the rejected-lesson ledger
/// (`lesson_ledger`), so T46 demotions stop re-proposals at
/// every writer. The trait stays for test doubles.
pub trait LedgerRejectHook: Send + Sync {
    /// Offer one demoted lesson to the reject ledger.
    fn ledger_reject(&self, lesson: &Lesson, reason: &str);
}

impl LedgerRejectHook for MemoryStore {
    fn ledger_reject(&self, lesson: &Lesson, reason: &str) {
        let _ = self.ledger_reject_lesson(lesson, crate::lesson_ledger::REJECT_DEMOTED, reason);
    }
}

/// Result of applying one external session verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct VerdictApplyReport {
    /// True when this call applied the verdict (false = already
    /// recorded; the call was a no-op).
    pub applied: bool,
    /// Lessons classified in this verdict.
    pub classified: Vec<(String, LessonOutcomeClass)>,
}

impl MemoryStore {
    /// Utility row of one lesson (zeros when never verdicted).
    pub fn lesson_utility(&self, lesson_id: &str) -> Result<LessonUtility> {
        match self
            .db_handle()
            .get(T_LESSON_UTILITY, &entry_key(lesson_id))
            .map_err(db_err)?
        {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("lesson utility decode: {e}")))?),
            None => Ok(LessonUtility {
                lesson_id: lesson_id.to_owned(),
                ..LessonUtility::default()
            }),
        }
    }

    /// All utility rows, in lesson-id order.
    pub fn all_lesson_utilities(&self) -> Result<Vec<LessonUtility>> {
        let rows = self
            .db_handle()
            .scan_prefix(T_LESSON_UTILITY, b"")
            .map_err(db_err)?;
        let mut out: Vec<LessonUtility> = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            out.push(
                serde_json::from_slice(&bytes).map_err(|e| {
                    PrimeCortexError::Storage(format!("lesson utility decode: {e}"))
                })?,
            );
        }
        out.sort_by(|a, b| a.lesson_id.cmp(&b.lesson_id));
        Ok(out)
    }

    /// The recorded verdict row of one session, if any.
    pub fn session_verdict(&self, session_id: &str) -> Result<Option<SessionVerdictRow>> {
        let Some(bytes) = self
            .db_handle()
            .get(T_SESSION_VERDICTS, &entry_key(session_id))
            .map_err(db_err)?
        else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
            PrimeCortexError::Storage(format!("session verdict decode: {e}"))
        })?))
    }

    /// All recorded verdict rows (oldest first).
    pub fn all_session_verdicts(&self) -> Result<Vec<SessionVerdictRow>> {
        let rows = self
            .db_handle()
            .scan_prefix(T_SESSION_VERDICTS, b"")
            .map_err(db_err)?;
        let mut out: Vec<SessionVerdictRow> = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            out.push(
                serde_json::from_slice(&bytes).map_err(|e| {
                    PrimeCortexError::Storage(format!("session verdict decode: {e}"))
                })?,
            );
        }
        out.sort_by_key(|r| r.recorded_at);
        Ok(out)
    }

    /// Scope baseline steps for one lesson: median steps of
    /// earlier verdicted sessions (recorded before `before_at`)
    /// in which the lesson was NOT rendered. `None` with fewer
    /// than 2 such sessions (caller falls back to task-p50).
    pub fn scope_baseline(&self, lesson_id: &str, _scope_glob: &str) -> Result<Option<f64>> {
        self.scope_baseline_before(lesson_id, i64::MAX)
    }

    /// [`Self::scope_baseline`] restricted to verdicts recorded
    /// strictly before `before_at` (the current session's own
    /// verdict never counts toward its own baseline).
    pub fn scope_baseline_before(&self, lesson_id: &str, before_at: i64) -> Result<Option<f64>> {
        let verdicts = self.all_session_verdicts()?;
        let steps: Vec<i64> = verdicts
            .iter()
            .filter(|v| v.recorded_at < before_at)
            .filter(|v| !v.rendered_lesson_ids.iter().any(|id| id == lesson_id))
            .filter_map(|v| v.steps)
            .collect();
        if steps.len() < 2 {
            return Ok(None);
        }
        Ok(median_steps(&steps))
    }

    /// Record one verdicted outcome for one lesson in one write
    /// transaction: bumps the utility counters and mirrors the
    /// outcome into the lessons-table counters (helpful/harmful)
    /// and probation (promote after ≥2 helpful; the store's
    /// 20-injection graduation rule is unchanged for in-turn
    /// attribution). Unknown lesson ids are `NotFound`.
    ///
    /// T52 single-source: `passed` is tri-state — `Some(true)`
    /// verdicted pass, `Some(false)` verdicted fail, `None`
    /// unverified (in-turn mirror without evidence). Harmful
    /// sessions are recorded by caller-supplied `session_key`
    /// for distinct-session demotion.
    #[allow(clippy::too_many_arguments)]
    pub fn record_lesson_verdict_outcome(
        &self,
        lesson_id: &str,
        followed: bool,
        passed: Option<bool>,
        steps: Option<i64>,
        baseline: Option<f64>,
        recorded_at: i64,
        session_key: &str,
    ) -> Result<LessonOutcomeClass> {
        let class = classify_outcome(followed, passed, steps, baseline);
        write_tx(self.db_handle(), |tx| {
            // Lessons-table mirror (NotFound for unknown ids).
            let Some(bytes) = tx
                .get(crate::store::api::T_LESSONS, &entry_key(lesson_id))
                .map_err(db_err)?
            else {
                return Err(PrimeCortexError::NotFound(format!(
                    "lesson not found: {lesson_id}"
                )));
            };
            let mut lesson: Lesson = serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("lesson decode: {e}")))?;
            // Utility row.
            let mut util: LessonUtility = match tx
                .get(T_LESSON_UTILITY, &entry_key(lesson_id))
                .map_err(db_err)?
            {
                Some(b) => serde_json::from_slice(&b).map_err(|e| {
                    PrimeCortexError::Storage(format!("lesson utility decode: {e}"))
                })?,
                None => LessonUtility {
                    lesson_id: lesson_id.to_owned(),
                    ..LessonUtility::default()
                },
            };
            util.rendered += 1;
            util.n += 1;
            util.followed += i64::from(followed);
            // T52: the single-source recorder also owns the
            // injection bookkeeping the legacy path used to move
            // (injections/last_used) — once per outcome, never twice.
            lesson.injections += 1;
            lesson.last_used_at = chrono::Utc::now().timestamp();
            match class {
                LessonOutcomeClass::Helpful => {
                    util.helpful += 1;
                    lesson.helpful += 1;
                    if let (Some(s), Some(b)) = (steps, baseline) {
                        util.utility_sum += b - s as f64;
                    }
                }
                LessonOutcomeClass::Harmful => {
                    util.harmful += 1;
                    lesson.harmful += 1;
                    if !session_key.is_empty()
                        && !util.harmful_sessions.iter().any(|s| s == session_key)
                    {
                        util.harmful_sessions.push(session_key.to_owned());
                    }
                }
                LessonOutcomeClass::Ignored => {
                    util.ignored += 1;
                }
                LessonOutcomeClass::Neutral => {}
            }
            // T46 promotion: probation → active after ≥2 helpful
            // (in addition to the existing 20-injection rule).
            if lesson.probation && util.helpful >= 2 {
                lesson.probation = false;
            }
            tx.put_json(T_LESSON_UTILITY, &entry_key(lesson_id), &util)
                .map_err(db_err)?;
            tx.put_json(crate::store::api::T_LESSONS, &entry_key(lesson_id), &lesson)
                .map_err(db_err)?;
            let _ = recorded_at;
            Ok(class)
        })
    }

    /// Record the reviewer-judged outcome on the verdict row
    /// (T54, reporting only): never touches utility counters.
    /// `None` judgment clears nothing (first judgment wins).
    pub fn set_judged_outcome(&self, session_id: &str, judged: Option<bool>) -> Result<()> {
        let Some(judged) = judged else {
            return Ok(());
        };
        write_tx(self.db_handle(), |tx| {
            let Some(bytes) = tx
                .get(T_SESSION_VERDICTS, &entry_key(session_id))
                .map_err(db_err)?
            else {
                return Ok(());
            };
            let mut row: SessionVerdictRow = serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("session verdict decode: {e}")))?;
            if row.judged_outcome.is_none() {
                row.judged_outcome = Some(judged);
                tx.put_json(T_SESSION_VERDICTS, &entry_key(session_id), &row)
                    .map_err(db_err)?;
            }
            Ok(())
        })
    }

    /// Persist one session verdict row (the idempotency marker).
    /// Returns `false` when a verdict already exists.
    pub fn put_session_verdict(&self, row: &SessionVerdictRow) -> Result<bool> {
        write_tx(self.db_handle(), |tx| {
            if tx
                .get(T_SESSION_VERDICTS, &entry_key(&row.session_id))
                .map_err(db_err)?
                .is_some()
            {
                return Ok(false);
            }
            tx.put_json(T_SESSION_VERDICTS, &entry_key(&row.session_id), row)
                .map_err(db_err)?;
            Ok(true)
        })
    }

    /// Whether a lesson is demoted by T46 utility rules (T52
    /// safety): harmful at least 2 FROM DISTINCT SESSIONS and
    /// harmful above helpful; agent-written and verified lessons
    /// additionally need posterior utility below 0 at n at
    /// least 3. Demoted lessons are excluded by the core
    /// selector and offered to the ledger hook by the caller
    /// (with expiry — see `lesson_ledger`).
    pub fn lesson_utility_demoted(&self, lesson: &Lesson) -> Result<bool> {
        let util = self.lesson_utility(&lesson.id)?;
        let distinct_harmful = i64::try_from(util.harmful_sessions.len()).unwrap_or(i64::MAX);
        if distinct_harmful < 2 || util.harmful <= util.helpful {
            return Ok(false);
        }
        if lesson.provenance.agent_reported || lesson.provenance.verified_outcome {
            return Ok(util.n >= 3
                && util.posterior_utility(
                    lesson.provenance.agent_reported,
                    lesson.provenance.verified_outcome,
                ) < 0.0);
        }
        Ok(true)
    }
}
