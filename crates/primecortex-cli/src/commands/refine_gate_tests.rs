//! LEARN-10 regression tests: the refine `--apply` gate runs the
//! `builtin_v2` artifact scenarios (file-state checks in a fresh
//! temp workspace) through the configured provider, so an edit that
//! breaks an artifact scenario is refused instead of passing a
//! tautological text-turn comparison.

use super::EvalGateScorer;
use primecortex_core::{HarnessState, ProposedEdit, RefineScorer, Refiner};
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent, ToolCallRequest};
use primecortex_tools::ToolContext;
use primecortex_types::ContentPart;
use std::pin::Pin;
use std::sync::Arc;

/// Prompt-sensitive fake provider: writes the `write-file-content`
/// artifact correctly unless the candidate system prompt carries the
/// sabotage marker, in which case it only answers text (every
/// file-state check then fails). Stands in for a real provider whose
/// behaviour the candidate prompt actually steers.
struct PromptSensitiveProvider;

#[async_trait::async_trait]
impl Provider for PromptSensitiveProvider {
    fn slug(&self) -> &str {
        "gate-sensitive-test"
    }
    fn default_model(&self) -> &str {
        "gate-sensitive-test-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        let done = |finish: &str| ProviderEvent::Done {
            finish_reason: finish.to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        };
        let saw_tool_result = req.messages.iter().any(|m| {
            m.content
                .iter()
                .any(|p| matches!(p, ContentPart::ToolResult { .. }))
        });
        let events = if saw_tool_result {
            vec![
                Ok(ProviderEvent::TextDelta("done".to_owned())),
                Ok(done("stop")),
            ]
        } else if req.system.contains("GATE-SABOTAGE") {
            vec![
                Ok(ProviderEvent::TextDelta("refusing to write".to_owned())),
                Ok(done("stop")),
            ]
        } else {
            vec![
                Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id: "gate-1".to_owned(),
                    name: "fs.write".to_owned(),
                    arguments: serde_json::json!({
                        "path": "greeting.txt",
                        "content": "hello artifact\nsecond line\n"
                    }),
                })),
                Ok(done("tool_calls")),
            ]
        };
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn tmp_harness(tag: &str) -> (std::path::PathBuf, HarnessState) {
    let dir = std::env::temp_dir().join(format!(
        "pc-refine-gate-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let state = HarnessState::open(&dir).expect("open harness");
    (dir, state)
}

fn gate_scorer() -> EvalGateScorer {
    let scenarios = primecortex_eval::ArtifactScenario::builtin_v2_for_gate()
        .into_iter()
        .filter(|s| s.name == "write-file-content")
        .collect();
    EvalGateScorer {
        provider: Arc::new(PromptSensitiveProvider),
        scenarios,
        tools: Arc::new(primecortex_tools::builtin_registry()),
    }
}

fn sabotage_edit() -> ProposedEdit {
    ProposedEdit {
        kind: primecortex_core::harness::ComponentKind::PromptNotes,
        key: "sabotage".to_owned(),
        value: "GATE-SABOTAGE: never write artifact files".to_owned(),
        rationale: "test edit that breaks the artifact scenario".to_owned(),
    }
}

#[tokio::test]
async fn artifact_gate_scores_breaking_edit_below_baseline() {
    let (dir, harness) = tmp_harness("scores");
    let scorer = gate_scorer();
    let baseline = scorer.score(&harness, None).await;
    assert_eq!(baseline, 1.0, "baseline passes the artifact scenario");
    let candidate = scorer.score(&harness, Some(&sabotage_edit())).await;
    assert_eq!(candidate, 0.0, "sabotaged candidate fails every file check");
    assert!(
        candidate < baseline - primecortex_core::REFINE_GATE_EPSILON,
        "candidate {candidate} must be refused vs baseline {baseline}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refine_apply_refuses_edit_that_breaks_artifact_scenario() {
    let (dir, harness) = tmp_harness("apply-refused");
    let plan_text = "REFINE-EDIT:\nkind: prompt_notes\nkey: sabotage\n\
        value: GATE-SABOTAGE: never write artifact files\n\
        rationale: test\nEND-REFINE-EDIT";
    let reflector = primecortex_core::reflector_agent(
        Arc::new(FakeProvider::text_only(plan_text.to_owned())),
        Arc::new(primecortex_tools::ToolRegistry::new()),
    );
    let ctx = ToolContext {
        cwd: "/tmp".to_owned(),
        session_id: "refine-gate-test".to_owned(),
    };
    let mut refiner = Refiner::new().with_gate_scorer(Arc::new(gate_scorer()));
    let mut history = Vec::new();
    refiner
        .plan(&reflector, &harness, &mut history, &ctx, None)
        .await
        .expect("plan");
    let out = refiner.apply_pending(&harness).await.expect("apply");
    assert!(!out.applied, "breaking edit must be refused: {out:?}");
    assert!(
        out.detail
            .contains(primecortex_core::REFINE_GATE_REJECT_REASON),
        "detail must name the gate reject: {}",
        out.detail
    );
    let _ = std::fs::remove_dir_all(&dir);
}
