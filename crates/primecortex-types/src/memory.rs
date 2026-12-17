//! Durable memory entry types (the learning loop's long-term store).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Kind of a memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// A fact about the user/project learned from conversation.
    Fact,
    /// A preference or standing instruction.
    Preference,
    /// A lesson extracted from a completed/failed run.
    Lesson,
    /// Procedural knowledge (how to do a recurring task).
    Procedure,
    /// An ExpeL insight: a cross-trajectory lesson with an
    /// importance count (starts at 2, downvotes delete at 0,
    /// see `primecortex_memory::InsightOp`).
    Insight,
}

/// One durable memory entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEntry {
    /// Entry id.
    pub id: Uuid,
    /// Entry kind.
    pub kind: MemoryKind,
    /// Human-readable content.
    pub text: String,
    /// Optional scope tags, e.g. `["project:dirigent"]`.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Confidence 0.0–1.0; reinforced on reuse, decayed on contradiction.
    pub confidence: f32,
    /// Unix seconds of creation.
    pub created_at: i64,
    /// Unix seconds of last reinforcement/use.
    pub last_used_at: i64,
    /// Optional embedding vector (see `primecortex_provider::embeddings`).
    /// `None` means "not embedded yet": hybrid recall then ranks this
    /// entry by FTS/confidence/recency only. Stored as JSON floats in
    /// the memory store's `embedding_json` column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
    /// Generative-agents importance score (1–10): rated by the
    /// reflector at creation, or by heuristic (failure = high,
    /// success = medium) when no reflector rated it. `None` for
    /// entries written before this field existed (treated as
    /// neutral `5` by recall/reflection logic). Additive column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub importance: Option<i32>,
    /// ExpeL insight importance count (starts at 2 for kind=insight;
    /// ADD/EDIT/UPVOTE increment, DOWNVOTE decrements, 0 deletes).
    /// `None` for non-insight entries. Additive column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insight_count: Option<i32>,
    /// Bi-temporal validity start (unix seconds, Zep-style valid time):
    /// the fact holds in the world from here on. `None` means
    /// `created_at` (see [`MemoryEntry::effective_valid_from`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<i64>,
    /// Bi-temporal validity end (unix seconds): the fact stops holding
    /// at this instant (exclusive). `None` = still valid (open interval).
    /// Set by supersession ([`crate`]-side store logic closes the old
    /// entry's interval when a newer entry replaces it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<i64>,
    /// Transaction-time end (unix seconds): when this row stopped being
    /// the current record (exclusive). `None` = still current. Distinct
    /// from `valid_until`: a superseded fact may have *stopped holding*
    /// earlier than the moment the supersession was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expired_at: Option<i64>,
    /// Verbatim source snippet this entry was distilled from (Mem0-style
    /// provenance), when the extractor kept one. `None` for entries
    /// written directly or before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_text: Option<String>,
    /// Logical state slot this entry fills (e.g. `project:database`),
    /// letting callers supersede "the current value of X" without
    /// scanning texts. `None` = unslotted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
    /// MemRL-style utility estimate Q in `[0, 1]`: learned from reuse
    /// outcomes ([`q_utility`] rises on reward, falls on failure).
    /// `None` = never scored; ranking treats it as neutral `0.5`
    /// (see [`MemoryEntry::effective_q_utility`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q_utility: Option<f32>,
    /// Per-scope sequence at write (T58; `None` = pre-T58/unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict_seq: Option<i64>,
}

impl MemoryEntry {
    /// A new entry with neutral confidence (and no embedding yet).
    #[must_use]
    pub fn new(kind: MemoryKind, text: impl Into<String>) -> Self {
        let now = chrono::Utc::now().timestamp();
        Self {
            id: Uuid::new_v4(),
            kind,
            text: text.into(),
            tags: Vec::new(),
            confidence: 0.5,
            created_at: now,
            last_used_at: now,
            embedding: None,
            importance: None,
            insight_count: None,
            valid_from: None,
            valid_until: None,
            expired_at: None,
            source_text: None,
            state_key: None,
            q_utility: None,
            verdict_seq: None,
        }
    }

    /// Heuristic importance (Generative Agents): failures weigh high,
    /// successes medium, everything else neutral. The reflector may
    /// override with its own 1–10 rating at creation time.
    #[must_use]
    pub fn heuristic_importance(&self) -> i32 {
        match self.kind {
            MemoryKind::Lesson => 8,
            MemoryKind::Insight => 7,
            MemoryKind::Procedure => 6,
            MemoryKind::Preference => 5,
            MemoryKind::Fact => 4,
        }
    }

    /// Effective importance (stored value or heuristic fallback).
    #[must_use]
    pub fn effective_importance(&self) -> i32 {
        self.importance
            .unwrap_or_else(|| self.heuristic_importance())
            .clamp(1, 10)
    }

    /// Valid-time start of this entry: `valid_from`, falling back to
    /// `created_at` for entries that never carried an explicit start.
    #[must_use]
    pub fn effective_valid_from(&self) -> i64 {
        self.valid_from.unwrap_or(self.created_at)
    }

    /// Utility estimate used by ranking: stored `q_utility` clamped to
    /// `[0, 1]`, or neutral `0.5` when the entry was never scored.
    #[must_use]
    pub fn effective_q_utility(&self) -> f32 {
        self.q_utility.unwrap_or(0.5).clamp(0.0, 1.0)
    }

    /// Bi-temporal visibility at instant `as_of` (unix seconds): the
    /// valid-time interval `[effective_valid_from, valid_until)` must
    /// contain `as_of` *and* the transaction-time interval
    /// `[created_at, expired_at)` must contain it. `None` ends are open.
    /// This is the predicate behind as-of recall; plain `recall` does
    /// not filter by it (current view, unchanged behaviour).
    #[must_use]
    pub fn is_valid_at(&self, as_of: i64) -> bool {
        let valid_ok = self.effective_valid_from() <= as_of
            && self.valid_until.is_none_or(|until| as_of < until);
        let txn_ok = self.created_at <= as_of && self.expired_at.is_none_or(|exp| as_of < exp);
        valid_ok && txn_ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_entry_has_neutral_confidence() {
        let e = MemoryEntry::new(MemoryKind::Lesson, "always run clippy before committing");
        assert_eq!(e.kind, MemoryKind::Lesson);
        assert_eq!(e.confidence, 0.5);
        assert!(e.tags.is_empty());
        assert!(e.embedding.is_none(), "new entries start unembedded");
    }

    #[test]
    fn embedding_round_trips_and_absent_field_defaults_to_none() {
        let mut e = MemoryEntry::new(MemoryKind::Fact, "vector me");
        e.embedding = Some(vec![0.5, -0.25, 1.0]);
        let json = serde_json::to_string(&e).expect("serialize");
        let back: MemoryEntry = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.embedding, Some(vec![0.5, -0.25, 1.0]));

        // Old payloads without the field still parse (serde default).
        let old = r#"{"id":"00000000-0000-0000-0000-000000000001","kind":"fact","text":"old","tags":[],"confidence":0.5,"created_at":1,"last_used_at":1}"#;
        let parsed: MemoryEntry = serde_json::from_str(old).expect("old payload");
        assert!(parsed.embedding.is_none());
        assert!(parsed.valid_from.is_none());
        assert!(parsed.valid_until.is_none());
        assert!(parsed.expired_at.is_none());
        assert!(parsed.source_text.is_none());
        assert!(parsed.state_key.is_none());
        assert!(parsed.q_utility.is_none());
    }

    #[test]
    fn v2_fields_round_trip_and_absent_defaults() {
        let mut e = MemoryEntry::new(MemoryKind::Fact, "budget approved");
        e.valid_from = Some(150);
        e.valid_until = Some(200);
        e.expired_at = Some(300);
        e.source_text = Some("the CFO approved the budget on Tuesday".into());
        e.state_key = Some("project:budget".into());
        e.q_utility = Some(0.75);
        let json = serde_json::to_string(&e).expect("serialize");
        let back: MemoryEntry = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, e);
        assert_eq!(back.effective_valid_from(), 150);
        assert_eq!(back.effective_q_utility(), 0.75);
    }

    #[test]
    fn is_valid_at_checks_both_temporal_axes() {
        let mut e = MemoryEntry::new(MemoryKind::Fact, "quarterly pricing");
        e.created_at = 100;
        e.valid_from = Some(150);
        e.valid_until = Some(200);
        e.expired_at = Some(300);
        assert!(!e.is_valid_at(149), "before valid_from");
        assert!(e.is_valid_at(150), "valid_from is inclusive");
        assert!(e.is_valid_at(199));
        assert!(!e.is_valid_at(200), "valid_until is exclusive");
        assert!(!e.is_valid_at(99), "before creation (transaction axis)");

        // None ends are open; valid_from falls back to created_at.
        let mut open = MemoryEntry::new(MemoryKind::Fact, "open ended");
        open.created_at = 100;
        open.expired_at = Some(180);
        assert_eq!(open.effective_valid_from(), 100);
        assert!(open.is_valid_at(179));
        assert!(!open.is_valid_at(180), "expired_at is exclusive");
        let mut forever = MemoryEntry::new(MemoryKind::Fact, "forever");
        forever.created_at = 100;
        assert!(forever.is_valid_at(9_999_999));
        assert_eq!(
            forever.effective_q_utility(),
            0.5,
            "unscored utility is neutral"
        );
    }
}
