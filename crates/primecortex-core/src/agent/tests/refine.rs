//! Agent tests: refine.

use async_trait::async_trait;

use primecortex_tools::ToolContext;

use super::super::*;

use super::common::*;

/// Scripted provider for Self-Refine tests: answers by call
/// index — initial answer, then alternating feedback/refined
/// replies from the script. Deterministic, no network.
pub(super) struct ScriptedProvider {
    pub(super) replies: Vec<String>,
    pub(super) next: std::sync::atomic::AtomicUsize,
    /// Every request's system prompt, in call order (item-5 test).
    pub(super) systems: std::sync::Mutex<Vec<String>>,
}

impl ScriptedProvider {
    fn new(replies: Vec<&str>) -> Self {
        Self {
            replies: replies.into_iter().map(ToOwned::to_owned).collect(),
            next: std::sync::atomic::AtomicUsize::new(0),
            systems: std::sync::Mutex::new(Vec::new()),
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
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        if let Ok(mut g) = self.systems.lock() {
            g.push(req.system.clone());
        }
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
    // Item 5: every sub-call's usage counts (4 calls x 2 tokens).
    assert_eq!(out.usage.total(), 8, "refine sub-calls must count usage");
    let seen = recorder.feedback.lock().expect("lock").clone();
    assert_eq!(seen.len(), 2, "two feedback rounds observed: {seen:?}");
    assert_eq!(seen[0].0, 1);
    assert!(seen[0].2, "first feedback must continue the loop");
    assert_eq!(seen[1].0, 2);
    assert!(!seen[1].2, "stop marker must end the loop");
    // Item 5: only the final refined answer is persisted — the
    // feedback exchange (and the replaced draft) never enter the
    // durable history.
    let joined = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("refined answer with the missing detail"),
        "{joined}"
    );
    assert!(
        !joined.contains("feedback: too vague"),
        "feedback must not be persisted: {joined}"
    );
    assert!(
        !joined.contains("feedback: solid now"),
        "feedback must not be persisted: {joined}"
    );
    assert!(
        !joined.contains("draft answer"),
        "the draft is replaced by the final answer: {joined}"
    );
    assert_eq!(history.len(), 2, "user + final answer only: {joined}");
}

#[tokio::test]
async fn self_refine_uses_the_effective_system_prompt_on_every_sub_call() {
    // SOUL.md in the cwd joins the effective system prompt; refine
    // sub-calls must see that same prompt, not the raw cfg.system.
    let ws = temp_dir("refine-system");
    std::fs::write(ws.join("SOUL.md"), "SOUL-MARKER identity").expect("soul");
    let provider = ScriptedProvider::new(vec![
        "draft",
        "needs work",
        "refined",
        "final. no further changes needed",
    ]);
    let provider_arc = Arc::new(provider);
    let cfg = AgentConfig {
        system: "BASE-SYSTEM-MARKER".to_owned(),
        self_refine_rounds: 2,
        ..AgentConfig::default()
    };
    let agent = Agent::new(provider_arc.clone(), registry(), cfg);
    let ctx = ToolContext {
        cwd: ws.to_string_lossy().into_owned(),
        session_id: "s-refine-sys".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "refined");
    let seen = provider_arc.systems.lock().expect("systems").clone();
    assert_eq!(
        seen.len(),
        4,
        "main + feedback + refine + feedback: {seen:?}"
    );
    for system in &seen {
        assert!(
            system.contains("BASE-SYSTEM-MARKER") && system.contains("SOUL-MARKER"),
            "every sub-call must use the effective prompt: {system}"
        );
    }
    let _ = std::fs::remove_dir_all(&ws);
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
