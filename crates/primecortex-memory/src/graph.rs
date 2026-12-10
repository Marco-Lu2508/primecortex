//! Knowledge-graph edges: `supports|contradicts|supersedes|derived_from|extends`.
//!
//! Edges live in their own table so graph traversal stays cheap SQL instead
//! of a second store. The relation vocabulary is fixed on purpose (Blueprint
//! §2.5): free-form relations would fragment the graph before it exists.

use serde::{Deserialize, Serialize};

/// One directed, weighted edge between two memory entries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Relation {
    /// Source entry id.
    pub entry_id: String,
    /// Relation kind.
    pub relation: RelationKind,
    /// Target entry id.
    pub target_id: String,
    /// Edge weight (typically 0.0–1.0; stored as given, clamped by callers).
    pub weight: f32,
}

/// Relation vocabulary for the memory graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    /// Source supports target.
    Supports,
    /// Source contradicts target.
    Contradicts,
    /// Source supersedes (replaces) target.
    Supersedes,
    /// Source was derived from target.
    DerivedFrom,
    /// Source extends (refines/elaborates) target without replacing it.
    Extends,
}

impl RelationKind {
    /// Stable SQL/serde string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Supports => "supports",
            Self::Contradicts => "contradicts",
            Self::Supersedes => "supersedes",
            Self::DerivedFrom => "derived_from",
            Self::Extends => "extends",
        }
    }

    /// Parse a stored relation string; unknown values map to `Supports`
    /// (legacy rows must not crash the store).
    #[must_use]
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "contradicts" => Self::Contradicts,
            "supersedes" => Self::Supersedes,
            "derived_from" => Self::DerivedFrom,
            "extends" => Self::Extends,
            _ => Self::Supports,
        }
    }

    /// All relation kinds (used by tests/diagnostics).
    #[must_use]
    pub const fn all() -> [Self; 5] {
        [
            Self::Supports,
            Self::Contradicts,
            Self::Supersedes,
            Self::DerivedFrom,
            Self::Extends,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relation_kinds_round_trip() {
        for kind in RelationKind::all() {
            assert_eq!(RelationKind::from_str_lossy(kind.as_str()), kind);
        }
        assert_eq!(
            RelationKind::from_str_lossy("nonsense"),
            RelationKind::Supports
        );
        // Extends is a first-class kind ("extends" -> Extends), unknown
        // strings keep falling back to Supports.
        assert_eq!(RelationKind::Extends.as_str(), "extends");
        assert_eq!(
            RelationKind::from_str_lossy("extends"),
            RelationKind::Extends
        );
    }
}
