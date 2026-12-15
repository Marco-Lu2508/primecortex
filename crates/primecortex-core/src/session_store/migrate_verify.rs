//! Migration verification (session store): copied-db counts, spot
//! equality, counters and ledger-chain fidelity vs the legacy state.

use primecortex_db::Db;
use std::collections::BTreeMap;

use super::api::{COUNTERS_KEY, T_COUNTERS, message_key, meta_key};
use super::legacy::{SessionDbState, StoredSession};
use super::state::{Counters, LedgerEntry, StoredSessionMeta, verify_ledger_chain};

/// Verify the copied db against the parsed legacy state: per-table
/// counts, spot equality of first/last meta and message rows,
/// counters past the max id, and every ledger chain.
pub(crate) fn verify_migration(
    db: &Db,
    state: &SessionDbState,
    counts: &BTreeMap<String, usize>,
) -> std::result::Result<(), String> {
    use super::api::{T_INJECTIONS, T_LEDGER, T_MESSAGES, T_META, T_REFLECTIONS, T_WIRE};
    for (table, expected) in counts {
        let actual = db.count_prefix(table, b"").map_err(|e| e.to_string())?;
        if actual != *expected {
            return Err(format!("table {table} count {actual} != legacy {expected}"));
        }
    }
    // Spot equality: first/last session meta.
    if let (Some((first_id, first)), Some((last_id, last))) = (
        state.sessions.first_key_value(),
        state.sessions.last_key_value(),
    ) {
        for (sid, stored) in [(first_id, first), (last_id, last)] {
            let rows = db.get(T_META, &meta_key(sid)).map_err(|e| e.to_string())?;
            let Some(bytes) = rows else {
                return Err(format!("missing migrated meta for {sid}"));
            };
            let meta: StoredSessionMeta =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if meta.session.id != stored.session.id
                || meta.parent_id != stored.parent_id
                || meta.holdout_arm != stored.holdout_arm
            {
                return Err(format!("meta spot mismatch for {sid}"));
            }
        }
    }
    // Spot equality: first message of the first session carrying
    // messages, last message of the last such session.
    let with_messages: Vec<(&String, &StoredSession)> = state
        .sessions
        .iter()
        .filter(|(_, s)| !s.messages.is_empty())
        .collect();
    if let (Some((first_id, first)), Some((last_id, last))) =
        (with_messages.first(), with_messages.last())
    {
        let first_bytes = db
            .get(T_MESSAGES, &message_key(first_id, 0))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing first migrated message".to_string())?;
        let first_msg: primecortex_types::Message =
            serde_json::from_slice(&first_bytes).map_err(|e| e.to_string())?;
        if first_msg != first.messages[0] {
            return Err("first message spot mismatch".to_owned());
        }
        let last_seq = u64::try_from(last.messages.len() - 1).unwrap_or(0);
        let last_bytes = db
            .get(T_MESSAGES, &message_key(last_id, last_seq))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing last migrated message".to_string())?;
        let last_msg: primecortex_types::Message =
            serde_json::from_slice(&last_bytes).map_err(|e| e.to_string())?;
        if last_msg != *last.messages.last().unwrap_or(&first.messages[0]) {
            return Err("last message spot mismatch".to_owned());
        }
    }
    // Counters past every numbered row.
    let counters_bytes = db
        .get(T_COUNTERS, COUNTERS_KEY)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing counters row after migration".to_string())?;
    let counters: Counters = serde_json::from_slice(&counters_bytes).map_err(|e| e.to_string())?;
    let max_ref = state.reflections.iter().map(|r| r.id).max().unwrap_or(0);
    let max_inj = state
        .turn_injections
        .iter()
        .map(|r| r.seq)
        .max()
        .unwrap_or(0);
    let max_led = state.ledger.iter().map(|e| e.seq).max().unwrap_or(0);
    if counters.next_reflection_id <= max_ref
        || counters.next_injection_seq <= max_inj
        || counters.next_ledger_seq <= max_led
    {
        return Err("counters not past max id".to_owned());
    }
    // Ledger chains per session.
    let mut by_session: BTreeMap<String, Vec<LedgerEntry>> = BTreeMap::new();
    for entry in &state.ledger {
        by_session
            .entry(entry.session_id.clone())
            .or_default()
            .push(entry.clone());
    }
    for (sid, mut entries) in by_session {
        entries.sort_by_key(|e| e.seq);
        let rows = db
            .index_scan(T_LEDGER, "session_id", sid.as_bytes())
            .map_err(|e| e.to_string())?;
        let mut migrated: Vec<LedgerEntry> = rows
            .iter()
            .filter_map(|(_, bytes)| serde_json::from_slice(bytes).ok())
            .filter(|e: &LedgerEntry| e.session_id == sid)
            .collect();
        migrated.sort_by_key(|e| e.seq);
        if migrated.len() != entries.len() {
            return Err(format!("ledger count mismatch for {sid}"));
        }
        let report = verify_ledger_chain(&migrated);
        // A legacy chain may legitimately contain a tampered row;
        // verification here proves the COPY is faithful (hashes and
        // linkage identical to legacy), whether or not it verifies.
        let legacy_report = verify_ledger_chain(&entries);
        if report.chain_ok != legacy_report.chain_ok
            || report.broken_seq != legacy_report.broken_seq
            || report.pending_seqs != legacy_report.pending_seqs
            || migrated != entries
        {
            return Err(format!("ledger copy mismatch for {sid}"));
        }
    }
    let _ = (T_INJECTIONS, T_REFLECTIONS, T_WIRE);
    Ok(())
}
