//! Skill files, registry and eval-gated lifecycle.
//!
//! - [`format`]: the SKILL.md on-disk format (front-matter + body).
//! - [`registry`]: directory loading and keyword-based on-demand selection
//!   (active skills only).
//! - [`lifecycle`]: candidate extraction from runs + promotion gate
//!   (score >= threshold and a win over the incumbent active skill).

pub mod format;
pub mod lifecycle;
pub mod registry;

pub use format::{SkillDocument, parse as parse_skill_md, render as render_skill_md};
pub use lifecycle::{
    PROMOTION_THRESHOLD, extract_candidate, extract_candidate_model_assisted, promote_if_better,
};
pub use registry::{
    SkillRegistry, TURN_SKILLS_FULL_TEXT_THRESHOLD, TURN_SKILLS_MAX_CHARS, cosine_similarity,
    keyword_score, render_turn_skills, skill_applies_to,
};
