//! T58 per-scope sequence numbers + contradiction records:
//! interaction-count recency (not wall-clock) and a separate
//! contradiction keyspace that never touches utility counters.

use serde::{Deserialize, Serialize};

/// Scope-sequence table name (one counter row per scope).
pub(crate) const T_SCOPE_SEQ: &str = "scope_seq";
/// Contradiction table name (per item id).
pub(crate) const T_CONTRADICTIONS: &str = "item_contradictions";

/// One scope's sequence counter (`next` = next to assign).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSeq {
    /// Next sequence number to assign (starts at 1).
    pub next: i64,
}

/// Contradiction record for one fact/lesson item (T58 item 5):
/// timestamps are SEQUENCE numbers in the item's scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContradictionRecord {
    /// Item id (memory entry uuid string or lesson id).
    pub item_id: String,
    /// Sequence numbers of judged-failed verdicts that rendered
    /// this item (and passed verdicts that re-confirmed it are
    /// tracked separately below).
    #[serde(default)]
    pub contradicted_seqs: Vec<i64>,
    /// Sequence numbers of passed verdicts rendering this item
    /// AFTER its last contradiction (re-confirmations).
    #[serde(default)]
    pub reconfirmed_seqs: Vec<i64>,
}

impl ContradictionRecord {
    /// Demoted when ≥2 contradictions inside the last 10
    /// sequence steps (relative to `current_seq`) with no
    /// re-confirmation after the last contradiction.
    #[must_use]
    pub fn is_demoted(&self, current_seq: i64) -> bool {
        let recent: Vec<i64> = self
            .contradicted_seqs
            .iter()
            .copied()
            .filter(|s| current_seq - s < 10)
            .collect();
        if recent.len() < 2 {
            return false;
        }
        let last_contra = *recent.iter().max().unwrap_or(&0);
        !self.reconfirmed_seqs.iter().any(|s| *s > last_contra)
    }
}
