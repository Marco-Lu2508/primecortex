//! Rejected-lesson ledger (T44 item 4): every refused or demoted
//! lesson lands here keyed by normalised-text hash + scope, with
//! the reason and the time. All writers consult the ledger before
//! storing, so a matching proposal is dropped silently instead of
//! being re-proposed forever. Storage is its own CortexDB
//! keyspace (`lesson_rejected`): JSON [`RejectedLesson`] rows
//! under a `(text_hash, scope_glob)` key, so a lookup is one
//! `get` and the full listing is a prefix scan in hash order.
//!
//! [`MemoryStore::ledger_reject`] is the public seam T46's
//! attribution demotions call; the write-path consult runs inside
//! `upsert_lesson` before the quality/specificity gates, and
//! demotion writers in core call it after refusing a proposal.

use crate::lessons::Lesson;
use crate::rank::normalize_text;
use crate::store::MemoryStore;
use crate::store::api::{db_err, write_tx};
use primecortex_db::Key;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Ledger table name (its own keyspace beside `lessons`).
pub(crate) const T_LESSON_REJECTED: &str = "lesson_rejected";

/// Reasons recorded for a refusal. `candidate` is recorded only by
/// the contrast gate (an auto lesson stored uninjectable), never by
/// a hard refusal — candidates are listed, not blacklisted, so a
/// later recurrence can still promote them.
pub const REJECT_QUALITY: &str = "quality";
/// Specificity gate refusal.
pub const REJECT_SPECIFICITY: &str = "specificity";
/// T44 junk refusal (batch/meta retries, retry-only actions,
/// entry-page-only paths).
pub const REJECT_JUNK: &str = "junk";
/// Demoted by attribution (T46 seam).
pub const REJECT_DEMOTED: &str = "demoted";
/// Demotion expiry window (T52): a demoted lesson may be
/// re-proposed after this many later sessions in its scope, or
/// immediately via the release command. Counted in verdict
/// rows recorded after the demotion in the same scope.
pub const DEMOTION_EXPIRY_SESSIONS: i64 = 10;
/// Stored as a `candidate` under contrast gating (informational).
pub const REJECT_CANDIDATE: &str = "candidate";
/// Provenance gate refusal.
pub const REJECT_PROVENANCE: &str = "provenance";

/// One ledger row: a refused/demoted lesson's identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedLesson {
    /// SHA-256 hex of the normalised lesson text.
    pub text_hash: String,
    /// Scope glob of the refused proposal (empty = global).
    pub scope_glob: String,
    /// Machine-readable reason (`quality`, `junk`, `demoted`, …) —
    /// see the `REJECT_*` constants.
    pub reason: String,
    /// Free-form detail (validator reason, demotion note, …).
    pub detail: String,
    /// Unix seconds the refusal was recorded.
    pub rejected_at: i64,
    /// Sessions in scope recorded after this demotion (0 for
    /// non-demotion rows). At [`DEMOTION_EXPIRY_SESSIONS`] the
    /// row expires and the consult no longer drops proposals.
    #[serde(default)]
    pub sessions_since: i64,
    /// Times this (hash, scope) pair was re-proposed and dropped.
    pub hits: i64,
}

/// Normalised-text hash shared by upsert, the ledger and the CLI
/// (hex SHA-256 over [`normalize_text`]).
#[must_use]
pub fn rejected_text_hash(text: &str) -> String {
    let normalized = normalize_text(text);
    Sha256::digest(normalized.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn ledger_key(text_hash: &str, scope_glob: &str) -> Vec<u8> {
    Key::new().str(text_hash).str(scope_glob).into_bytes()
}
impl MemoryStore {
    /// Look up one (hash, scope) pair. `Ok(None)` = not ledgered.
    pub fn ledger_lookup(
        &self,
        text_hash: &str,
        scope_glob: &str,
    ) -> Result<Option<RejectedLesson>> {
        match self
            .db_handle()
            .get(T_LESSON_REJECTED, &ledger_key(text_hash, scope_glob))
            .map_err(db_err)?
        {
            Some(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(|e| {
                PrimeCortexError::Storage(format!("rejected-lesson decode: {e}"))
            })?)),
            None => Ok(None),
        }
    }

    /// Whether this (text, scope) proposal matches a ledger entry.
    pub fn ledger_contains(&self, text: &str, scope_glob: &str) -> Result<bool> {
        Ok(self
            .ledger_lookup(&rejected_text_hash(text), scope_glob)?
            .is_some())
    }

    /// Record a refusal (one transaction): first sighting inserts
    /// the row, a re-proposal of the same (hash, scope) increments
    /// `hits` and refreshes reason/detail/time. Returns the row.
    ///
    /// This is the seam T46 demotions call after
    /// `record_unhelpful_injection` pushes a lesson out of service:
    /// pass the lesson's text + scope so the writers stop
    /// re-proposing it. Callers in core treat failures as
    /// best-effort (checkpoint-and-continue, like the other
    /// post-turn writes).
    pub fn ledger_reject(
        &self,
        text: &str,
        scope_glob: &str,
        reason: &str,
        detail: &str,
    ) -> Result<RejectedLesson> {
        let text_hash = rejected_text_hash(text);
        let now = chrono::Utc::now().timestamp();
        write_tx(self.db_handle(), |tx| {
            let key = ledger_key(&text_hash, scope_glob);
            let existing: Option<RejectedLesson> =
                tx.get_json(T_LESSON_REJECTED, &key).map_err(db_err)?;
            let row = match existing {
                Some(mut prior) => {
                    prior.reason = reason.to_owned();
                    prior.detail = detail.to_owned();
                    prior.rejected_at = now;
                    prior.hits += 1;
                    prior
                }
                None => RejectedLesson {
                    text_hash: text_hash.clone(),
                    scope_glob: scope_glob.to_owned(),
                    reason: reason.to_owned(),
                    detail: detail.to_owned(),
                    rejected_at: now,
                    sessions_since: 0,
                    hits: 1,
                },
            };
            tx.put_json(T_LESSON_REJECTED, &key, &row).map_err(db_err)?;
            Ok(row)
        })
    }

    /// Record a refusal for a whole [`Lesson`] (convenience over
    /// [`Self::ledger_reject`]): text + scope from the row.
    pub fn ledger_reject_lesson(
        &self,
        lesson: &Lesson,
        reason: &str,
        detail: &str,
    ) -> Result<RejectedLesson> {
        self.ledger_reject(&lesson.text, &lesson.scope_glob, reason, detail)
    }

    /// Every ledger row, in (hash, scope) key order.
    pub fn all_rejected_lessons(&self) -> Result<Vec<RejectedLesson>> {
        let rows = self
            .db_handle()
            .scan_prefix(T_LESSON_REJECTED, b"")
            .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            out.push(
                serde_json::from_slice::<RejectedLesson>(&bytes).map_err(|e| {
                    PrimeCortexError::Storage(format!("rejected-lesson decode: {e}"))
                })?,
            );
        }
        Ok(out)
    }

    /// Drop one ledger row (human release of a blacklisted text).
    pub fn ledger_release(&self, text: &str, scope_glob: &str) -> Result<bool> {
        self.ledger_release_by_hash(&rejected_text_hash(text), scope_glob)
    }

    /// Drop one ledger row by (hash, scope) — the
    /// `--release-rejected <id|hash>` target (T52). See
    /// `lesson_ledger_expiry`.
    pub fn ledger_release_by_hash(&self, text_hash: &str, scope_glob: &str) -> Result<bool> {
        crate::lesson_ledger_expiry::release_by_hash(self, text_hash, scope_glob)
    }

    /// Advance demotion expiry clocks by one session in scope
    /// (T52). See `lesson_ledger_expiry`.
    pub fn ledger_advance_scope_session(&self, scope_glob: &str) -> Result<usize> {
        crate::lesson_ledger_expiry::advance_scope_session(self, scope_glob)
    }
}

pub fn ledger_consult(store: &MemoryStore, text: &str, scope_glob: &str) -> Result<Option<String>> {
    let text_hash = rejected_text_hash(text);
    match store.ledger_lookup(&text_hash, scope_glob)? {
        Some(prior) => {
            tracing::debug!(
                text_hash = %text_hash,
                scope = %scope_glob,
                reason = %prior.reason,
                "lesson proposal dropped: present in rejected ledger"
            );
            Ok(Some(String::new()))
        }
        None => Ok(None),
    }
}

/// Shared write gates for `upsert_lesson` (T44): ledger consult
/// (silently drops ledgered proposals by returning the empty-id
/// marker via an early `Ok`), then the T35 quality gate and the
/// specificity gate, ledgering refusals. Returns `Ok(Some(id))`
/// when the caller must stop (drop), `Ok(None)` to proceed.
pub fn enforce_write_gates(
    store: &MemoryStore,
    text: &str,
    scope_glob: &str,
    error_signature: Option<&str>,
) -> Result<Option<String>> {
    if let Some(dropped) = ledger_consult(store, text, scope_glob)? {
        return Ok(Some(dropped));
    }
    let quality = crate::lessons_quality::validate_lesson_text(text);
    if !quality.passed {
        let _ = store.ledger_reject(text, scope_glob, REJECT_QUALITY, &quality.reason);
        return Err(primecortex_types::PrimeCortexError::InvalidInput(format!(
            "lesson refused: quality check failed ({})",
            quality.reason
        )));
    }
    let verdict = crate::lessons::check_lesson_specificity(text, scope_glob, error_signature);
    if !verdict.passed {
        let _ = store.ledger_reject(text, scope_glob, REJECT_SPECIFICITY, &verdict.reason);
        return Err(primecortex_types::PrimeCortexError::InvalidInput(format!(
            "lesson refused: specificity check failed ({})",
            verdict.reason
        )));
    }
    Ok(None)
}

/// Merge a candidate re-proposal into its existing row (T51
/// cause 1): when the stored row is a candidate and the new
/// proposal comes from a DIFFERENT session, union the contrast
/// kinds, add recurrence, and promote to injectable — all in
/// one transaction, keeping the original row id/counters.
/// Same-session re-proposals and rows already injectable are
/// plain dedupe hits (id returned unchanged).
pub fn merge_candidate_recurrence(
    store: &MemoryStore,
    existing_id: &str,
    incoming: &Lesson,
    scope_glob: &str,
) -> Result<String> {
    let prior = store.get_lesson(existing_id)?.ok_or_else(|| {
        primecortex_types::PrimeCortexError::NotFound(format!("lesson not found: {existing_id}"))
    })?;
    if prior.injectable || prior.provenance.source_session == incoming.provenance.source_session {
        return Ok(existing_id.to_owned());
    }
    write_tx(store.db_handle(), |tx| {
        let key = crate::store::api::entry_key(existing_id);
        let Some(bytes) = tx.get(crate::store::api::T_LESSONS, &key).map_err(db_err)? else {
            return Ok(existing_id.to_owned());
        };
        let mut row: Lesson = serde_json::from_slice(&bytes).map_err(|e| {
            primecortex_types::PrimeCortexError::Storage(format!("lesson decode: {e}"))
        })?;
        row.structure
            .contrast
            .extend(incoming.structure.contrast.iter().cloned());
        row.structure.add_contrast(CONTRAST_RECURRENCE_REF);
        if row.structure.evidence.is_none() {
            row.structure.evidence = incoming.structure.evidence.clone();
        }
        row.injectable = true;
        row.scope_glob = scope_glob.to_owned();
        tx.put_json(crate::store::api::T_LESSONS, &key, &row)
            .map_err(db_err)?;
        Ok(existing_id.to_owned())
    })
}

/// Recurrence contrast kind constant (mirrors
/// `lesson_structure::CONTRAST_RECURRENCE` without an import cycle
/// through the public re-export layer).
pub const CONTRAST_RECURRENCE_REF: &str = "recurrence";
