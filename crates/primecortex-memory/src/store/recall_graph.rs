//! Recall post-passes: entity/utility rescoring, 1-hop graph
//! expansion + contradiction decay, and RRF fusion. Candidate and
//! neighbour rows are fetched through CortexDB index scans; the
//! scoring math stays in `crate::rank`.

use primecortex_db::Key;
use primecortex_types::{MemoryEntry, Result};

use super::api::{MemoryStore, T_ENTITY_LINKS, T_RELATIONS, db_err, fetch_stored};
use super::recall::{entry_passes_filters, scan_all_entries};
use super::state::{CANDIDATE_CAP, VECTOR_FLOOR};
use super::upsert::{decode_link, decode_relation};
use crate::rank::{
    FusionMode, RecallQuery, ScoredEntry, contradiction_decay_factor, entity_boost,
    entity_match_weight, extract_query_entities, passes_tag_filter, rescore_with_entity_utility,
    rescore_with_graph, rrf_fuse, score_hit_with_vector, tag_overlap, texts_contradict,
};
use std::collections::{HashMap, HashSet};

/// Entry ids of `scored` ranked by one score-part accessor, descending.
fn rank_ids_by(
    scored: &[ScoredEntry<MemoryEntry>],
    key: fn(&crate::rank::ScoreParts) -> f32,
) -> Vec<String> {
    let mut ids: Vec<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
    let part: HashMap<String, f32> = scored
        .iter()
        .map(|s| (s.entry.id.to_string(), key(&s.score)))
        .collect();
    ids.sort_by(|a, b| {
        part.get(b)
            .copied()
            .unwrap_or(0.0)
            .partial_cmp(&part.get(a).copied().unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(b))
    });
    ids
}

/// Replace each candidate's total with its normalised RRF score.
pub(crate) fn apply_rrf_fusion(scored: &mut [ScoredEntry<MemoryEntry>]) {
    if scored.len() < 2 {
        return;
    }
    let by_total = rank_ids_by(scored, |p| p.total);
    let by_text = rank_ids_by(scored, |p| p.text);
    let by_recency = rank_ids_by(scored, |p| p.recency);
    let by_vector = rank_ids_by(scored, |p| p.vector);
    let mut rankings: Vec<&[String]> = vec![&by_total, &by_text, &by_recency];
    if scored.iter().any(|s| s.score.vector > 0.0) {
        rankings.push(&by_vector);
    }
    let fused = rrf_fuse(&rankings, 60.0);
    let Some(best) = fused.first().map(|(_, score)| *score) else {
        return;
    };
    if best <= 0.0 {
        return;
    }
    let fused_map: HashMap<String, f64> = fused.into_iter().collect();
    for hit in scored.iter_mut() {
        let score = fused_map
            .get(&hit.entry.id.to_string())
            .copied()
            .unwrap_or(0.0);
        hit.score.total = ((score / best) as f32).clamp(0.0, 1.0);
    }
}

/// Entity boost + utility blend for current candidates (links are
/// fetched per candidate through the `entry` index).
pub(crate) fn apply_entity_and_utility(
    store: &MemoryStore,
    query: &RecallQuery,
    scored: &mut [ScoredEntry<MemoryEntry>],
) -> Result<()> {
    let query_entities = if query.weights.entity > 0.0 {
        extract_query_entities(&query.query)
    } else {
        Vec::new()
    };
    for hit in scored.iter_mut() {
        let mut links: Vec<(String, f32)> = Vec::new();
        if !query_entities.is_empty() {
            let rows = store
                .db_handle()
                .index_scan(T_ENTITY_LINKS, "entry", hit.entry.id.to_string().as_bytes())
                .map_err(db_err)?;
            for (_, bytes) in rows {
                let link = decode_link(&bytes)?;
                if link.entry_id == hit.entry.id.to_string() {
                    links.push((link.entity_tag.clone(), link.weight()));
                }
            }
        }
        let floor_passed = hit.bm25.is_some() || hit.cosine.is_some_and(|c| c >= VECTOR_FLOOR);
        let boost = if floor_passed && !query_entities.is_empty() {
            let m = entity_match_weight(&links, &query_entities);
            entity_boost(m, links.len())
        } else {
            0.0
        };
        hit.score = rescore_with_entity_utility(
            hit.score,
            boost,
            hit.entry.effective_q_utility(),
            &query.weights,
        );
    }
    Ok(())
}

/// 1-hop graph expansion + contradiction decay over the scored set.
pub(crate) fn apply_graph_and_contradictions(
    store: &MemoryStore,
    query: &RecallQuery,
    as_of: Option<i64>,
    scored: &mut Vec<ScoredEntry<MemoryEntry>>,
) -> Result<()> {
    if scored.is_empty() {
        return Ok(());
    }
    // Contradiction pool: filtered, most-recent-first, capped.
    let mut pool: Vec<MemoryEntry> = {
        let mut rows: Vec<super::state::StoredMemoryEntry> = scan_all_entries(store)?
            .into_iter()
            .filter(|s| entry_passes_filters(&s.entry, &query.tags, as_of))
            .collect();
        rows.sort_by(|a, b| {
            b.entry
                .last_used_at
                .cmp(&a.entry.last_used_at)
                .then_with(|| b.seq.cmp(&a.seq))
        });
        rows.truncate(CANDIDATE_CAP);
        rows.into_iter().map(|s| s.entry).collect()
    };
    pool.sort_by_key(|a| std::cmp::Reverse(a.last_used_at));
    let decay_for = |entry: &MemoryEntry| -> f32 {
        let mut contradictors = 0usize;
        for other in &pool {
            if other.id == entry.id {
                continue;
            }
            let newer = other.last_used_at > entry.last_used_at
                || (other.last_used_at == entry.last_used_at
                    && other.created_at > entry.created_at);
            if newer && texts_contradict(&entry.text, &other.text) {
                contradictors += 1;
            }
        }
        contradiction_decay_factor(contradictors)
    };
    for hit in scored.iter_mut() {
        let factor = decay_for(&hit.entry);
        if factor < 1.0 {
            hit.score = rescore_with_graph(
                hit.score,
                hit.score.graph,
                hit.score.confidence * factor,
                &query.weights,
            );
        }
    }
    // 1-hop neighbours of the seeds via relation scans/index.
    let seed_relevance: HashMap<String, f32> = scored
        .iter()
        .map(|s| (s.entry.id.to_string(), s.score.text.max(s.score.total)))
        .collect();
    let mut bonuses: HashMap<String, f32> = HashMap::new();
    let mut consider =
        |neighbour: &str, weight: f32, relevance: f32, bonuses: &mut HashMap<String, f32>| {
            let bonus = weight.clamp(0.0, 1.0) * relevance;
            let slot = bonuses.entry(neighbour.to_owned()).or_insert(0.0);
            if bonus > *slot {
                *slot = bonus;
            }
        };
    for seed_id in seed_relevance.keys().cloned().collect::<Vec<_>>() {
        let relevance = seed_relevance[&seed_id];
        let outgoing = store
            .db_handle()
            .scan_prefix(T_RELATIONS, &Key::new().str(&seed_id).into_bytes())
            .map_err(db_err)?;
        for (_, bytes) in outgoing {
            let rel = decode_relation(&bytes)?;
            if rel.entry_id == seed_id {
                consider(
                    &rel.target_id.clone(),
                    rel.weight(),
                    relevance,
                    &mut bonuses,
                );
            }
        }
        let incoming = store
            .db_handle()
            .index_scan(T_RELATIONS, "target", seed_id.as_bytes())
            .map_err(db_err)?;
        for (_, bytes) in incoming {
            let rel = decode_relation(&bytes)?;
            if rel.target_id == seed_id {
                consider(&rel.entry_id.clone(), rel.weight(), relevance, &mut bonuses);
            }
        }
    }
    if bonuses.is_empty() {
        return Ok(());
    }
    let present: HashSet<String> = scored.iter().map(|s| s.entry.id.to_string()).collect();
    for hit in scored.iter_mut() {
        let id = hit.entry.id.to_string();
        if let Some(bonus) = bonuses.get(&id).copied() {
            let merged = hit.score.graph.max(bonus);
            hit.score = rescore_with_graph(hit.score, merged, hit.score.confidence, &query.weights);
        }
    }
    for (neighbour_id, bonus) in bonuses {
        if present.contains(&neighbour_id) {
            continue;
        }
        let Some(stored) = fetch_stored(store.db_handle(), &neighbour_id)? else {
            continue;
        };
        let entry = stored.entry;
        if !passes_tag_filter(&entry.tags, &query.tags)
            || !super::recall::entry_visible_in_recall(&entry.tags, &query.tags)
        {
            continue;
        }
        if as_of.is_some_and(|t| !entry.is_valid_at(t)) {
            continue;
        }
        let factor = decay_for(&entry);
        let effective = entry.confidence * factor;
        let mut score = score_hit_with_vector(
            0.0,
            effective,
            entry.last_used_at,
            tag_overlap(&entry.tags, &query.tags),
            query,
            None,
        );
        score.utility = entry.effective_q_utility();
        score = rescore_with_graph(score, bonus, effective, &query.weights);
        scored.push(ScoredEntry {
            entry,
            score,
            bm25: None,
            cosine: None,
        });
    }
    let _ = FusionMode::WeightedSum;
    Ok(())
}
