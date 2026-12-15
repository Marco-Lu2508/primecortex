//! Upsert with dedup-merge, entity-link refresh and relation
//! re-pointing — all inside the caller's single write transaction.

use primecortex_db::Key;
use primecortex_db::db::Tx;
use primecortex_types::{MemoryEntry, PrimeCortexError, Result};

use super::api::{T_ENTITY_LINKS, T_ENTRIES, T_RELATIONS, db_err, entry_key, relation_key};
use super::state::{DEDUP_BOOST, StoredEntityLink, StoredMemoryEntry, StoredRelation, kind_str};
use crate::rank::{entry_entity_links, normalize_text};

/// Decode one stored entry from table bytes.
pub(crate) fn decode_entry(bytes: &[u8]) -> Result<StoredMemoryEntry> {
    serde_json::from_slice(bytes)
        .map_err(|e| PrimeCortexError::Storage(format!("memory entry decode: {e}")))
}

/// Decode one stored relation from table bytes.
pub(crate) fn decode_relation(bytes: &[u8]) -> Result<StoredRelation> {
    serde_json::from_slice(bytes)
        .map_err(|e| PrimeCortexError::Storage(format!("memory relation decode: {e}")))
}

/// Decode one stored entity link from table bytes.
pub(crate) fn decode_link(bytes: &[u8]) -> Result<StoredEntityLink> {
    serde_json::from_slice(bytes)
        .map_err(|e| PrimeCortexError::Storage(format!("entity link decode: {e}")))
}

/// Weight of one edge inside `tx`, if present.
fn relation_weight_tx(
    tx: &Tx<'_>,
    entry_id: &str,
    relation: &str,
    target_id: &str,
) -> Result<Option<f32>> {
    match tx
        .get(T_RELATIONS, &relation_key(entry_id, relation, target_id))
        .map_err(db_err)?
    {
        Some(bytes) => Ok(Some(decode_relation(&bytes)?.weight())),
        None => Ok(None),
    }
}

/// Put one relation row inside `tx`.
pub(crate) fn put_relation_tx(tx: &mut Tx<'_>, rel: &StoredRelation) -> Result<()> {
    tx.put_json(
        T_RELATIONS,
        &relation_key(&rel.entry_id, &rel.relation, &rel.target_id),
        rel,
    )
    .map_err(db_err)
}

/// Rebuild the entity links for one entry inside `tx` (delete via
/// the `entry` index, then insert the freshly derived links).
pub(crate) fn refresh_entity_links_tx(
    tx: &mut Tx<'_>,
    entry_id: &str,
    tags: &[String],
    text: &str,
) -> Result<()> {
    let existing = tx
        .index_scan(T_ENTITY_LINKS, "entry", entry_id.as_bytes())
        .map_err(db_err)?;
    for (key, bytes) in existing {
        let link = decode_link(&bytes)?;
        if link.entry_id == entry_id {
            tx.delete(T_ENTITY_LINKS, &key).map_err(db_err)?;
        }
    }
    for (tag, weight) in entry_entity_links(tags, text) {
        let link = StoredEntityLink {
            entity_tag: tag.clone(),
            entry_id: entry_id.to_owned(),
            weight_bits: weight.to_bits(),
        };
        let key = Key::new().str(&tag).str(entry_id).into_bytes();
        tx.put_json(T_ENTITY_LINKS, &key, &link).map_err(db_err)?;
    }
    Ok(())
}

/// Re-point every relation touching `from_id` at `to_id` inside
/// `tx`, then delete `from_id`'s remaining edges. Colliding edges
/// keep the stronger weight; would-be self-edges are dropped.
pub(crate) fn repoint_relations_tx(tx: &mut Tx<'_>, from_id: &str, to_id: &str) -> Result<()> {
    let outgoing_rows = tx
        .scan_prefix(T_RELATIONS, &Key::new().str(from_id).into_bytes())
        .map_err(db_err)?;
    let outgoing: Vec<StoredRelation> = outgoing_rows
        .iter()
        .map(|(_, b)| decode_relation(b))
        .collect::<Result<Vec<_>>>()?;
    for rel in &outgoing {
        let tgt = if rel.target_id == from_id {
            to_id
        } else {
            &rel.target_id
        };
        if tgt == to_id {
            continue;
        }
        let w = rel.weight();
        let best = relation_weight_tx(tx, to_id, &rel.relation, tgt)?.map_or(w, |e| e.max(w));
        put_relation_tx(
            tx,
            &StoredRelation::from_parts(to_id, &rel.relation, tgt, best),
        )?;
    }
    tx.delete_prefix(T_RELATIONS, &Key::new().str(from_id).into_bytes())
        .map_err(db_err)?;
    let incoming_rows = tx
        .index_scan(T_RELATIONS, "target", from_id.as_bytes())
        .map_err(db_err)?;
    let incoming: Vec<StoredRelation> = incoming_rows
        .iter()
        .map(|(_, b)| decode_relation(b))
        .collect::<Result<Vec<_>>>()?;
    for rel in &incoming {
        if rel.entry_id == to_id || rel.entry_id == from_id || rel.target_id != from_id {
            continue;
        }
        let w = rel.weight();
        let best =
            relation_weight_tx(tx, &rel.entry_id, &rel.relation, to_id)?.map_or(w, |e| e.max(w));
        put_relation_tx(
            tx,
            &StoredRelation::from_parts(&rel.entry_id, &rel.relation, to_id, best),
        )?;
        tx.delete(
            T_RELATIONS,
            &relation_key(&rel.entry_id, &rel.relation, &rel.target_id),
        )
        .map_err(db_err)?;
    }
    Ok(())
}

/// Insert/merge logic of `MemoryStore::upsert`, running inside `tx`.
/// `next_seq` is the caller-owned seq counter (bumped on insert).
pub(crate) fn upsert_inner_tx(
    tx: &mut Tx<'_>,
    entry: &MemoryEntry,
    next_seq: &mut u64,
) -> Result<String> {
    let id = entry.id.to_string();
    let norm = normalize_text(&entry.text);
    if !norm.is_empty() {
        let dedup_key = format!("{}\u{1f}{}", kind_str(entry.kind), norm);
        let rows = tx
            .index_scan(T_ENTRIES, "dedup", dedup_key.as_bytes())
            .map_err(db_err)?;
        let mut survivor: Option<StoredMemoryEntry> = None;
        for (_, bytes) in &rows {
            let candidate = decode_entry(bytes)?;
            if candidate.entry.id.to_string() != id
                && candidate.entry.kind == entry.kind
                && candidate.normalized_text == norm
            {
                survivor = Some(candidate);
                break;
            }
        }
        if let Some(keep) = survivor {
            let keep_id = keep.entry.id.to_string();
            let mut merged_tags = keep.entry.tags.clone();
            for t in &entry.tags {
                if !merged_tags.iter().any(|m| m.eq_ignore_ascii_case(t)) {
                    merged_tags.push(t.clone());
                }
            }
            let boosted = (keep.entry.confidence.max(entry.confidence) + DEDUP_BOOST).min(1.0);
            let mut merged = keep.entry.clone();
            merged.confidence = boosted;
            merged.tags = merged_tags;
            merged.last_used_at = keep.entry.last_used_at.max(entry.last_used_at);
            merged.created_at = keep.entry.created_at.min(entry.created_at);
            merged.text = entry.text.clone();
            if entry.embedding.is_some() {
                merged.embedding = entry.embedding.clone();
            }
            merged.importance = match (keep.entry.importance, entry.importance) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            merged.insight_count = match (keep.entry.insight_count, entry.insight_count) {
                (Some(a), Some(b)) => Some(a + b),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if entry.valid_from.is_some() {
                merged.valid_from = entry.valid_from;
            }
            if entry.valid_until.is_some() {
                merged.valid_until = entry.valid_until;
            }
            if entry.expired_at.is_some() {
                merged.expired_at = entry.expired_at;
            }
            if entry.source_text.is_some() {
                merged.source_text = entry.source_text.clone();
            }
            if entry.state_key.is_some() {
                merged.state_key = entry.state_key.clone();
            }
            if entry.q_utility.is_some() {
                merged.q_utility = entry.q_utility;
            }
            let merged_text = merged.text.clone();
            let merged_tags = merged.tags.clone();
            repoint_relations_tx(tx, &id, &keep_id)?;
            if id != keep_id {
                tx.delete(T_ENTRIES, &entry_key(&id)).map_err(db_err)?;
                let links = tx
                    .index_scan(T_ENTITY_LINKS, "entry", id.as_bytes())
                    .map_err(db_err)?;
                for (key, _) in links {
                    tx.delete(T_ENTITY_LINKS, &key).map_err(db_err)?;
                }
            }
            let stored = StoredMemoryEntry {
                entry: merged,
                normalized_text: norm.clone(),
                confidence_anchor: Some(boosted),
                seq: keep.seq,
            };
            tx.put_json(T_ENTRIES, &entry_key(&keep_id), &stored)
                .map_err(db_err)?;
            refresh_entity_links_tx(tx, &keep_id, &merged_tags, &merged_text)?;
            return Ok(keep_id);
        }
    }
    let existing = tx.get(T_ENTRIES, &entry_key(&id)).map_err(db_err)?;
    let seq = match existing {
        Some(bytes) => decode_entry(&bytes)?.seq,
        None => {
            let seq = *next_seq;
            *next_seq = next_seq.saturating_add(1);
            seq
        }
    };
    let stored = StoredMemoryEntry {
        entry: entry.clone(),
        normalized_text: norm,
        confidence_anchor: Some(entry.confidence),
        seq,
    };
    tx.put_json(T_ENTRIES, &entry_key(&id), &stored)
        .map_err(db_err)?;
    refresh_entity_links_tx(tx, &id, &entry.tags, &entry.text)?;
    Ok(id)
}
