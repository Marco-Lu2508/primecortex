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
    }
}
