//! Agent tests: fresh-context review (W6 T45).
//!
//! Scripted provider only (no network, no real models). The
//! critic replies are queued JSON verdicts; every request the
//! provider sees is captured so the purity test can assert the
//! critic input carries no assistant prose.

use async_trait::async_trait;

use primecortex_tools::ToolContext;
use primecortex_tools::builtins::{EditFileTool, WriteFileTool};

use super::super::*;

/// One queued provider reply: a tool call or plain text.
#[derive(Clone)]
pub(super) enum Reply {
    Call(&'static str, serde_json::Value),
    Text(&'static str),
}

/// Scripted provider capturing every request (system + joined
/// message text) in call order.
pub(super) struct ReviewProvider {
    pub(super) replies: Vec<Reply>,
    pub(super) next: std::sync::atomic::AtomicUsize,
    pub(super) systems: std::sync::Mutex<Vec<String>>,
    pub(super) bodies: std::sync::Mutex<Vec<String>>,
    pub(super) message_counts: std::sync::Mutex<Vec<usize>>,
}

impl ReviewProvider {
    pub(super) fn new(replies: Vec<Reply>) -> Self {
        Self {
            replies,
            next: std::sync::atomic::AtomicUsize::new(0),
            systems: std::sync::Mutex::new(Vec::new()),
            bodies: std::sync::Mutex::new(Vec::new()),
            message_counts: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> usize {
        self.next.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait]
impl Provider for ReviewProvider {
    fn slug(&self) -> &str {
        "scripted-review"
    }

    fn default_model(&self) -> &str {
        "scripted-review-model"
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        if let Ok(mut g) = self.systems.lock() {
            g.push(req.system.clone());
        }
        if let Ok(mut g) = self.message_counts.lock() {
            g.push(req.messages.len());
        }
        if let Ok(mut g) = self.bodies.lock() {
            g.push(
                req.messages
                    .iter()
                    .map(|m| m.plain_text())
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        let idx = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut events = Vec::new();
        match self.replies.get(idx) {
            Some(Reply::Call(name, arguments)) => {
                events.push(Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: format!("call-{idx}"),
                        name: (*name).to_owned(),
                        arguments: arguments.clone(),
                    },
                )));
            }
            Some(Reply::Text(text)) => {
                if !text.is_empty() {
                    events.push(Ok(ProviderEvent::TextDelta((*text).to_owned())));
                }
            }
            None => {}
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Fake verification tool (`tests.run`): a non-shell check whose
/// name marks it as verification and whose envelope passes.
struct FakeCheckTool;

#[async_trait]
impl primecortex_tools::Tool for FakeCheckTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "tests.run".to_owned(),
            description: "fake check".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(
        &self,
        _ctx: &ToolContext,
        _arguments: serde_json::Value,
    ) -> Result<primecortex_types::ToolOutput> {
        Ok(primecortex_types::ToolOutput::ok(
            serde_json::json!({"passed": true}),
        ))
    }
}

#[derive(Default)]
pub(super) struct ReviewRecorder {
    pub(super) facts: std::sync::Mutex<Vec<ReviewFacts>>,
}

impl TurnObserver for ReviewRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}

    fn on_review_finished(&self, facts: &ReviewFacts) {
        self.facts
            .lock()
            .expect("recorder lock")
            .push(facts.clone());
    }
}

pub(super) fn review_registry() -> Arc<primecortex_tools::ToolRegistry> {
    let mut r = primecortex_tools::ToolRegistry::new();
    r.register(Arc::new(WriteFileTool));
    r.register(Arc::new(EditFileTool));
    r.register(Arc::new(FakeCheckTool));
    Arc::new(r)
}

pub(super) fn edit_call() -> Reply {
    Reply::Call(
        "fs.edit",
        serde_json::json!({"path": "src.rs", "old_string": "let v = 1;", "new_string": "let v = 2;"}),
    )
}

pub(super) const CRITIC_OK: &str = r#"{"verdict":"ok","issues":[]}"#;
pub(super) const CRITIC_ISSUES: &str = r#"{"verdict":"issues","issues":[{"file":"src.rs","problem":"constant is still wrong","evidence":"diff shows let v = 2; but the task asked for 3"}]}"#;

pub(super) async fn run_scripted(
    provider: Arc<ReviewProvider>,
    cfg: AgentConfig,
    ws: &std::path::Path,
    task: &str,
) -> (crate::agent::TurnOutcome, Vec<Message>) {
    let agent = Agent::new(provider, review_registry(), cfg);
    let ctx = ToolContext {
        cwd: ws.to_string_lossy().into_owned(),
        session_id: "s-review".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, task, &ctx)
        .await
        .expect("turn");
    (out, history)
}
