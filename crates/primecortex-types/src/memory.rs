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
}

impl MemoryEntry {
    /// A new entry with neutral confidence.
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
        }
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
    }
}
