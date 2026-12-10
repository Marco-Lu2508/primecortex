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
    /// Voyager-style composition: base-skill names this skill is
    /// built from (front-matter `composition: a, b`). Empty = a base
    /// skill. Composed skills inject ALL base instructions at turn
    /// start (see `primecortex_skills::expand_composition`); the
    /// 0.7 eval gate + incumbent win applies to compositions too.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub composition: Vec<String>,
    /// Per-project scoping: `Some("*")` (or `None`, legacy) means the
    /// skill applies in every project; `Some("<dir>")` restricts it to
    /// that project directory (matched against the session cwd, see
    /// `primecortex_skills::skill_applies_to`). `None` = global.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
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
            composition: Vec::new(),
            scope: None,
            eval_score: None,
        }
    }

    /// Whether this skill may be loaded into a live session.
    #[must_use]
    pub const fn is_usable(&self) -> bool {
        matches!(self.status, SkillStatus::Active)
    }

    /// Whether this skill is project-scoped (a non-`*` scope is set).
    #[must_use]
    pub fn is_project_scoped(&self) -> bool {
        self.scope.as_deref().is_some_and(|s| s != "*")
    }

    /// Whether this skill applies in project directory `cwd`: global
    /// skills (`None`/`"*"`/empty scope) apply everywhere; a scoped
    /// skill applies when `cwd` equals its scope or sits inside it
    /// (path-prefix on components, case-sensitive as on Linux).
    #[must_use]
    pub fn applies_to(&self, cwd: &str) -> bool {
        match self.scope.as_deref() {
            None | Some("*") | Some("") => true,
            Some(scope) => {
                let scope = scope.trim_end_matches('/');
                if scope.is_empty() {
                    return true;
                }
                cwd == scope
                    || cwd
                        .strip_prefix(scope)
                        .is_some_and(|rest| rest.starts_with('/'))
            }
        }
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
