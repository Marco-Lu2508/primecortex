//! Append-only lesson evidence slices (T44): the trajectory rows
//! behind a lesson's `situation`/`action`/`why` claims. Each row
//! records which tool calls (by content hash) the lesson's steps
//! cite, so later checks (attribution, audit, `memory lessons
//! --evidence`) can verify the lesson actually matches what ran —
//! never re-derive answers from them here.
//!
//! Storage: own keyspace `lesson_evidence` in the memory store,
//! keyed `(lesson_id, session_id, turn, seq)`. Writers append in
//! the same transaction as the lesson upsert (core does this via
//! `upsert_lesson_with_evidence`); retention keeps the newest
//! [`MAX_EVIDENCE_PER_LESSON_SESSION`] rows per (lesson, session).
//!
//! The full transcript lives in the session store; evidence rows
//! here are intentionally thin pointers (hashes + order), not a
//! second copy of results — answers never ride into evidence.

use crate::lessons::Lesson;
use crate::store::MemoryStore;
use crate::store::api::{MAX_EVIDENCE_PER_LESSON_SESSION, db_err, write_tx};
use primecortex_db::Key;
use primecortex_db::db::Tx;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Evidence table name (its own keyspace beside `lessons`).
pub(crate) const T_LESSON_EVIDENCE: &str = "lesson_evidence";

/// One appended evidence slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonEvidenceRow {
    /// Lesson this slice backs.
    pub lesson_id: String,
    /// Session the slice came from.
    pub session_id: String,
    /// Episode ordinal within the session (1-based).
    pub turn: i64,
    /// Monotone append order within (lesson, session, turn).
    pub seq: i64,
    /// First evidence step index in the turn slice.
    pub first_step: i64,
    /// Last evidence step index in the turn slice.
    pub last_step: i64,
    /// Tool-call content hashes (name + arguments) the slice
    /// cites, in turn order — enough to re-verify the lesson's
    /// steps against the session store without copying results.
    pub call_hashes: Vec<String>,
    /// Unix seconds the slice was appended.
    pub recorded_at: i64,
}

fn evidence_key(lesson_id: &str, session_id: &str, turn: i64, seq: i64) -> Vec<u8> {
    Key::new()
        .str(lesson_id)
        .str(session_id)
        .i64(turn)
        .i64(seq)
        .into_bytes()
}

fn evidence_prefix(lesson_id: &str, session_id: &str) -> Vec<u8> {
    Key::new().str(lesson_id).str(session_id).into_bytes()
}

/// Content hash of one tool call (name + canonical arguments JSON):
/// the identity an evidence row cites.
#[must_use]
pub fn tool_call_hash(name: &str, arguments: &serde_json::Value) -> String {
    let canonical = serde_json::json!({ "name": name, "arguments": arguments });
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl MemoryStore {
    /// Append evidence for a stored lesson (own transaction).
    /// Retention: the newest
    /// [`MAX_EVIDENCE_PER_LESSON_SESSION`] rows per
    /// (lesson, session) survive; older rows are deleted here.
    pub fn append_lesson_evidence(&self, row: &LessonEvidenceRow) -> Result<()> {
        write_tx(self.db_handle(), |tx| {
            append_evidence_tx(tx, row)?;
            Ok(())
        })
    }

    /// Every evidence row for one lesson, in append order.
    pub fn lesson_evidence(&self, lesson_id: &str) -> Result<Vec<LessonEvidenceRow>> {
        let prefix = Key::new().str(lesson_id).into_bytes();
        let rows = self
            .db_handle()
            .scan_prefix(T_LESSON_EVIDENCE, &prefix)
            .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            out.push(
                serde_json::from_slice::<LessonEvidenceRow>(&bytes).map_err(|e| {
                    PrimeCortexError::Storage(format!("lesson-evidence decode: {e}"))
                })?,
            );
        }
        Ok(out)
    }

    /// Whether `row`'s cited calls still match what the session
    /// store recorded (count + hashes). Pure comparison — the
    /// caller supplies the hashes in turn order.
    #[must_use]
    pub fn evidence_matches_calls(row: &LessonEvidenceRow, session_hashes: &[String]) -> bool {
        row.call_hashes.len() == session_hashes.len()
            && row
                .call_hashes
                .iter()
                .zip(session_hashes.iter())
                .all(|(a, b)| a == b)
    }
}

/// Append `row` inside a caller's transaction (the lesson upsert),
/// then trim that (lesson, session) group to the retention cap.
pub(crate) fn append_evidence_tx(tx: &mut Tx<'_>, row: &LessonEvidenceRow) -> Result<()> {
    let key = evidence_key(&row.lesson_id, &row.session_id, row.turn, row.seq);
    tx.put_json(T_LESSON_EVIDENCE, &key, row).map_err(db_err)?;
    let prefix = evidence_prefix(&row.lesson_id, &row.session_id);
    let rows = tx.scan_prefix(T_LESSON_EVIDENCE, &prefix).map_err(db_err)?;
    if rows.len() > MAX_EVIDENCE_PER_LESSON_SESSION {
        let drop_count = rows.len() - MAX_EVIDENCE_PER_LESSON_SESSION;
        for (old_key, _) in rows.iter().take(drop_count) {
            tx.delete(T_LESSON_EVIDENCE, old_key).map_err(db_err)?;
        }
    }
    Ok(())
}

/// Convenience seam for core writers: build + store the evidence
/// slice for a freshly upserted lesson from its structured parts.
pub fn record_lesson_evidence(
    store: &MemoryStore,
    lesson: &Lesson,
    call_hashes: Vec<String>,
) -> Result<()> {
    let Some(evidence) = &lesson.structure.evidence else {
        return Ok(());
    };
    store.append_lesson_evidence(&LessonEvidenceRow {
        lesson_id: lesson.id.clone(),
        session_id: evidence.session_id.clone(),
        turn: evidence.turn,
        seq: 0,
        first_step: evidence.first_step,
        last_step: evidence.last_step,
        call_hashes,
        recorded_at: chrono::Utc::now().timestamp(),
    })
}
