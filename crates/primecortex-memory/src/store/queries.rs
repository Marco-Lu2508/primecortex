//! Memory read paths: get, relations, recent/tag listings, counts.

use primecortex_db::Key;
use primecortex_types::{MemoryEntry, Result};

use super::api::{MemoryStore, T_ENTRIES, T_RELATIONS, db_err, fetch_stored};
use super::state::StoredRelation;
use super::upsert::decode_relation;
use crate::graph::{Relation, RelationKind};

impl MemoryStore {
    /// Fetch one entry by id.
    pub fn get(&self, id: &str) -> Result<Option<MemoryEntry>> {
        Ok(fetch_stored(&self.db, id)?.map(|s| s.entry))
    }

    /// All outgoing edges of one entry, ordered by relation then target.
    pub fn relations_of(&self, entry_id: &str) -> Result<Vec<Relation>> {
        let rows = self
            .db
            .scan_prefix(T_RELATIONS, &Key::new().str(entry_id).into_bytes())
            .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for (_, bytes) in rows {
            let rel = decode_relation(&bytes)?;
            if rel.entry_id == entry_id {
                out.push(rel_to_relation(&rel));
            }
        }
        Ok(out)
    }

    /// All incoming edges pointing at one entry.
    pub fn relations_to(&self, target_id: &str) -> Result<Vec<Relation>> {
        let rows = self
            .db
            .index_scan(T_RELATIONS, "target", target_id.as_bytes())
            .map_err(db_err)?;
        let mut out: Vec<Relation> = Vec::new();
        for (_, bytes) in rows {
            let rel = decode_relation(&bytes)?;
            if rel.target_id == target_id {
                out.push(rel_to_relation(&rel));
            }
        }
        out.sort_by(|a, b| {
            a.relation
                .as_str()
                .cmp(b.relation.as_str())
                .then_with(|| a.entry_id.cmp(&b.entry_id))
        });
        Ok(out)
    }

    /// All edges of one kind, weight-desc.
    pub fn relations_by_kind(&self, relation: RelationKind) -> Result<Vec<Relation>> {
        let wanted = relation.as_str();
        let rows = self
            .db
            .index_scan(T_RELATIONS, "relation", wanted.as_bytes())
            .map_err(db_err)?;
        let mut out: Vec<Relation> = Vec::new();
        for (_, bytes) in rows {
            let rel = decode_relation(&bytes)?;
            if rel.relation == wanted {
                out.push(rel_to_relation(&rel));
            }
        }
        out.sort_by(|a, b| {
            b.weight
                .partial_cmp(&a.weight)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.entry_id.cmp(&b.entry_id))
                .then_with(|| a.target_id.cmp(&b.target_id))
        });
        Ok(out)
    }

    /// Newest `limit` entries (Generative-Agents memory stream order).
    pub fn recent_entries(&self, limit: usize) -> Result<Vec<MemoryEntry>> {
        let q = crate::rank::RecallQuery::at("", chrono::Utc::now().timestamp());
        let scored = self.recall_scored(&q, limit.clamp(1, 100))?;
        Ok(scored.into_iter().map(|s| s.entry).collect())
    }

    /// Explicit any-of tag lookup (case-insensitive), most recently
    /// used first, `limit` clamped to 1..=500. No pool exclusion:
    /// pole entries surface here by design (see legacy docs).
    pub fn entries_with_any_tag(&self, tags: &[String], limit: usize) -> Result<Vec<MemoryEntry>> {
        let limit = limit.clamp(1, 500);
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        let mut by_id: std::collections::BTreeMap<String, super::state::StoredMemoryEntry> =
            std::collections::BTreeMap::new();
        for tag in tags {
            let rows = self
                .db
                .index_scan(T_ENTRIES, "tag", tag.to_lowercase().as_bytes())
                .map_err(db_err)?;
            for (_, bytes) in rows {
                let stored = super::upsert::decode_entry(&bytes)?;
                if stored
                    .entry
                    .tags
                    .iter()
                    .any(|t| tags.iter().any(|w| w.eq_ignore_ascii_case(t)))
                {
                    by_id.insert(stored.entry.id.to_string(), stored);
                }
            }
        }
        let mut rows: Vec<super::state::StoredMemoryEntry> = by_id.into_values().collect();
        rows.sort_by(|a, b| {
            b.entry
                .last_used_at
                .cmp(&a.entry.last_used_at)
                .then_with(|| b.seq.cmp(&a.seq))
        });
        rows.truncate(limit);
        Ok(rows.into_iter().map(|s| s.entry).collect())
    }

    /// Number of stored entries.
    pub fn len(&self) -> Result<usize> {
        self.db.count_prefix(T_ENTRIES, b"").map_err(db_err)
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
}

fn rel_to_relation(rel: &StoredRelation) -> Relation {
    Relation {
        entry_id: rel.entry_id.clone(),
        relation: RelationKind::from_str_lossy(&rel.relation),
        target_id: rel.target_id.clone(),
        weight: rel.weight(),
    }
}
