//! Tool-effect ledger writes: `ledger_begin` / `ledger_complete`.
//! Each is a single-key read-modify-write inside one transaction
//! (effect-key index lookup, no full scans).

use primecortex_db::Key;
use primecortex_types::{PrimeCortexError, Result};

use super::api::{SessionStore, T_LEDGER, counters_tx, db_err, put_counters_tx, write_tx};
use super::state::{
    LEDGER_GENESIS_HASH, LedgerEntry, TOOL_EFFECT_COMPLETED, TOOL_EFFECT_FAILED,
    TOOL_EFFECT_PENDING, ledger_entry_hash,
};

/// Decode one ledger row from index-scan bytes.
pub(crate) fn decode_entry(bytes: &[u8]) -> Result<LedgerEntry> {
    serde_json::from_slice(bytes)
        .map_err(|e| PrimeCortexError::Storage(format!("ledger entry decode: {e}")))
}

/// Key of ledger row `seq`.
pub(crate) fn ledger_key(seq: i64) -> Vec<u8> {
    Key::new().u64(u64::try_from(seq).unwrap_or(0)).into_bytes()
}

impl SessionStore {
    /// Allocate the effect-ledger turn index for a new turn of
    /// `session_id` (CORE-16): `max(history_count, previously
    /// allocated)` persisted in the counters row inside one
    /// transaction. Monotonic per session independent of transcript
    /// shape — in-turn compaction shrinks the persisted history but
    /// never renumbers later turns onto earlier effect keys.
    /// Crash-retry still dedups: a retry recomputes the same
    /// `history_count` from the restored transcript and the stored
    /// allocation equals it, so the same index is allocated again.
    pub fn allocate_turn_index(
        &self,
        session_id: &str,
        history_count: i64,
    ) -> Result<i64> {
        if session_id.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "allocate_turn_index: session_id must not be empty".to_owned(),
            ));
        }
        if history_count < 0 {
            return Err(PrimeCortexError::InvalidInput(
                "allocate_turn_index: history_count must be >= 0".to_owned(),
            ));
        }
        write_tx(&self.db, |tx| {
            let mut counters = counters_tx(tx)?;
            let previous = counters
                .turn_index_by_session
                .get(session_id)
                .copied()
                .unwrap_or(0);
            let allocated = previous.max(history_count);
            counters
                .turn_index_by_session
                .insert(session_id.to_owned(), allocated);
            put_counters_tx(tx, &counters)?;
            Ok(allocated)
        })
    }

    /// Begin one tool effect: insert the `pending` ledger row,
    /// chained to the session's previous entry, persisted before
    /// returning. Returns `(entry, true)` for a fresh row; when
    /// `effect_key` already exists returns `(existing, false)` and
    /// writes nothing (the caller must refuse re-execution).
    pub fn ledger_begin(
        &self,
        session_id: &str,
        turn_index: i64,
        effect_key: &str,
        tool: &str,
        args_hash: &str,
    ) -> Result<(LedgerEntry, bool)> {
        for (label, value) in [
            ("session_id", session_id),
            ("effect_key", effect_key),
            ("tool", tool),
            ("args_hash", args_hash),
        ] {
            if value.trim().is_empty() {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "ledger_begin: {label} must not be empty"
                )));
            }
        }
        if turn_index < 0 {
            return Err(PrimeCortexError::InvalidInput(
                "ledger_begin: turn_index must be >= 0".to_owned(),
            ));
        }
        let created_at = chrono::Utc::now().timestamp();
        write_tx(&self.db, |tx| {
            let existing = tx
                .index_scan(T_LEDGER, "effect_key", effect_key.as_bytes())
                .map_err(db_err)?;
            if let Some((_, bytes)) = existing.first() {
                return Ok((decode_entry(bytes)?, false));
            }
            let session_rows = tx
                .index_scan(T_LEDGER, "session_id", session_id.as_bytes())
                .map_err(db_err)?;
            let prev_hash = session_rows
                .last()
                .map(|(_, bytes)| decode_entry(bytes).map(|e| e.hash))
                .transpose()?
                .unwrap_or_else(|| LEDGER_GENESIS_HASH.to_owned());
            let mut counters = counters_tx(tx)?;
            let seq = counters.next_ledger_seq.max(1);
            counters.next_ledger_seq = seq.saturating_add(1);
            let mut entry = LedgerEntry {
                seq,
                session_id: session_id.to_owned(),
                turn_index,
                effect_key: effect_key.to_owned(),
                tool: tool.to_owned(),
                args_hash: args_hash.to_owned(),
                status: TOOL_EFFECT_PENDING.to_owned(),
                result_hash: None,
                prev_hash,
                hash: String::new(),
                created_at,
            };
            entry.hash = ledger_entry_hash(&entry);
            tx.put_json(T_LEDGER, &ledger_key(seq), &entry)
                .map_err(db_err)?;
            put_counters_tx(tx, &counters)?;
            Ok((entry, true))
        })
    }

    /// Finalize one ledger entry after its tool ran. Identical
    /// re-finalization is idempotent; a conflicting outcome for an
    /// already-final entry is an error.
    pub fn ledger_complete(
        &self,
        effect_key: &str,
        status: &str,
        result_hash: &str,
    ) -> Result<LedgerEntry> {
        if !matches!(status, TOOL_EFFECT_COMPLETED | TOOL_EFFECT_FAILED) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "ledger_complete: status must be completed|failed, got {status:?}"
            )));
        }
        if effect_key.trim().is_empty() || result_hash.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "ledger_complete: effect_key and result_hash must not be empty".to_owned(),
            ));
        }
        write_tx(&self.db, |tx| {
            let rows = tx
                .index_scan(T_LEDGER, "effect_key", effect_key.as_bytes())
                .map_err(db_err)?;
            let Some((_, bytes)) = rows.first() else {
                return Err(PrimeCortexError::NotFound(format!(
                    "tool effect {effect_key}"
                )));
            };
            let mut entry = decode_entry(bytes)?;
            if entry.status == status && entry.result_hash.as_deref() == Some(result_hash) {
                return Ok(entry);
            }
            if entry.status != TOOL_EFFECT_PENDING {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "tool effect {effect_key} already finalized as {} with a different outcome",
                    entry.status
                )));
            }
            entry.status = status.to_owned();
            entry.result_hash = Some(result_hash.to_owned());
            entry.hash = ledger_entry_hash(&entry);
            tx.put_json(T_LEDGER, &ledger_key(entry.seq), &entry)
                .map_err(db_err)?;
            Ok(entry)
        })
    }
}
