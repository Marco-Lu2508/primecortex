//! Skill files, registry and eval-gated lifecycle.
//!
//! - [`format`]: the SKILL.md on-disk format (front-matter + body).
//! - [`registry`]: directory loading and keyword-based on-demand selection
//!   (active skills only).
//! - [`lifecycle`]: candidate extraction from runs + promotion gate
//!   (score >= threshold and a win over the incumbent active skill).
//! - [`audit`]: heuristic prose-malware scan of skill bodies and
//!   context files (deterministic patterns, no AV verdict).

pub mod audit;
pub mod format;
pub mod lifecycle;
pub mod registry;

pub use audit::{
    AUDIT_CONTEXT_FILES, AuditFinding, AuditSeverity, audit_document, audit_skill_file,
    audit_skill_text, audit_text, audit_text_file, has_high,
};

pub use format::{
    SkillDocument, is_trusted_promotion, is_valid_eval_score, parse as parse_skill_md,
    render as render_skill_md, validate_scope, validate_skill_name,
};
pub use lifecycle::{
    PROMOTION_THRESHOLD, extract_candidate, extract_candidate_model_assisted, promote_if_better,
};
pub use registry::{
    SKILL_SUBFILE_DIRS, SkillLayer, SkillRegistry, TURN_SKILLS_FULL_TEXT_THRESHOLD,
    TURN_SKILLS_MAX_CHARS, cosine_similarity, keyword_score, render_turn_skills,
    scan_skill_for_secrets, skill_applies_to,
};

/// Panic-proof cover for the audited slice sites in this crate:
/// secret-shape scanning and audit must not split multi-byte text.
#[cfg(test)]
mod utf8_smoke_tests {
    use crate::audit::audit_text;
    use crate::format::validate_skill_name;
    use crate::registry::scan_skill_for_secrets;

    #[test]
    fn audited_sites_survive_multibyte_text() {
        let text = "ä♣😀 http://1.2.3.4/x bearer ä♣😀 token password = ä♣😀すぎ 中";
        let _ = scan_skill_for_secrets(text);
        let _ = audit_text("SKILL.md", text);
        assert!(validate_skill_name("Com1").is_err());
        assert!(validate_skill_name("ä♣😀").is_err());
        assert!(validate_skill_name("fine-name").is_ok());
    }
}
