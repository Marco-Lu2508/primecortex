//! Candidate extraction and eval-gated promotion.

use primecortex_types::{Message, Role};
use primecortex_types::{Skill, SkillStatus};

/// Minimum eval score (0.0–1.0) a candidate needs to become Active.
pub const PROMOTION_THRESHOLD: f32 = 0.7;

/// Extract a candidate skill from a finished session transcript.
///
/// Heuristic phase-1 extractor: needs at least one user instruction and one
/// assistant/tool exchange. Later waves replace this with model-assisted
/// distillation scored by the same eval gate.
#[must_use]
pub fn extract_candidate(name: impl Into<String>, transcript: &[Message]) -> Option<Skill> {
    let has_user = transcript.iter().any(|m| m.role == Role::User);
    let has_progress = transcript.iter().any(|m| m.role == Role::Assistant);
    if !has_user || !has_progress {
        return None;
    }
    let first_user = transcript
        .iter()
        .find(|m| m.role == Role::User)?
        .plain_text();
    let instructions = format!(
        "When a similar task appears, start from this proven pattern:\n\n{first_user}\n\nSteps: inspect first, make the smallest correct change, verify with tests/clippy, then report real output."
    );
    Some(Skill::candidate(
        name,
        "Learned from a successful session",
        instructions,
    ))
}

/// Promote `candidate` to Active when `score` clears the threshold and beats
/// the incumbent score (if any). Returns whether promotion happened.
pub fn promote_if_better(candidate: &mut Skill, incumbent: Option<&Skill>, score: f32) -> bool {
    if score < PROMOTION_THRESHOLD {
        return false;
    }
    if let Some(inc) = incumbent {
        if inc.is_usable() {
            if let Some(inc_score) = inc.eval_score {
                if score <= inc_score {
                    return false;
                }
            }
        }
    }
    candidate.status = SkillStatus::Active;
    candidate.eval_score = Some(score);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::ContentPart;

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    #[test]
    fn extraction_needs_user_and_progress() {
        assert!(extract_candidate("x", &[Message::user("do it")]).is_none());
        let s = extract_candidate("x", &[Message::user("do it"), assistant("done")])
            .expect("candidate");
        assert_eq!(s.status, SkillStatus::Candidate);
        assert!(!s.is_usable());
    }

    #[test]
    fn promotion_requires_threshold_and_win() {
        let mut c = Skill::candidate("x", "d", "i");
        assert!(!promote_if_better(&mut c, None, 0.69));
        assert!(promote_if_better(&mut c, None, 0.9));
        assert!(c.is_usable());
    }
}
