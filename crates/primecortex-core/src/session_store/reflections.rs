//! Reflection rows (`add_reflection` / `list_reflections`).

use primecortex_db::Key;
use primecortex_types::{PrimeCortexError, Result};

use super::api::{SessionStore, T_REFLECTIONS, counters_tx, db_err, put_counters_tx, write_tx};
use super::state::StoredReflection;

/// Retention cap (LEARN-13): reflections kept per session. The
/// oldest rows of a session are deleted in the same transaction
/// that inserts past the cap; other sessions are untouched. The
/// value mirrors the `list_reflections` return clamp (200), so
/// retention never discards a row a listing could have returned
/// beyond what it already caps. Documented in `docs/CONFIG.md`.
pub const MAX_REFLECTIONS_PER_SESSION: usize = 200;

impl SessionStore {
    /// Total number of stored reflections across all sessions
    /// (T32 honest bench counter; scans the reflections table).
    pub fn count_reflections(&self) -> Result<usize> {
        let rows = self.db.scan_prefix(T_REFLECTIONS, b"").map_err(db_err)?;
        Ok(rows.len())
    }

    /// Persist one reflection (Reflexion buffer). The id is assigned
    /// from the counters row inside the same transaction. Enforces
    /// [`MAX_REFLECTIONS_PER_SESSION`] for the reflection's session
    /// in that transaction (oldest ids deleted first).
    pub fn add_reflection(&self, reflection: &crate::reflect::Reflection) -> Result<i64> {
        let _ = serde_json::to_string(&reflection.evidence_ids)?;
        let row = StoredReflection {
            id: 0,
            session_id: reflection.session_id.clone(),
            trigger: reflection.trigger.label().to_owned(),
            trigger_json: reflection.trigger.to_json(),
            text: reflection.text.clone(),
            evidence_ids: reflection.evidence_ids.clone(),
            created_at: reflection.created_at,
        };
        let session_id = reflection.session_id.clone();
        write_tx(&self.db, |tx| {
            let mut counters = counters_tx(tx)?;
            let id = counters.next_reflection_id.max(1);
            counters.next_reflection_id = id.saturating_add(1);
            let mut stored = row.clone();
            stored.id = id;
            let key = Key::new().u64(u64::try_from(id).unwrap_or(0)).into_bytes();
            tx.put_json(T_REFLECTIONS, &key, &stored).map_err(db_err)?;
            put_counters_tx(tx, &counters)?;
            // LEARN-13 retention: index-scoped (session index),
            // oldest first, same transaction as the insert.
            let mut keys: Vec<(i64, Vec<u8>)> = Vec::new();
            let rows = tx
                .index_scan(T_REFLECTIONS, "session", session_id.as_bytes())
                .map_err(db_err)?;
            for (primary, bytes) in rows {
                let existing: StoredReflection = serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("reflection decode: {e}")))?;
                if existing.session_id == session_id {
                    keys.push((existing.id, primary));
                }
            }
            if keys.len() > MAX_REFLECTIONS_PER_SESSION {
                keys.sort_by_key(|(id, _)| *id);
                let excess = keys.len() - MAX_REFLECTIONS_PER_SESSION;
                for (_, primary) in keys.into_iter().take(excess) {
                    tx.delete(T_REFLECTIONS, &primary).map_err(db_err)?;
                }
            }
            Ok(id)
        })
    }

    /// List reflections of one session (or all when `session_id` is
    /// empty), newest first, capped at `limit` (clamped 1..=200).
    /// Session-scoped listings use the `session` secondary index
    /// (LEARN-13) and decode only that session's rows; the
    /// all-sessions listing is a whole-table scan by definition.
    pub fn list_reflections(
        &self,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<crate::reflect::Reflection>> {
        let cap = limit.clamp(1, 200);
        let rows = if session_id.is_empty() {
            self.db.scan_prefix(T_REFLECTIONS, b"").map_err(db_err)?
        } else {
            match self
                .db
                .index_scan(T_REFLECTIONS, "session", session_id.as_bytes())
            {
                Ok(rows) => rows,
                // A handle whose table predates the index
                // registration (should not happen: `define_tables`
                // runs at open) falls back to the full scan.
                Err(
                    primecortex_db::Error::IndexNotFound(_)
                    | primecortex_db::Error::TableNotFound(_),
                ) => self.db.scan_prefix(T_REFLECTIONS, b"").map_err(db_err)?,
                Err(e) => return Err(db_err(e)),
            }
        };
        let mut stored: Vec<StoredReflection> = Vec::new();
        for (_, bytes) in rows {
            let row: StoredReflection = serde_json::from_slice(&bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("reflection decode: {e}")))?;
            if session_id.is_empty() || row.session_id == session_id {
                stored.push(row);
            }
        }
        stored.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        stored.truncate(cap);
        Ok(stored
            .into_iter()
            .map(|r| crate::reflect::Reflection {
                session_id: r.session_id,
                trigger: crate::reflect::ReflectionTrigger::from_json(&r.trigger_json, &r.trigger),
                text: r.text,
                evidence_ids: r.evidence_ids,
                created_at: r.created_at,
            })
            .collect())
    }
}
