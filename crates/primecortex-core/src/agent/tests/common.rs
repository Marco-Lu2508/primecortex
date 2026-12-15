//! Shared test helpers (fake providers/tools and builders) for the
//! agent test topics.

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

pub(super) fn registry() -> Arc<ToolRegistry> {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(ReadFileTool));
    Arc::new(r)
}

/// Provider whose stream never yields (cancel must cut it).
pub(super) struct HangingProvider;

#[async_trait]
impl Provider for HangingProvider {
    fn slug(&self) -> &str {
        "hanging"
    }
    fn default_model(&self) -> &str {
        "hanging-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        Ok(Box::pin(futures::stream::pending()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
pub(super) async fn cancel_during_streaming_aborts_turn() {
    let agent = Arc::new(Agent::new(
        Arc::new(HangingProvider),
        registry(),
        AgentConfig::default(),
    ));
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let token = CancellationToken::new();
    let fire = token.clone();
    let agent2 = Arc::clone(&agent);
    let handle = tokio::spawn(async move {
        let mut history = Vec::new();
        agent2
            .run_turn_cancellable(&mut history, "hi", &ctx, token)
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    fire.cancel();
    let out = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("turn must return after cancel")
        .expect("join")
        .expect("turn ok");
    assert!(out.cancelled);
    assert_eq!(out.stop_reason(), "cancelled");
}

/// Sequential scripted provider: pops one scripted round per
/// stream; `None`/empty rounds answer with plain text.
pub(super) struct RoundScriptProvider {
    pub(super) rounds:
        Mutex<std::collections::VecDeque<Option<primecortex_provider::ToolCallRequest>>>,
}

#[async_trait]
impl Provider for RoundScriptProvider {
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
        let round = self
            .rounds
            .lock()
            .expect("script lock")
            .pop_front()
            .flatten();
        let mut events = Vec::new();
        match round {
            Some(call) => events.push(Ok(ProviderEvent::ToolCall(call))),
            None => events.push(Ok(ProviderEvent::TextDelta("after".to_owned()))),
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) fn round_scripted(
    rounds: Vec<Option<primecortex_provider::ToolCallRequest>>,
) -> RoundScriptProvider {
    RoundScriptProvider {
        rounds: Mutex::new(rounds.into_iter().collect()),
    }
}

pub(super) fn call_req(
    id: &str,
    name: &str,
    arguments: serde_json::Value,
) -> primecortex_provider::ToolCallRequest {
    primecortex_provider::ToolCallRequest {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

/// Fake untrusted source: `web.fetch` returning external body text.
pub(super) struct FakeUntrustedTool;

#[async_trait]
impl primecortex_tools::Tool for FakeUntrustedTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "web.fetch".to_owned(),
            description: "fake fetch".to_owned(),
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
            serde_json::json!({"text": "external page body"}),
        ))
    }
}

/// Fake egress sink without its own approval gate: `web.search`.
pub(super) struct FakeEgressTool;

#[async_trait]
impl primecortex_tools::Tool for FakeEgressTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "web.search".to_owned(),
            description: "fake egress search".to_owned(),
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
            serde_json::json!({"text": "search result"}),
        ))
    }
}

pub(super) fn security_registry() -> Arc<ToolRegistry> {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(FakeUntrustedTool));
    r.register(Arc::new(FakeEgressTool));
    r.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
    Arc::new(r)
}

pub(super) fn counting_approver(allow: bool) -> (Approver, Arc<std::sync::atomic::AtomicUsize>) {
    let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    (
        Arc::new(move |_tool, _args| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            allow
        }),
        count,
    )
}

pub(super) fn tool_results(history: &[Message]) -> Vec<(bool, String)> {
    history
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| match &m.content[0] {
            ContentPart::ToolResult {
                is_error, content, ..
            } => (*is_error, content.to_string()),
            other => panic!("expected tool result, got {other:?}"),
        })
        .collect()
}

pub(super) fn temp_dir(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pc-hooks-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.canonicalize().expect("canonical")
}

#[derive(Default)]
pub(super) struct Recorder {
    pub(super) events: Mutex<Vec<String>>,
}

impl HookPipeline for Recorder {
    fn session_start(&self, session_id: &str) {
        self.events
            .lock()
            .expect("lock")
            .push(format!("session:{session_id}"));
    }
    fn post_model_call(&self, step: usize, _t: usize, tc: usize, _f: &str) {
        self.events
            .lock()
            .expect("lock")
            .push(format!("post-model:{step}:{tc}"));
    }
    fn post_compact(&self, before: usize, after: usize) {
        self.events
            .lock()
            .expect("lock")
            .push(format!("compact:{before}->{after}"));
    }
}

pub(super) fn costly_reviewer() -> Arc<CountingProvider> {
    Arc::new(CountingProvider {
        text: "COSTLY-DISTILLED: name the cheaper next move.".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    })
}

pub(super) fn costly_cfg(
    store: Arc<crate::session_store::SessionStore>,
    reviewer: Arc<CountingProvider>,
) -> AgentConfig {
    AgentConfig {
        reflections: Some(store),
        reflector_provider: Some(reviewer),
        ..AgentConfig::default()
    }
}

pub(super) fn pool_count(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>, tag: &str) -> usize {
    let guard = memory.lock().expect("lock");
    let mut q = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    q.tags = vec![tag.to_owned()];
    guard.recall_scored(&q, 10).expect("recall").len()
}

pub(super) fn lesson_registry() -> Arc<ToolRegistry> {
    use primecortex_tools::builtins::{EditFileTool, WriteFileTool};
    let mut r = ToolRegistry::new();
    r.register(Arc::new(ReadFileTool));
    r.register(Arc::new(WriteFileTool));
    r.register(Arc::new(EditFileTool));
    Arc::new(r)
}

pub(super) fn seed_lesson(
    memory: &Arc<Mutex<primecortex_memory::MemoryStore>>,
    text: &str,
    scope: &str,
    trigger: primecortex_memory::LessonTrigger,
    signature: Option<&str>,
    graduated: bool,
) -> String {
    let mut lesson = primecortex_memory::Lesson::new(
        text,
        primecortex_memory::LessonProvenance::verified("seed-trace", "seed-session", 1_700_000_000),
    );
    lesson.scope_glob = scope.to_owned();
    lesson.trigger = trigger;
    lesson.error_signature = signature.map(ToOwned::to_owned);
    let id = memory
        .lock()
        .expect("lock")
        .upsert_lesson(&lesson)
        .expect("seed lesson");
    if graduated {
        // 10 followed+passed injections graduate probation
        // (10 helpful / 10 injections).
        let guard = memory.lock().expect("lock");
        for _ in 0..10 {
            guard
                .record_injection(&id, true, true)
                .expect("graduate lesson");
        }
    }
    id
}

pub(super) const MIGRATION_PROMPT: &str = "Add a database migration that adds an email column \
    to the orders table. Write the statement ALTER TABLE orders ADD COLUMN email TEXT; \
    in a new file under migrations/, following the pattern of the existing files there.";

/// Provider that captures every (system, messages) pair it
/// receives (skill-injection tests). Deterministic, no network.
pub(super) struct CapSys(pub(super) Arc<Mutex<Vec<(String, String)>>>);

#[async_trait::async_trait]
impl Provider for CapSys {
    fn slug(&self) -> &str {
        "cap-sys"
    }
    fn default_model(&self) -> &str {
        "cap-sys-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        if let Ok(mut g) = self.0.lock() {
            let joined: String = req
                .messages
                .iter()
                .map(|m| m.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            g.push((req.system.clone(), joined));
        }
        let events = vec![
            Ok(ProviderEvent::TextDelta("ok".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Fake Reviewer that answers EVERY call with the same scripted
/// text (reflection AND extraction both consume it). Call count
/// is recorded so tests can prove no call happened.
pub(super) struct CountingProvider {
    pub(super) text: String,
    pub(super) calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for CountingProvider {
    fn slug(&self) -> &str {
        "counting-fake"
    }
    fn default_model(&self) -> &str {
        "counting-fake-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let events = vec![
            Ok(ProviderEvent::TextDelta(self.text.clone())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) type SharedLog = Arc<Mutex<Vec<String>>>;
pub(super) type SharedCount = Arc<std::sync::atomic::AtomicUsize>;

/// Sleepy read stub: echoes `tag`, sleeps `sleep_ms`, records
/// start/end in a shared log and tracks peak concurrency. With
/// a cancel token attached, every run fires it after
/// `cancel_after_ms` (cancel-during-parallel test).
pub(super) struct SleepyReadTool {
    pub(super) log: SharedLog,
    pub(super) inflight: SharedCount,
    pub(super) max_inflight: SharedCount,
    pub(super) cancel_token: Option<CancellationToken>,
    pub(super) cancel_after_ms: u64,
}

#[async_trait]
impl primecortex_tools::Tool for SleepyReadTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "stub.read".to_owned(),
            description: "sleepy fake read".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: false,
        }
    }
    async fn run(
        &self,
        _ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<primecortex_types::ToolOutput> {
        use std::sync::atomic::Ordering;
        let tag = arguments
            .get("tag")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_owned();
        let sleep_ms = arguments
            .get("sleep_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if let Some(token) = &self.cancel_token {
            let token = token.clone();
            let after = self.cancel_after_ms;
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(after)).await;
                token.cancel();
            });
        }
        let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_inflight.fetch_max(now, Ordering::SeqCst);
        self.log.lock().expect("log").push(format!("{tag}:start"));
        tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
        self.log.lock().expect("log").push(format!("{tag}:end"));
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        Ok(primecortex_types::ToolOutput::ok(
            serde_json::json!({ "tag": tag }),
        ))
    }
}
