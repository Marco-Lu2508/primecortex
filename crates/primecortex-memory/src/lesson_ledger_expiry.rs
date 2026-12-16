//! Demotion expiry + release (T52, split out of `lesson_ledger`
//! for the file-size cap): demoted rows expire after
//! [`DEMOTION_EXPIRY_SESSIONS`] later sessions in scope (junk and
//! quality rows never expire), and any row can be dropped by
//! hash via the `--release-rejected` command.

use crate::lesson_ledger::{
    DEMOTION_EXPIRY_SESSIONS, REJECT_DEMOTED, RejectedLesson, T_LESSON_REJECTED, ledger_key,
};
use crate::store::MemoryStore;
use crate::store::api::{db_err, write_tx};
use primecortex_types::{PrimeCortexError, Result};

/// Drop one ledger row by (hash, scope) — the
/// `--release-rejected <id|hash>` target (T52).
pub(crate) fn release_by_hash(
    store: &MemoryStore,
    text_hash: &str,
    scope_glob: &str,
) -> Result<bool> {
    let key = ledger_key(text_hash, scope_glob);
    write_tx(store.db_handle(), |tx| {
        let existed: Option<RejectedLesson> =
            tx.get_json(T_LESSON_REJECTED, &key).map_err(db_err)?;
        if existed.is_some() {
            tx.delete(T_LESSON_REJECTED, &key).map_err(db_err)?;
        }
        Ok(existed.is_some())
    })
}

/// Advance demotion expiry clocks by one session in
/// `scope_glob` (T52): called when a session verdict lands.
/// Rows at [`DEMOTION_EXPIRY_SESSIONS`] expire (deleted) so the
/// text may be re-proposed; junk/quality rows never expire here.
pub(crate) fn advance_scope_session(store: &MemoryStore, scope_glob: &str) -> Result<usize> {
    write_tx(store.db_handle(), |tx| {
        let rows = tx
            .scan_prefix(T_LESSON_REJECTED, &ledger_key("", scope_glob))
            .map_err(db_err)?;
        let mut expired = 0usize;
        for (key, bytes) in &rows {
            let mut row: RejectedLesson = serde_json::from_slice(bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("rejected-lesson decode: {e}")))?;
            if row.reason != REJECT_DEMOTED {
                continue;
            }
            row.sessions_since += 1;
            if row.sessions_since >= DEMOTION_EXPIRY_SESSIONS {
                tx.delete(T_LESSON_REJECTED, key).map_err(db_err)?;
                expired += 1;
            } else {
                tx.put_json(T_LESSON_REJECTED, key, &row).map_err(db_err)?;
            }
        }
        Ok(expired)
    })
}
