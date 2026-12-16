//! Ledger reads and operator resolution: `ledger_resolve_pending`,
//! `ledger_entries`, `ledger_verify`.

use primecortex_types::{PrimeCortexError, Result, SessionId};

use super::api::{SessionStore, T_LEDGER, db_err, read_meta, write_tx};
use super::ledger::{decode_entry, ledger_key};
use super::state::{
    LedgerEntry, LedgerVerifyReport, TOOL_EFFECT_COMPLETED, TOOL_EFFECT_FAILED,
    TOOL_EFFECT_PENDING, ledger_entry_hash, verify_ledger_chain,
};

impl SessionStore {
    /// Manually resolve one orphaned `pending` ledger entry by seq:
    /// sets the operator marker result hash, recomputes its chain
    /// hash and re-chains every successor of the same session, all
    /// in one transaction. Idempotent for an identical resolution.
    pub fn ledger_resolve_pending(&self, seq: i64, outcome: &str) -> Result<LedgerEntry> {
        if !matches!(outcome, TOOL_EFFECT_COMPLETED | TOOL_EFFECT_FAILED) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "ledger_resolve_pending: outcome must be completed|failed, got {outcome:?}"
            )));
        }
        let marker = format!("operator-resolved:{outcome}:seq={seq}");
        write_tx(&self.db, |tx| {
            let Some(bytes) = tx.get(T_LEDGER, &ledger_key(seq)).map_err(db_err)? else {
                return Err(PrimeCortexError::NotFound(format!("tool effect seq {seq}")));
            };
            let mut entry = decode_entry(&bytes)?;
            if entry.status != TOOL_EFFECT_PENDING {
                if entry.status == outcome && entry.result_hash.as_deref() == Some(marker.as_str())
                {
                    return Ok(entry);
                }
                return Err(PrimeCortexError::InvalidInput(format!(
                    "tool effect seq {seq} already finalized as {}; \
                         ledger_resolve_pending only resolves pending entries",
                    entry.status
                )));
            }
            entry.status = outcome.to_owned();
            entry.result_hash = Some(marker);
            entry.hash = ledger_entry_hash(&entry);
            let resolved = entry.clone();
            tx.put_json(T_LEDGER, &ledger_key(seq), &entry)
                .map_err(db_err)?;
            let rows = tx
                .index_scan(T_LEDGER, "session_id", entry.session_id.as_bytes())
                .map_err(db_err)?;
            let mut successors: Vec<LedgerEntry> = rows
                .iter()
                .filter_map(|(_, b)| decode_entry(b).ok())
                .filter(|e| e.seq > seq)
                .collect();
            successors.sort_by_key(|e| e.seq);
            let mut prev_hash = resolved.hash.clone();
            for mut succ in successors {
                succ.prev_hash = prev_hash.clone();
                succ.hash = ledger_entry_hash(&succ);
                prev_hash.clone_from(&succ.hash);
                tx.put_json(T_LEDGER, &ledger_key(succ.seq), &succ)
                    .map_err(db_err)?;
            }
            Ok(resolved)
        })
    }

    /// Ledger entries of one session in chain order (oldest first),
    /// capped at `limit` (`0` = empty). `NotFound` unknown session.
    pub fn ledger_entries(&self, session: SessionId, limit: usize) -> Result<Vec<LedgerEntry>> {
        let sid = session.to_string();
        if read_meta(&self.db, &sid)?.is_none() {
            return Err(PrimeCortexError::NotFound(format!("session {session}")));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let cap = limit.min(100_000);
        Ok(self.session_ledger(&sid)?.into_iter().take(cap).collect())
    }

    /// Verify one session's ledger chain (`NotFound` unknown session).
    pub fn ledger_verify(&self, session: SessionId) -> Result<LedgerVerifyReport> {
        let sid = session.to_string();
        if read_meta(&self.db, &sid)?.is_none() {
            return Err(PrimeCortexError::NotFound(format!("session {session}")));
        }
        let entries = self.session_ledger(&sid)?;
        Ok(verify_ledger_chain(&entries[..entries.len().min(100_000)]))
    }

    /// Explicitly purge every ledger row of one session
    /// (E5): the deliberate counterpart to the delete-default
    /// of retaining rows for the audit chain. Works whether the
    /// session still exists or was already deleted. This breaks
    /// the per-session audit chain by design — afterwards
    /// `ledger_verify` on a live session sees an empty chain,
    /// and orphaned rows are gone for good. Returns rows removed.
    pub fn purge_ledger(&self, session: SessionId) -> Result<usize> {
        let sid = session.to_string();
        write_tx(&self.db, |tx| {
            let rows = tx
                .index_scan(T_LEDGER, "session_id", sid.as_bytes())
                .map_err(db_err)?;
            let mut removed = 0usize;
            for (key, bytes) in rows {
                let entry = decode_entry(&bytes)?;
                if entry.session_id == sid {
                    tx.delete(T_LEDGER, &key).map_err(db_err)?;
                    removed += 1;
                }
            }
            Ok(removed)
        })
    }

    /// All ledger rows of one session in seq order (index scan).
    pub(crate) fn session_ledger(&self, session_id: &str) -> Result<Vec<LedgerEntry>> {
        let rows = self
            .db
            .index_scan(T_LEDGER, "session_id", session_id.as_bytes())
            .map_err(db_err)?;
        let mut entries: Vec<LedgerEntry> = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            let entry = decode_entry(&bytes)?;
            if entry.session_id == session_id {
                entries.push(entry);
            }
        }
        entries.sort_by_key(|e| e.seq);
        Ok(entries)
    }
}
