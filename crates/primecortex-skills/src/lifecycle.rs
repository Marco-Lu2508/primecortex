//! Candidate extraction and eval-gated promotion.

use primecortex_types::{Message, Role};
use primecortex_types::{Skill, SkillStatus};
use std::sync::Arc;

/// Minimum eval score (0.0–1.0) a candidate needs to become Active.
pub const PROMOTION_THRESHOLD: f32 = 0.7;

/// Extract a candidate skill from a finished session transcript.
///
/// Summarizes the task request, deduplicated tool-call sequence, and final
/// assistant outcome into a reusable workflow candidate (still gated by the
/// same eval threshold before becoming Active).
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
    let mut tools_used: Vec<String> = Vec::new();
    for msg in transcript {
        for part in &msg.content {
            if let primecortex_types::ContentPart::ToolCall { name, .. } = part
                && !tools_used.iter().any(|t| t == name)
            {
                tools_used.push(name.clone());
            }
        }
    }
    let last_assistant = transcript
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(|m| m.plain_text())
        .unwrap_or_default();
    let tool_line = if tools_used.is_empty() {
        "none recorded".to_owned()
    } else {
        tools_used.join(" -> ")
    };
    let outcome_excerpt: String = last_assistant.chars().take(400).collect();
    let instructions = format!(
        "When a similar task appears, follow this proven workflow:\n\nTask pattern:\n{first_user}\n\nTool sequence:\n{tool_line}\n\nVerified outcome pattern:\n{outcome_excerpt}\n\nSteps: inspect first, apply the smallest correct change, verify with real checks/tests, then report measured output."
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
    // Finite range gate first: `NaN` comparisons are always false
    // (`NaN < threshold` and `NaN <= incumbent` both miss), so an
    // unchecked NaN/inf/out-of-range score would sail through both
    // the threshold and the incumbent win. Reject before anything.
    if !crate::format::is_valid_eval_score(score) {
        return false;
    }
    if score < PROMOTION_THRESHOLD {
        return false;
    }
    if let Some(inc) = incumbent
        && inc.is_usable()
        && let Some(inc_score) = inc.eval_score
        && crate::format::is_valid_eval_score(inc_score)
        && score <= inc_score
    {
        return false;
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

    #[test]
    fn promotion_rejects_nan_inf_and_out_of_range_scores() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 999.0, -1.0, 1.5] {
            let mut c = Skill::candidate("x", "d", "i");
            assert!(
                !promote_if_better(&mut c, None, bad),
                "score {bad} must never promote"
            );
            assert_eq!(c.status, SkillStatus::Candidate, "score {bad} untouched");
            assert_eq!(c.eval_score, None, "score {bad} must not be recorded");
            // …and must not beat a real incumbent either.
            let mut inc = Skill::candidate("x", "d", "i");
            inc.status = SkillStatus::Active;
            inc.eval_score = Some(0.8);
            let mut c2 = Skill::candidate("x", "d", "i");
            assert!(!promote_if_better(&mut c2, Some(&inc), bad));
        }
        // Boundary values are valid scores (1.0 promotes, 0.0 is a
        // valid-but-below-threshold score).
        let mut c = Skill::candidate("x", "d", "i");
        assert!(promote_if_better(&mut c, None, 1.0));
        assert!(crate::format::is_valid_eval_score(0.0));
    }
}

// ---------------------------------------------------------------------------
// Model-assisted distillation (optional stage over the heuristic)
// ---------------------------------------------------------------------------

/// Distill a skill candidate from a transcript, optionally asking a
/// provider to summarise the transcript into a draft first.
///
/// - `provider = Some(p)`: the transcript is rendered as text and sent
///   to `p` with a distillation system prompt; the reply becomes the
///   candidate instructions (trimmed, capped). An empty/failed reply
///   falls back to the heuristic extractor — distillation never makes
///   extraction *worse* than before, and never panics.
/// - `provider = None`: exactly [`extract_candidate`] (heuristic).
///
/// The returned skill is always a `Candidate`; promotion still needs
/// the eval gate ([`promote_if_better`], ≥ 0.7 and a win over the
/// incumbent). `scope` (per-project scoping) is stamped onto the
/// candidate when given (`"*"` = global, a directory = that project).
pub async fn extract_candidate_model_assisted(
    name: impl Into<String>,
    transcript: &[Message],
    provider: Option<&Arc<dyn primecortex_provider::Provider>>,
    scope: Option<String>,
) -> Option<Skill> {
    let name = name.into();
    let Some(provider) = provider else {
        let mut skill = extract_candidate(name, transcript)?;
        apply_scope(&mut skill, scope);
        return Some(skill);
    };
    let has_user = transcript.iter().any(|m| m.role == Role::User);
    let has_progress = transcript.iter().any(|m| m.role == Role::Assistant);
    if !has_user || !has_progress {
        return None;
    }
    let transcript_text = render_transcript(transcript);
    let req = primecortex_provider::CompletionRequest {
        system: "You distill reusable procedures into skill drafts. \
                 Summarize the proven pattern from the transcript as \
                 numbered steps in imperative form. Output only the \
                 draft instructions, no preamble."
            .to_owned(),
        messages: vec![primecortex_types::Message::user(format!(
            "Transcript:\n{transcript_text}"
        ))],
        tools: Vec::new(),
        reasoning_effort: String::new(),
        max_tokens: Some(primecortex_provider::side_call_budget()),
        response_format: None,
    };
    let distilled = primecortex_provider::run_side_call(provider, req, "skill-distill")
        .await
        .text;
    let trimmed = distilled.trim();
    let mut skill = if trimmed.is_empty() {
        extract_candidate(name, transcript)?
    } else {
        let capped: String = trimmed.chars().take(8000).collect();
        Skill::candidate(name, "Distilled from a successful session", capped)
    };
    apply_scope(&mut skill, scope);
    Some(skill)
}

fn apply_scope(skill: &mut Skill, scope: Option<String>) {
    // Invalid scopes (`/`, `..` segments, relative paths, control
    // characters) are dropped fail-closed instead of stamped — an
    // unchecked scope would otherwise leak or never apply (see
    // `format::validate_scope`).
    if let Some(scope) = scope.filter(|s| !s.is_empty())
        && crate::format::validate_scope(&scope).is_ok()
    {
        skill.scope = Some(scope);
    }
}

fn render_transcript(transcript: &[Message]) -> String {
    let mut out = String::new();
    for message in transcript {
        let role = match message.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
            Role::Tool => "tool",
        };
        out.push_str(&format!("[{role}] {}\n", message.plain_text()));
    }
    out
}

#[cfg(test)]
mod distill_tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_types::ContentPart;

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    #[tokio::test]
    async fn model_distillation_uses_provider_text() {
        let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(FakeProvider::text_only(
            "1. reproduce the flaky test\n2. fix the race",
        ));
        let transcript = vec![
            Message::user("fix the flaky parser test"),
            assistant("reproduced and fixed"),
        ];
        let skill = extract_candidate_model_assisted(
            "fix-flaky",
            &transcript,
            Some(&provider),
            Some("/work/proj".to_owned()),
        )
        .await
        .expect("candidate");
        assert!(
            skill.instructions.contains("reproduce the flaky test"),
            "{}",
            skill.instructions
        );
        assert_eq!(skill.scope.as_deref(), Some("/work/proj"));
        assert_eq!(skill.status, SkillStatus::Candidate);
        assert!(!skill.is_usable(), "distillation never promotes by itself");
    }

    #[tokio::test]
    async fn distillation_without_provider_falls_back_to_heuristic() {
        let transcript = vec![Message::user("do the thing"), assistant("done")];
        let skill = extract_candidate_model_assisted("h", &transcript, None, None)
            .await
            .expect("candidate");
        assert!(skill.instructions.contains("smallest correct change"));
        assert_eq!(skill.scope, None);
    }
}
