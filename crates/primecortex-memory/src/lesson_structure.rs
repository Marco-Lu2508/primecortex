//! Structured lesson parts (T44): the optional
//! `situation`/`action`/`why` decomposition of
//! [`Lesson`](crate::lessons::Lesson) and its evidence pointer, the
//! compact renderer, the `"When …:"` prefix parser agent-written
//! lessons go through, and the write-time generalisation that turns
//! task parameters into role slots. Pure functions — no store access
//! except the recurrence scan the contrast gate needs.
//!
//! Reconstruction rule (checked by tests): for a structured lesson,
//! `rendered_text()` equals `text` when both were built together.
//! A legacy lesson (empty structure) renders its stored `text`
//! verbatim, so pre-change rows serve exactly as before.

use serde::{Deserialize, Serialize};

/// Steering pointer from a lesson to the episode that produced it
/// (WikiTrace-style evidence link): the agent can re-derive the
/// claim from the cited slice instead of following it blindly.
/// `first_step`/`last_step` are indices into the turn's tool-call
/// sequence (calls that carried a result), 0-based relative to the
/// turn slice; `turn` counts episodes in the session, starting at 1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonEvidence {
    /// Session that produced the lesson.
    pub session_id: String,
    /// Episode ordinal within the session (1-based).
    pub turn: i64,
    /// Index of the first evidence step in the turn slice.
    pub first_step: i64,
    /// Index of the last evidence step in the turn slice.
    pub last_step: i64,
}

/// Contrast evidence kinds that make an *auto-detected* lesson
/// injectable (`probation`, T44 item 3). Stored as a serde-default
/// string list (empty = no contrast yet = `candidate`). Agent-written
/// and verified lessons carry no gate and leave this empty.
pub const CONTRAST_IN_TURN_RECOVERY: &str = "in_turn_recovery";
/// The trajectory took the shortcut path and the turn was costly
/// (steps above the scope p50) — the exploration itself is contrast.
pub const CONTRAST_COSTLY_SHORTCUT: &str = "costly_shortcut";
/// The same normalised lesson was proposed by ≥2 sessions in the
/// same scope.
pub const CONTRAST_RECURRENCE: &str = "recurrence";
/// External feedback verdict (T53): the caller graded the
/// session failed (or flagged reflection), which is contrast
/// evidence for a reflection-distilled lesson.
pub const CONTRAST_EXTERNAL_FAILURE: &str = "external_failure";

/// Structured parts of one lesson, held beside the canonical
/// `text` (see module docs): `text` is always the full rendered
/// lesson, so every existing reader keeps working unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonStructure {
    /// When the lesson applies (generalised), e.g. "`./tool` fails
    /// (non-zero exit)".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub situation: String,
    /// What to do, e.g. "retry it with `./tool --format=json`".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    /// One-line evidence summary, e.g. "failed then succeeded
    /// in-turn; turn took 13 steps (p50 8)".
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    /// Trajectory pointer into the producing episode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<LessonEvidence>,
    /// Contrast evidence kinds (see `CONTRAST_*`); empty for
    /// agent-written/verified lessons and for `candidate` lessons.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contrast: Vec<String>,
}

impl LessonStructure {
    /// True when every part is empty (a legacy/unstructured row).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.situation.is_empty()
            && self.action.is_empty()
            && self.why.is_empty()
            && self.evidence.is_none()
            && self.contrast.is_empty()
    }

    /// Whether this lesson carries any contrast evidence kind
    /// (agent-written lessons leave the list empty by design).
    #[must_use]
    pub fn has_contrast(&self) -> bool {
        !self.contrast.is_empty()
    }

    /// Record a contrast kind (idempotent; ignores empties).
    pub fn add_contrast(&mut self, kind: &str) {
        if !kind.is_empty() && !self.contrast.iter().any(|k| k == kind) {
            self.contrast.push(kind.to_owned());
        }
    }
}

/// Compact rendering of a structured lesson:
/// `When <situation>: <action> (<why>)`, each part dropped when
/// empty (no dangling colon/parenthesis). Falls back to the stored
/// text when no structure is present.
#[must_use]
pub fn render_structured(structure: &LessonStructure, fallback_text: &str) -> String {
    if structure.is_empty() {
        return fallback_text.to_owned();
    }
    let mut out = String::new();
    if !structure.situation.is_empty() {
        out.push_str("When ");
        out.push_str(structure.situation.trim());
        out.push_str(": ");
    }
    out.push_str(structure.action.trim());
    if !structure.why.is_empty() {
        out.push_str(" (");
        out.push_str(structure.why.trim());
        out.push(')');
    }
    out.trim().to_owned()
}

/// Split an agent-written `"When …: …"` text into situation/action
/// (T44 item 1). Agent sentences are long and carry `;`-clauses
/// and `(detail)` parentheticals, so the split is *syntactic*,
/// not terminator-based: the situation is the text up to the
/// first comma, and the action is the text after the first
/// `", "` — but only when the remainder holds ONE sentence
/// (exactly one final `.`/`!`/`?` and no `;`). Anything else
/// (multi-sentence agent prose, no comma) leaves the structure
/// empty; the lesson keeps its free text verbatim.
#[must_use]
pub fn parse_when_prefix(text: &str) -> LessonStructure {
    let mut structure = LessonStructure::default();
    let Some(rest) = text.trim_start().strip_prefix("When ") else {
        return structure;
    };
    let Some(comma) = rest.find(", ") else {
        return structure;
    };
    // SAFETY-UTF8: `comma` is the byte index of ", " in `rest` per
    // `find` on the same string; `+2` crosses the two ASCII bytes.
    #[allow(clippy::string_slice)]
    let situation = rest[..comma].trim();
    // SAFETY-UTF8: as above.
    #[allow(clippy::string_slice)]
    let action = rest[comma + 2..].trim();
    if situation.is_empty()
        || action.is_empty()
        || situation.len() > 120
        || situation.contains(['.', '!', '?', ';', '(', '='])
        || action.contains(';')
        || action.matches(['.', '!', '?']).count() != 1
        || !action.ends_with(['.', '!', '?'])
    {
        return structure;
    }
    structure.situation = situation.to_owned();
    structure.action = action.trim_end_matches(['.', '!', '?']).to_owned();
    structure
}
