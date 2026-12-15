//! Stored row types for the memory store (CortexDB tables) and the
//! legacy `PCMEM01` document shape kept for migration parsing.

use crate::graph::{Relation, RelationKind};
use crate::lessons::Lesson;
use crate::rank::normalize_text;
use primecortex_types::{MemoryEntry, MemoryKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Confidence gained when a duplicate upsert merges into an existing entry.
pub const DEDUP_BOOST: f32 = 0.08;
/// Confidence gained per explicit [`MemoryStore::reinforce`].
pub const REINFORCE_STEP: f32 = 0.05;
/// Default candidate pool for hybrid recall before the caller's `limit` cut.
pub(crate) const CANDIDATE_CAP: usize = 500;
/// Minimum cosine for a vector-only hit (no text match) to surface in
/// hybrid recall. Below this the entry stays out — a weak vector
/// resemblance must not crowd out real text matches.
pub(crate) const VECTOR_FLOOR: f32 = 0.35;
/// On-disk file header: every persisted store file starts with these
/// bytes followed by the JSON-serialized [`MemoryDbState`].
pub(crate) const FILE_HEADER: &[u8] = b"PCMEM01\n";

/// One stored memory entry: the public entry plus the store-internal
/// bookkeeping columns (dedup key and the undeayed confidence anchor
/// behind absolute `decay_stale` semantics, plus an insertion sequence
/// used as the stable row order for tie-breaks).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredMemoryEntry {
    pub(crate) entry: MemoryEntry,
    #[serde(default)]
    pub(crate) normalized_text: String,
    #[serde(default)]
    pub(crate) confidence_anchor: Option<f32>,
    #[serde(default)]
    pub(crate) seq: u64,
}

/// The complete persistable state of a [`MemoryStore`]: every memory
/// entry, every knowledge-graph edge, every entity link and every
/// lesson, serialized whole on each committed mutation (atomic rename,
/// so a crash mid-write leaves either the old or the new file, never a
/// torn one).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MemoryDbState {
    /// Next insertion sequence handed to a fresh entry row.
    #[serde(default)]
    pub(crate) next_seq: u64,
    /// All memory entries by id.
    #[serde(default)]
    pub(crate) entries: BTreeMap<String, StoredMemoryEntry>,
    /// Knowledge-graph edges, sorted by `(entry_id, relation, target_id)`.
    #[serde(default)]
    pub(crate) relations: Vec<StoredRelation>,
    /// Entity links, sorted by `(entity_tag, entry_id)`.
    #[serde(default)]
    pub(crate) entity_links: Vec<StoredEntityLink>,
    /// All lessons by id.
    #[serde(default)]
    pub(crate) lessons: BTreeMap<String, crate::lessons::Lesson>,
}

/// One stored knowledge-graph edge (the [`Relation`] row, serialized
/// flat so the state file stays plain JSON).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredRelation {
    pub(crate) entry_id: String,
    pub(crate) relation: String,
    pub(crate) target_id: String,
    pub(crate) weight_bits: u32,
}

impl StoredRelation {
    /// Key-triple comparison (identity), ignoring the weight payload.
    fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        self.entry_id
            .cmp(&other.entry_id)
            .then_with(|| self.relation.cmp(&other.relation))
            .then_with(|| self.target_id.cmp(&other.target_id))
    }

    pub(crate) fn weight(&self) -> f32 {
        f32::from_bits(self.weight_bits)
    }
    pub(crate) fn from_parts(entry_id: &str, relation: &str, target_id: &str, weight: f32) -> Self {
        Self {
            entry_id: entry_id.to_owned(),
            relation: relation.to_owned(),
            target_id: target_id.to_owned(),
            weight_bits: weight.to_bits(),
        }
    }
    pub(crate) fn to_relation(&self) -> Relation {
        Relation {
            entry_id: self.entry_id.clone(),
            relation: RelationKind::from_str_lossy(&self.relation),
            target_id: self.target_id.clone(),
            weight: self.weight(),
        }
    }
}

/// One stored entity link `(entity_tag, entry_id, weight)`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredEntityLink {
    pub(crate) entity_tag: String,
    pub(crate) entry_id: String,
    pub(crate) weight_bits: u32,
}

impl StoredEntityLink {
    /// Key-pair comparison (identity), ignoring the weight payload.
    fn cmp_key(&self, other: &Self) -> std::cmp::Ordering {
        self.entity_tag
            .cmp(&other.entity_tag)
            .then_with(|| self.entry_id.cmp(&other.entry_id))
    }

    pub(crate) fn weight(&self) -> f32 {
        f32::from_bits(self.weight_bits)
    }
}

impl MemoryDbState {
    /// Insert or replace one edge (PK `(entry_id, relation, target_id)`),
    /// keeping `relations` sorted by the key triple (weight is payload,
    /// not part of the identity — see [`StoredRelation::cmp_key`]).
    pub(crate) fn upsert_relation(&mut self, rel: StoredRelation) {
        match self.relations.binary_search_by(|probe| probe.cmp_key(&rel)) {
            Ok(idx) => self.relations[idx] = rel,
            Err(idx) => self.relations.insert(idx, rel),
        }
    }

    /// Weight of a specific edge, if present.
    pub(crate) fn relation_weight(
        &self,
        entry_id: &str,
        relation: &str,
        target_id: &str,
    ) -> Option<f32> {
        self.relations
            .iter()
            .find(|r| r.entry_id == entry_id && r.relation == relation && r.target_id == target_id)
            .map(StoredRelation::weight)
    }

    /// Insert or replace one entity link (PK `(entity_tag, entry_id)`),
    /// keeping `entity_links` sorted by the key pair (weight is payload).
    pub(crate) fn upsert_entity_link(&mut self, link: StoredEntityLink) {
        match self
            .entity_links
            .binary_search_by(|probe| probe.cmp_key(&link))
        {
            Ok(idx) => self.entity_links[idx] = link,
            Err(idx) => self.entity_links.insert(idx, link),
        }
    }

    /// Remove every relation matching `pred`; returns how many went.
    pub(crate) fn retain_relations(&mut self, pred: impl Fn(&StoredRelation) -> bool) -> usize {
        let before = self.relations.len();
        self.relations.retain(|r| !pred(r));
        before - self.relations.len()
    }

    /// Remove every entity link matching `pred`; returns how many went.
    pub(crate) fn retain_entity_links(
        &mut self,
        pred: impl Fn(&StoredEntityLink) -> bool,
    ) -> usize {
        let before = self.entity_links.len();
        self.entity_links.retain(|l| !pred(l));
        before - self.entity_links.len()
    }
}

/// Identity of the on-disk file as last loaded/flushed by this instance,

pub(crate) fn kind_str(k: MemoryKind) -> &'static str {
    match k {
        MemoryKind::Fact => "fact",
        MemoryKind::Preference => "preference",
        MemoryKind::Lesson => "lesson",
        MemoryKind::Procedure => "procedure",
        MemoryKind::Insight => "insight",
    }
}
