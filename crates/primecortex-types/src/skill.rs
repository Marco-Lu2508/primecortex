//! Skill types: reusable, eval-gated procedures the agent learns.

use serde::{Deserialize, Serialize};

/// Lifecycle of a skill: learned candidates must earn promotion by eval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillStatus {
    /// Extracted from a run, not yet evaluated.
    Candidate,
    /// Passed its eval suite; may be loaded into sessions.
    Active,
    /// Retired after regressions or superseded.
    Archived,
}

/// One reusable skill (procedure + instruction).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    /// Stable slug, e.g. `dirigent-ui-polish`.
    pub name: String,
    /// When the skill should be used.
    pub description: String,
    /// The procedure/instructions injected into the session.
    pub instructions: String,
    /// Lifecycle status.
    pub status: SkillStatus,
    /// Eval score from the last promotion run (0.0–1.0), when known.
    #[serde(default)]
    pub eval_score: Option<f32>,
}

impl Skill {
    /// A freshly extracted candidate skill.
    #[must_use]
    pub fn candidate(
        name: impl Into<String>,
        description: impl Into<String>,
        instructions: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            instructions: instructions.into(),
            status: SkillStatus::Candidate,
            eval_score: None,
        }
    }

    /// Whether this skill may be loaded into a live session.
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        matches!(self.status, SkillStatus::Active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_are_not_usable_until_promoted() {
        let s = Skill::candidate("x", "does x", "do x carefully");
        assert!(!s.is_usable());
        let mut active = s;
        active.status = SkillStatus::Active;
        assert!(active.is_usable());
    }
}
