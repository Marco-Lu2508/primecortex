//! Migration verification (memory store): copied-db counts, spot
//! equality of first/last rows and the seq counter vs legacy state.

use primecortex_db::{Db, Key};
use std::collections::BTreeMap;

use super::api::{COUNTERS_KEY, SeqCounter, T_COUNTERS, entry_key};
use super::state::{MemoryDbState, StoredMemoryEntry};

/// Verify the copied db: per-table counts, spot equality of
/// first/last entry rows, and the seq counter past every row.
pub(crate) fn verify_migration(
    db: &Db,
    state: &MemoryDbState,
    counts: &BTreeMap<String, usize>,
) -> std::result::Result<(), String> {
    use super::api::{T_ENTITY_LINKS, T_ENTRIES, T_LESSONS, T_RELATIONS};
    for (table, expected) in counts {
        let actual = db.count_prefix(table, b"").map_err(|e| e.to_string())?;
        if actual != *expected {
            return Err(format!("table {table} count {actual} != legacy {expected}"));
        }
    }
    if let (Some((first_id, first)), Some((last_id, last))) = (
        state.entries.first_key_value(),
        state.entries.last_key_value(),
    ) {
        for (id, stored) in [(first_id, first), (last_id, last)] {
            let bytes = db
                .get(T_ENTRIES, &entry_key(id))
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("missing migrated entry {id}"))?;
            let migrated: StoredMemoryEntry =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if migrated != *stored {
                return Err(format!("entry spot mismatch for {id}"));
            }
        }
    }
    // First/last keys of the remaining tables.
    let spot = |table: &str, keys: Vec<Vec<u8>>| -> std::result::Result<(), String> {
        if keys.is_empty() {
            return Ok(());
        }
        let rows = db.scan_prefix(table, b"").map_err(|e| e.to_string())?;
        let first = rows.first().map(|(k, _)| k.clone());
        let last = rows.last().map(|(k, _)| k.clone());
        if first.as_ref() != keys.first() || last.as_ref() != keys.last() {
            return Err(format!("{table} first/last key mismatch"));
        }
        Ok(())
    };
    spot(
        T_RELATIONS,
        state
            .relations
            .iter()
            .map(|r| {
                Key::new()
                    .str(&r.entry_id)
                    .str(&r.relation)
                    .str(&r.target_id)
                    .into_bytes()
            })
            .collect(),
    )?;
    spot(
        T_ENTITY_LINKS,
        state
            .entity_links
            .iter()
            .map(|l| Key::new().str(&l.entity_tag).str(&l.entry_id).into_bytes())
            .collect(),
    )?;
    spot(
        T_LESSONS,
        state.lessons.keys().map(|id| entry_key(id)).collect(),
    )?;
    let counter_bytes = db
        .get(T_COUNTERS, COUNTERS_KEY)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing seq counter after migration".to_string())?;
    let counter: SeqCounter = serde_json::from_slice(&counter_bytes).map_err(|e| e.to_string())?;
    if let Some(max_seq) = state.entries.values().map(|s| s.seq).max()
        && counter.next_seq <= max_seq
    {
        return Err("seq counter not past max entry seq".to_owned());
    }
    Ok(())
}
