//! Agent tests: refine.

use crate::Guardrails;
use crate::hooks::HookPipeline;
use async_trait::async_trait;
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtins::ReadFileTool;
use std::sync::Mutex;

use super::super::*;

use super::super::{
    dynamic_context::*, guards::*, learning::*, lessons::inject::*, lessons::signatures::*,
    lessons::subtraj::*, outcome::*,
};
use super::common::*;

/// Scripted provider for Self-Refine tests: answers by call
/// index — initial answer, then alternating feedback/refined
/// replies from the script. Deterministic, no network.
pub(super) struct ScriptedProvider {
    pub(super) replies: Vec<String>,
    pub(super) next: std::sync::atomic::AtomicUsize,
}

impl ScriptedProvider {
    fn new(replies: Vec<&str>) -> Self {
        Self {
            replies: replies.into_iter().map(ToOwned::to_owned).collect(),
            next: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn slug(&self) -> &str {
        "scripted"
    }
    fn default_model(&self) -> &str {
        "scripted-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let idx = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let text = self.replies.get(idx).cloned().unwrap_or_default();
        let mut events = Vec::new();
        if !text.is_empty() {
            events.push(Ok(ProviderEvent::TextDelta(text)));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) struct RefineRecorder {
    pub(super) feedback: std::sync::Mutex<Vec<(usize, String, bool)>>,
}

impl TurnObserver for RefineRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
    fn on_self_refine_feedback(&self, round: usize, feedback: &str, continue_: bool) {
        self.feedback
            .lock()
            .expect("recorder lock")
            .push((round, feedback.to_owned(), continue_));
    }
}

#[tokio::test]
async fn self_refine_feedback_drives_visible_second_iteration() {
    // Call 1: initial answer. Call 2: feedback WITHOUT the stop
    // marker (=> continue). Call 3: refined answer. Call 4:
    // feedback WITH the stop marker (=> final).
    let provider = ScriptedProvider::new(vec![
        "draft answer",
        "feedback: too vague, add the missing detail",
        "refined answer with the missing detail",
        "feedback: solid now. no further changes needed",
    ]);
    let recorder = Arc::new(RefineRecorder {
        feedback: std::sync::Mutex::new(Vec::new()),
    });
    let cfg = AgentConfig {
        self_refine_rounds: 3,
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(provider), registry(), cfg).with_observer(recorder.clone());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-refine".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "refined answer with the missing detail");
    assert_eq!(out.self_refine_rounds, 1, "exactly one refine round ran");
    assert!(out.finished_cleanly);
    let seen = recorder.feedback.lock().expect("lock").clone();
    assert_eq!(seen.len(), 2, "two feedback rounds observed: {seen:?}");
    assert_eq!(seen[0].0, 1);
    assert!(seen[0].2, "first feedback must continue the loop");
    assert_eq!(seen[1].0, 2);
    assert!(!seen[1].2, "stop marker must end the loop");
    // History keeps the whole loop visible and resumable.
    let joined = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("draft answer"), "{joined}");
    assert!(joined.contains("feedback: too vague"), "{joined}");
    assert!(
        joined.contains("refined answer with the missing detail"),
        "{joined}"
    );
}

#[tokio::test]
async fn self_refine_disabled_by_default_and_stop_marker_ends_immediately() {
    // Default config: zero refine rounds even with a script.
    let provider = ScriptedProvider::new(vec!["only answer"]);
    let agent = Agent::new(Arc::new(provider), registry(), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-norefine".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "only answer");
    assert_eq!(out.self_refine_rounds, 0);
    assert_eq!(history.len(), 2);

    // Enabled but first feedback is final: one feedback call, no
    // refine round, answer unchanged.
    let provider =
        ScriptedProvider::new(vec!["answer v1", "looks good. no further changes needed"]);
    let cfg = AgentConfig {
        self_refine_rounds: 2,
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(provider), registry(), cfg);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "answer v1");
    assert_eq!(out.self_refine_rounds, 0);
}

#[test]
fn self_refine_continue_verdict_parsing() {
    assert!(self_refine_continues("needs more detail"));
    assert!(!self_refine_continues("done. No Further Changes Needed."));
    assert!(!self_refine_continues("final: no further changes needed"));
    assert!(self_refine_continues(""));
}

// --- profile extraction wiring (fake providers only, no network) ---
