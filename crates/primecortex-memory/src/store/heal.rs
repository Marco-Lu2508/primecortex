//! Legacy-state healing for migration: recompute normalized text,
//! merge duplicate rows and rebuild entity links on the parsed
//! `MemoryDbState` before rows are copied into CortexDB.

use super::state::{
    DEDUP_BOOST, MemoryDbState, StoredEntityLink, StoredMemoryEntry, StoredRelation, kind_str,
};
use crate::rank::{entry_entity_links, normalize_text};
use std::collections::BTreeMap;

/// Heal derived state after loading a file built by older/other writers:
/// recompute every `normalized_text` from its text, merge pre-existing
/// duplicate `(kind, normalized_text)` rows (relations re-pointed at
/// the survivor), then rebuild all entity links from `entity:` tags.
pub(crate) fn cleanup_state(state: &mut MemoryDbState) {
    for stored in state.entries.values_mut() {
        stored.normalized_text = normalize_text(&stored.entry.text);
    }
    dedupe_existing(state);
    let ids: Vec<String> = state.entries.keys().cloned().collect();
    for id in ids {
        if let Some(stored) = state.entries.get(&id) {
            let tags = stored.entry.tags.clone();
            let text = stored.entry.text.clone();
            refresh_entity_links(state, &id, &tags, &text);
        }
    }
}

/// Rebuild the entity links for one entry from its `entity:` tags (see
/// [`crate::rank::entry_entity_links`] for the primary/secondary
/// weighting). Called on every upsert path (insert, replace,
/// dedup-merge) so links never outlive their tags.
pub(crate) fn refresh_entity_links(
    state: &mut MemoryDbState,
    entry_id: &str,
    tags: &[String],
    text: &str,
) {
    state.retain_entity_links(|l| l.entry_id == entry_id);
    for (tag, weight) in entry_entity_links(tags, text) {
        state.upsert_entity_link(StoredEntityLink {
            entity_tag: tag,
            entry_id: entry_id.to_owned(),
            weight_bits: weight.to_bits(),
        });
    }
}

/// Re-point every relation touching `from_id` at `to_id` (used when
/// `from_id` is merged away into `to_id`), then delete `from_id`'s
/// remaining edges. Colliding edges keep the stronger weight; edges
/// that would become self-edges on the survivor (including
/// `from <-> to` edges) are dropped. No dangling edges: after this
/// call nothing references `from_id` any more.
pub(crate) fn repoint_relations(state: &mut MemoryDbState, from_id: &str, to_id: &str) {
    let outgoing: Vec<StoredRelation> = state
        .relations
        .iter()
        .filter(|r| r.entry_id == from_id)
        .cloned()
        .collect();
    for rel in outgoing {
        let tgt = if rel.target_id == from_id {
            to_id.to_owned()
        } else {
            rel.target_id.clone()
        };
        if tgt == to_id {
            continue; // would become a self-edge on the survivor
        }
        let w = rel.weight();
        let best = state
            .relation_weight(to_id, &rel.relation, &tgt)
            .map_or(w, |e| e.max(w));
        state.upsert_relation(StoredRelation::from_parts(to_id, &rel.relation, &tgt, best));
    }
    state.retain_relations(|r| r.entry_id == from_id);
    let incoming: Vec<StoredRelation> = state
        .relations
        .iter()
        .filter(|r| r.target_id == from_id)
        .cloned()
        .collect();
    for rel in incoming {
        if rel.entry_id == to_id || rel.entry_id == from_id {
            continue; // survivor self-edge or the merged row itself
        }
        let w = rel.weight();
        let best = state
            .relation_weight(&rel.entry_id, &rel.relation, to_id)
            .map_or(w, |e| e.max(w));
        state.upsert_relation(StoredRelation::from_parts(
            &rel.entry_id,
            &rel.relation,
            to_id,
            best,
        ));
    }
    state.retain_relations(|r| r.target_id == from_id);
    state.retain_relations(|r| r.entry_id == r.target_id);
}

/// Merge pre-existing duplicate (kind, normalized text) rows: the most
/// recently used row survives with max confidence + boost; relations of
/// merged rows are re-pointed at the survivor. Runs at open so a file
/// carrying duplicates (written by older/concurrent writers) heals.
pub(crate) fn dedupe_existing(state: &mut MemoryDbState) {
    // Iterate duplicate groups until none remain (bounded: groups
    // shrink by >=1 per pass).
    for _ in 0..10_000 {
        let mut groups: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        for (id, stored) in &state.entries {
            if !stored.normalized_text.is_empty() {
                let kind = kind_str(stored.entry.kind);
                groups
                    .entry((kind.to_owned(), stored.normalized_text.clone()))
                    .or_default()
                    .push(id.clone());
            }
        }
        let Some((_, members)) = groups.into_iter().find(|(_, ids)| ids.len() > 1) else {
            break;
        };
        let mut members: Vec<StoredMemoryEntry> = members
            .iter()
            .filter_map(|id| state.entries.get(id).cloned())
            .collect();
        // Survivor order: last_used_at DESC, confidence DESC, seq DESC.
        members.sort_by(|a, b| {
            b.entry
                .last_used_at
                .cmp(&a.entry.last_used_at)
                .then_with(|| {
                    b.entry
                        .confidence
                        .partial_cmp(&a.entry.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| b.seq.cmp(&a.seq))
        });
        let Some(survivor) = members.first() else {
            break;
        };
        let keep_id = survivor.entry.id.to_string();
        let keep_text = survivor.entry.text.clone();
        let mut merged_entry = survivor.entry.clone();
        for loser in &members[1..] {
            let loser_id = loser.entry.id.to_string();
            // Same merge rule as the runtime dedup in `upsert`:
            // tags union (case-insensitive), importance takes the max,
            // insight counts add up, the embedding and the optional
            // v2 fields fall back to the loser's value only when the
            // survivor has none.
            merged_entry.confidence = merged_entry.confidence.max(loser.entry.confidence);
            merged_entry.last_used_at = merged_entry.last_used_at.max(loser.entry.last_used_at);
            merged_entry.created_at = merged_entry.created_at.min(loser.entry.created_at);
            for t in &loser.entry.tags {
                if !merged_entry.tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                    merged_entry.tags.push(t.clone());
                }
            }
            if merged_entry.embedding.is_none() {
                merged_entry.embedding = loser.entry.embedding.clone();
            }
            merged_entry.importance = match (merged_entry.importance, loser.entry.importance) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            merged_entry.insight_count =
                match (merged_entry.insight_count, loser.entry.insight_count) {
                    (Some(a), Some(b)) => Some(a + b),
                    (a, b) => a.or(b),
                };
            if merged_entry.valid_from.is_none() {
                merged_entry.valid_from = loser.entry.valid_from;
            }
            if merged_entry.valid_until.is_none() {
                merged_entry.valid_until = loser.entry.valid_until;
            }
            if merged_entry.expired_at.is_none() {
                merged_entry.expired_at = loser.entry.expired_at;
            }
            if merged_entry.source_text.is_none() {
                merged_entry.source_text = loser.entry.source_text.clone();
            }
            if merged_entry.state_key.is_none() {
                merged_entry.state_key = loser.entry.state_key.clone();
            }
            if merged_entry.q_utility.is_none() {
                merged_entry.q_utility = loser.entry.q_utility;
            }
            repoint_relations(state, &loser_id, &keep_id);
            state.retain_entity_links(|l| l.entry_id == loser_id);
            state.entries.remove(&loser_id);
        }
        merged_entry.confidence = (merged_entry.confidence + DEDUP_BOOST).min(1.0);
        let merged_anchor = Some(merged_entry.confidence);
        if let Some(stored) = state.entries.get_mut(&keep_id) {
            stored.entry = merged_entry;
            stored.confidence_anchor = merged_anchor;
        }
        state.retain_relations(|r| r.entry_id == r.target_id);
        let keep_tags = state
            .entries
            .get(&keep_id)
            .map_or_else(Vec::new, |s| s.entry.tags.clone());
        refresh_entity_links(state, &keep_id, &keep_tags, &keep_text);
    }
}
