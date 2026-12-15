//! Skill-promotion PIPELINE test rig: extract a candidate from a
//! transcript, run it through the deterministic scenario gate, and
//! promote only on a win.
//!
//! Honesty labelling (T9/E15): the "model" here is the fake provider
//! with scripted text that echoes the candidate's own instructions
//! back — a candidate mentioning the expected phrases scores full
//! marks BY CONSTRUCTION. This measures the promote pipeline
//! mechanics (extract -> score -> gate -> register), never skill
//! quality. It is a pipeline test, not an eval; real promotion
//! evidence comes from a recorded `primecortex eval` run consumed
//! via `skills promote --run <id>` (see `crate::recorded`).

use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_provider::fake::FakeProvider;
use primecortex_skills::{
    SkillRegistry, extract_candidate, format::SkillDocument, promote_if_better,
};
use primecortex_tools::ToolRegistry;
use primecortex_types::{Message, Skill};
use std::sync::Arc;

use crate::Scenario;

/// What the promotion pipeline decided, with the evidence attached.
#[derive(Debug, Clone, PartialEq)]
pub struct PromotionOutcome {
    /// Candidate skill name.
    pub skill_name: String,
    /// Mean scenario score the candidate earned (0.0–1.0).
    pub score: f32,
    /// Whether promotion to Active happened.
    pub promoted: bool,
    /// The (possibly promoted) skill after the gate.
    pub skill: Skill,
}

/// Scripted fake that echoes the candidate instructions back: models a
/// worker that follows the skill text. Scenario `must_contain` needles are
/// chosen from the instructions so a faithful candidate scores 1.0.
#[must_use]
pub fn echo_provider(instructions: &str) -> Arc<dyn Provider> {
    Arc::new(FakeProvider::text_only(instructions.to_owned()))
}

/// Run one candidate through `scenarios` with an echo fake and return the
/// mean score. Deterministic: same instructions + scenarios -> same score.
pub async fn score_candidate(candidate: &Skill, scenarios: &[Scenario]) -> f32 {
    crate::run_scenarios(
        echo_provider(&candidate.instructions),
        Arc::new(ToolRegistry::new()),
        AgentConfig::default(),
        "/tmp",
        scenarios,
    )
    .await
    .mean
}

/// Full pipeline: extract a candidate from `transcript`, score it against
/// `scenarios`, promote when it clears the gate (and beats `incumbent`).
/// Returns `None` when no candidate can be extracted.
pub async fn extract_eval_promote(
    name: impl Into<String>,
    transcript: &[Message],
    scenarios: &[Scenario],
    incumbent: Option<&Skill>,
) -> Option<PromotionOutcome> {
    let mut candidate = extract_candidate(name, transcript)?;
    let score = score_candidate(&candidate, scenarios).await;
    let promoted = promote_if_better(&mut candidate, incumbent, score);
    Some(PromotionOutcome {
        skill_name: candidate.name.clone(),
        score,
        promoted,
        skill: candidate,
    })
}

/// Scenarios for the promotion PIPELINE test (not an eval): the final
/// text must carry the proven pattern's key step phrases (which
/// `extract_candidate` embeds). Kind `contract` — the echo provider
/// makes the score a construction, not a measurement.
#[must_use]
pub fn promotion_scenarios() -> Vec<Scenario> {
    vec![Scenario {
        name: "skill-promotion-gate".into(),
        prompt: "Apply the learned pattern to this task.".into(),
        must_contain: vec!["smallest correct change".into(), "verify with tests".into()],
        must_run_tools: Vec::new(),
        min_messages: 2,
        kind: crate::scenario::ScenarioKind::Contract,
    }]
}

/// Register a promoted skill so on-demand selection can find it.
pub fn register_promoted(registry: &mut SkillRegistry, skill: &Skill, when_to_use: Vec<String>) {
    registry.insert(SkillDocument::from_skill(skill, when_to_use));
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::ContentPart;
    use primecortex_types::{Role, SkillStatus};

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    fn good_transcript() -> Vec<Message> {
        vec![
            Message::user("fix the flaky test in the parser suite"),
            assistant("reproduced, narrowed the race, patch applied, tests green"),
        ]
    }

    #[tokio::test]
    async fn candidate_extracts_evals_and_promotes() {
        let outcome = extract_eval_promote(
            "fix-flaky-tests",
            &good_transcript(),
            &promotion_scenarios(),
            None,
        )
        .await
        .expect("candidate");
        assert!(outcome.promoted, "score {} must promote", outcome.score);
        assert_eq!(outcome.score, 1.0);
        assert_eq!(outcome.skill.status, SkillStatus::Active);
        assert!(outcome.skill.is_usable());

        let mut reg = SkillRegistry::new();
        register_promoted(&mut reg, &outcome.skill, vec!["flaky test".into()]);
        let picked = reg
            .best_for("the flaky test failed again")
            .expect("selected");
        assert_eq!(picked.name, "fix-flaky-tests");
    }

    #[tokio::test]
    async fn weak_candidate_is_rejected_by_gate() {
        // Empty must_contain hits: echo fake answers without the phrases.
        let scenarios = vec![Scenario {
            name: "impossible".into(),
            prompt: "hi".into(),
            must_contain: vec!["phrase that never appears anywhere".into()],
            must_run_tools: Vec::new(),
            min_messages: 2,
            kind: crate::scenario::ScenarioKind::Contract,
        }];
        let outcome = extract_eval_promote("weak-skill", &good_transcript(), &scenarios, None)
            .await
            .expect("candidate");
        assert!(
            !outcome.promoted,
            "score {} must not promote",
            outcome.score
        );
        assert_eq!(outcome.skill.status, SkillStatus::Candidate);
        assert!(!outcome.skill.is_usable());
    }

    #[tokio::test]
    async fn incumbent_blocks_weaker_candidate() {
        let mut incumbent = Skill::candidate("fix-flaky-tests", "old", "old instructions");
        incumbent.status = SkillStatus::Active;
        incumbent.eval_score = Some(0.99);
        // Candidate echoes its own instructions -> gate score is 1.0 by
        // construction, so use an incumbent-scored scenario that caps the
        // candidate below 0.99: one needle matches, one does not.
        let scenarios = vec![Scenario {
            name: "partial".into(),
            prompt: "hi".into(),
            must_contain: vec![
                "smallest correct change".into(),
                "phrase that never appears anywhere".into(),
            ],
            must_run_tools: Vec::new(),
            min_messages: 2,
            kind: crate::scenario::ScenarioKind::Contract,
        }];
        let outcome = extract_eval_promote(
            "fix-flaky-tests",
            &good_transcript(),
            &scenarios,
            Some(&incumbent),
        )
        .await
        .expect("candidate");
        assert!(
            !outcome.promoted,
            "score {} must lose to incumbent 0.99",
            outcome.score
        );
    }

    #[tokio::test]
    async fn no_candidate_without_exchange() {
        let outcome = extract_eval_promote(
            "x",
            &[Message::user("lonely prompt")],
            &promotion_scenarios(),
            None,
        )
        .await;
        assert!(outcome.is_none());
    }
}
