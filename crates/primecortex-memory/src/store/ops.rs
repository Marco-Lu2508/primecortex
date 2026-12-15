//! Memory mutations: upsert, supersession, outcome, reinforce,
//! decay, relations, delete, embedding backfill, open-time prune.
//! Every public method is one CortexDB write transaction.

use primecortex_db::Key;
use primecortex_provider::embeddings::Embedder;
use primecortex_types::{MemoryEntry, PrimeCortexError, Result};

use super::api::{
    MemoryStore, T_ENTITY_LINKS, T_ENTRIES, T_LESSONS, T_RELATIONS, db_err, entry_key,
    put_seq_counter_tx, relation_key, seq_counter_tx, write_tx,
};
use super::state::{REINFORCE_STEP, StoredMemoryEntry, StoredRelation};
use super::upsert::{decode_entry, decode_relation, put_relation_tx, upsert_inner_tx};
use crate::graph::RelationKind;
use crate::rank::utility_update;

impl MemoryStore {
    /// Prune lessons past `LESSON_TTL_SECS` (never injected and
    /// unused since) and negative-attribution lessons (the
    /// [`crate::lessons::LESSON_PRUNE_MIN_INJECTIONS`] rule from
    /// `prune_lessons_at`, LEARN-13) in one transaction; called on
    /// file-backed open after migration. Returns the count pruned.
    pub(crate) fn prune_expired_lessons_on_open(&self) -> Result<usize> {
        let now = chrono::Utc::now().timestamp();
        let cutoff = now - crate::lessons::LESSON_TTL_SECS;
        let pruned = write_tx(&self.db, |tx| {
            let rows = tx.scan_prefix(T_LESSONS, b"").map_err(db_err)?;
            let mut count = 0usize;
            for (key, bytes) in rows {
                let lesson: crate::lessons::Lesson = serde_json::from_slice(&bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("lesson decode: {e}")))?;
                let expired = lesson.injections == 0 && lesson.last_used_at < cutoff;
                let negative = lesson.injections >= crate::lessons::LESSON_PRUNE_MIN_INJECTIONS
                    && lesson.harmful > lesson.helpful;
                if expired || negative {
                    tx.delete(T_LESSONS, &key).map_err(db_err)?;
                    count += 1;
                }
            }
            Ok(count)
        })?;
        if pruned > 0 {
            tracing::info!("pruned {pruned} expired lesson(s) on memory open");
        }
        Ok(pruned)
    }

    /// Insert an entry, or merge it into an existing row with the
    /// same normalized text + kind (see legacy docs for the merge
    /// rule). One transaction. Returns the surviving row id.
    pub fn upsert(&self, entry: &MemoryEntry) -> Result<String> {
        write_tx(&self.db, |tx| {
            let mut counter = seq_counter_tx(tx)?;
            let id = upsert_inner_tx(tx, entry, &mut counter.next_seq)?;
            put_seq_counter_tx(tx, &counter)?;
            Ok(id)
        })
    }

    /// Close the bi-temporal intervals of `old_id` because `new_id`
    /// supersedes it (one transaction; old row kept as history).
    pub fn apply_supersession(&self, new_id: &str, old_id: &str) -> Result<()> {
        write_tx(&self.db, |tx| apply_supersession_tx(tx, new_id, old_id))
    }

    /// Record a reuse outcome: utility moves toward `reward`
    /// (`Q <- Q + 0.1 * (r - Q)`, neutral 0.5 start, clamped).
    pub fn record_memory_outcome(&self, entry_id: &str, reward: f32) -> Result<()> {
        write_tx(&self.db, |tx| {
            let Some(bytes) = tx.get(T_ENTRIES, &entry_key(entry_id)).map_err(db_err)? else {
                return Err(PrimeCortexError::NotFound(format!(
                    "memory entry not found: {entry_id}"
                )));
            };
            let mut stored = decode_entry(&bytes)?;
            let next = utility_update(stored.entry.q_utility, reward);
            stored.entry.q_utility = Some(next);
            tx.put_json(T_ENTRIES, &entry_key(entry_id), &stored)
                .map_err(db_err)?;
            Ok(())
        })
    }

    /// Reinforce an entry after successful reuse (raises the
    /// undeayed confidence anchor, bumps `last_used_at`). Unknown
    /// ids remain a silent no-op (historical behaviour).
    pub fn reinforce(&self, id: &str) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        write_tx(&self.db, |tx| {
            let Some(bytes) = tx.get(T_ENTRIES, &entry_key(id)).map_err(db_err)? else {
                return Ok(());
            };
            let mut stored = decode_entry(&bytes)?;
            let base = stored.confidence_anchor.unwrap_or(stored.entry.confidence);
            let next = (base + REINFORCE_STEP).min(1.0);
            stored.entry.confidence = next;
            stored.confidence_anchor = Some(next);
            stored.entry.last_used_at = now;
            tx.put_json(T_ENTRIES, &entry_key(id), &stored)
                .map_err(db_err)?;
            Ok(())
        })
    }

    /// Decay stale entries with absolute semantics (recomputed from
    /// the undeayed anchor; idempotent for the same `now`). One
    /// transaction. Returns how many rows changed value.
    pub fn decay_stale(
        &self,
        now: i64,
        half_life_secs: i64,
        min_age_secs: i64,
        floor: f32,
    ) -> Result<usize> {
        write_tx(&self.db, |tx| {
            let rows = tx.scan_prefix(T_ENTRIES, b"").map_err(db_err)?;
            let threshold = now - min_age_secs;
            let mut changed = 0usize;
            for (key, bytes) in rows {
                let mut stored = decode_entry(&bytes)?;
                if stored.entry.last_used_at >= threshold {
                    continue;
                }
                let factor = crate::rank::decay_factor(
                    now - stored.entry.last_used_at,
                    half_life_secs,
                    floor,
                );
                if factor >= 0.999 {
                    continue;
                }
                let anchor = stored.confidence_anchor.unwrap_or(stored.entry.confidence);
                let next = (anchor * factor).clamp(0.0, 1.0);
                if (next - stored.entry.confidence).abs() < 1e-12 {
                    continue;
                }
                stored.entry.confidence = next;
                stored.confidence_anchor = Some(anchor);
                tx.put_json(T_ENTRIES, &key, &stored).map_err(db_err)?;
                changed += 1;
            }
            Ok(changed)
        })
    }

    /// Embed every entry without a matching-dimension vector, then
    /// persist all new vectors in ONE transaction (embedder
    /// failures abort before anything is written; a rerun resumes
    /// on the still-unembedded rows). Returns rows (re)embedded.
    pub async fn backfill_embeddings(&self, embedder: &dyn Embedder) -> Result<usize> {
        let rows = self.db.scan_prefix(T_ENTRIES, b"").map_err(db_err)?;
        let mut stored: Vec<StoredMemoryEntry> = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            stored.push(decode_entry(&bytes)?);
        }
        stored.sort_by_key(|s| s.seq);
        let want_dim = embedder.dimension();
        let mut pending: Vec<(String, Vec<f32>)> = Vec::new();
        for s in &stored {
            if let Some(vec) = &s.entry.embedding
                && (want_dim == 0 || vec.len() == want_dim)
            {
                continue;
            }
            let vector = embedder.embed(&s.entry.text).await?;
            pending.push((s.entry.id.to_string(), vector));
        }
        let count = pending.len();
        if count > 0 {
            write_tx(&self.db, |tx| {
                for (id, vector) in &pending {
                    if let Some(bytes) = tx.get(T_ENTRIES, &entry_key(id)).map_err(db_err)? {
                        let mut row = decode_entry(&bytes)?;
                        row.entry.embedding = Some(vector.clone());
                        tx.put_json(T_ENTRIES, &entry_key(id), &row)
                            .map_err(db_err)?;
                    }
                }
                Ok(())
            })?;
        }
        Ok(count)
    }

    /// Add (or replace) a knowledge-graph edge. Both endpoints must
    /// exist; self-edges rejected. Supersedes edges also close the
    /// target's intervals — all in one transaction.
    pub fn add_relation(
        &self,
        entry_id: &str,
        relation: RelationKind,
        target_id: &str,
        weight: f32,
    ) -> Result<()> {
        if entry_id == target_id {
            return Err(PrimeCortexError::InvalidInput(
                "memory relation must not be a self-edge".into(),
            ));
        }
        write_tx(&self.db, |tx| {
            for endpoint in [entry_id, target_id] {
                if tx
                    .get(T_ENTRIES, &entry_key(endpoint))
                    .map_err(db_err)?
                    .is_none()
                {
                    return Err(PrimeCortexError::NotFound(format!(
                        "memory entry not found: {endpoint}"
                    )));
                }
            }
            put_relation_tx(
                tx,
                &StoredRelation::from_parts(entry_id, relation.as_str(), target_id, weight),
            )?;
            if relation == RelationKind::Supersedes {
                apply_supersession_tx(tx, entry_id, target_id)?;
            }
            Ok(())
        })
    }

    /// Remove one edge. Returns whether an edge was deleted.
    pub fn remove_relation(
        &self,
        entry_id: &str,
        relation: RelationKind,
        target_id: &str,
    ) -> Result<bool> {
        write_tx(&self.db, |tx| {
            tx.delete(
                T_RELATIONS,
                &relation_key(entry_id, relation.as_str(), target_id),
            )
            .map_err(db_err)
        })
    }

    /// Delete one entry and its edges/links in one transaction.
    /// Returns whether a row existed.
    pub fn delete(&self, id: &str) -> Result<bool> {
        write_tx(&self.db, |tx| {
            tx.delete_prefix(T_RELATIONS, &Key::new().str(id).into_bytes())
                .map_err(db_err)?;
            let incoming = tx
                .index_scan(T_RELATIONS, "target", id.as_bytes())
                .map_err(db_err)?;
            for (key, bytes) in incoming {
                if decode_relation(&bytes)?.target_id == id {
                    tx.delete(T_RELATIONS, &key).map_err(db_err)?;
                }
            }
            let links = tx
                .index_scan(T_ENTITY_LINKS, "entry", id.as_bytes())
                .map_err(db_err)?;
            for (key, _) in links {
                tx.delete(T_ENTITY_LINKS, &key).map_err(db_err)?;
            }
            tx.delete(T_ENTRIES, &entry_key(id)).map_err(db_err)
        })
    }
}

/// Supersession interval closing inside `tx` (shared by
/// `apply_supersession` and supersedes edges).
pub(crate) fn apply_supersession_tx(
    tx: &mut primecortex_db::db::Tx<'_>,
    new_id: &str,
    old_id: &str,
) -> Result<()> {
    if new_id == old_id {
        return Err(PrimeCortexError::InvalidInput(
            "memory entry cannot supersede itself".into(),
        ));
    }
    let Some(new_bytes) = tx.get(T_ENTRIES, &entry_key(new_id)).map_err(db_err)? else {
        return Err(PrimeCortexError::NotFound(format!(
            "memory entry not found: {new_id}"
        )));
    };
    let new_entry = decode_entry(&new_bytes)?;
    let until = new_entry
        .entry
        .valid_from
        .unwrap_or(new_entry.entry.created_at);
    let Some(old_bytes) = tx.get(T_ENTRIES, &entry_key(old_id)).map_err(db_err)? else {
        return Err(PrimeCortexError::NotFound(format!(
            "memory entry not found: {old_id}"
        )));
    };
    let mut old_entry = decode_entry(&old_bytes)?;
    let now = chrono::Utc::now().timestamp();
    old_entry.entry.valid_until = Some(until);
    old_entry.entry.expired_at = Some(now);
    tx.put_json(T_ENTRIES, &entry_key(old_id), &old_entry)
        .map_err(db_err)
}
