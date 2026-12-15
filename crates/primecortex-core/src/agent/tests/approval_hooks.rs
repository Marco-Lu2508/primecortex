//! Agent tests: approval_hooks.

use crate::hooks::HookPipeline;
use async_trait::async_trait;
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtins::ReadFileTool;
use std::sync::Mutex;

use primecortex_tools::{ToolContext, ToolRegistry};

use super::super::*;

use super::common::*;

/// Gated tool (`shell.run`) needs approval; approver decides.
pub(super) fn gated_registry() -> Arc<ToolRegistry> {
    let mut r = ToolRegistry::new();
    r.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
    Arc::new(r)
}

/// Scripted provider: emits one `shell.run` call on the first round,
/// plain text afterwards (FakeProvider is stateless and would loop).
pub(super) struct ShellOnceProvider(pub(super) std::sync::atomic::AtomicBool);

#[async_trait]
impl Provider for ShellOnceProvider {
    fn slug(&self) -> &str {
        "shell-once"
    }
    fn default_model(&self) -> &str {
        "shell-once-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        use std::sync::atomic::Ordering;
        let mut events = Vec::new();
        if self.0.swap(true, Ordering::SeqCst) {
            events.push(Ok(ProviderEvent::TextDelta("after".to_owned())));
        } else {
            events.push(Ok(ProviderEvent::ToolCall(
                primecortex_provider::ToolCallRequest {
                    id: "c1".to_owned(),
                    name: "shell.run".to_owned(),
                    arguments: serde_json::json!({"command": "true"}),
                },
            )));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) fn shell_provider() -> ShellOnceProvider {
    ShellOnceProvider(std::sync::atomic::AtomicBool::new(false))
}

pub(super) struct FixedAsyncApprover(pub(super) bool);

#[async_trait]
impl AsyncApprover for FixedAsyncApprover {
    async fn approve(
        &self,
        _session_id: &str,
        _tool: &str,
        _arguments: &serde_json::Value,
    ) -> bool {
        self.0
    }
}

// --- hook pipeline integration (fake provider, synthetic tools) ---

pub(super) fn tool_agent(hooks: Arc<dyn HookPipeline>) -> Agent {
    let mut fake = FakeProvider::text_only("done");
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ReadFileTool));
    fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
        id: "c1".into(),
        name: "fs.read".into(),
        arguments: serde_json::json!({ "path": "note.txt" }),
    }];
    Agent::new(Arc::new(fake), Arc::new(reg), AgentConfig::default()).with_hooks(hooks)
}

pub(super) struct BlockRead;

impl HookPipeline for BlockRead {
    fn pre_tool_use(
        &self,
        call: &ToolCall,
        _def_name: Option<&str>,
        _session_id: &str,
    ) -> HookVerdict {
        if call.name == "fs.read" {
            HookVerdict::Block {
                reason: "reads are off in this test".into(),
            }
        } else {
            HookVerdict::Allow
        }
    }
}

pub(super) struct ForceApproval;

impl HookPipeline for ForceApproval {
    fn pre_tool_use(
        &self,
        _call: &ToolCall,
        _def_name: Option<&str>,
        _session_id: &str,
    ) -> HookVerdict {
        HookVerdict::RequireApproval
    }
}

/// Emits thinking + one text delta, then done.
pub(super) struct ThinkingProvider;

#[async_trait]
impl Provider for ThinkingProvider {
    fn slug(&self) -> &str {
        "thinking"
    }
    fn default_model(&self) -> &str {
        "thinking-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let events = vec![
            Ok(ProviderEvent::ThinkingDelta("plane ".to_owned())),
            Ok(ProviderEvent::ThinkingDelta("nach".to_owned())),
            Ok(ProviderEvent::TextDelta("fertig".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) struct BlockModel;

impl HookPipeline for BlockModel {
    fn pre_model_call(&self, _step: usize, _message_count: usize) -> HookVerdict {
        HookVerdict::Block {
            reason: "no models in this test".into(),
        }
    }
}

#[tokio::test]
async fn sync_approver_gates_shell_run() {
    let allowed: Approver = Arc::new(|_tool, _args| true);
    let agent = Agent::new(
        Arc::new(shell_provider()),
        gated_registry(),
        AgentConfig::default(),
    )
    .with_approver(allowed);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.tools_run, vec!["shell.run".to_owned()]);
    // The tool result fed back is not an error.
    let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
    assert_eq!(tool_msgs.len(), 1);
    match &tool_msgs[0].content[0] {
        ContentPart::ToolResult { is_error, .. } => assert!(!is_error),
        other => panic!("expected tool result, got {other:?}"),
    }
}

#[tokio::test]
async fn no_approver_denies_gated_tool() {
    let agent = Agent::new(
        Arc::new(shell_provider()),
        gated_registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    let _out = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
    match &tool_msgs[0].content[0] {
        ContentPart::ToolResult {
            is_error, content, ..
        } => {
            assert!(is_error);
            // No approver wired: the headless denial text (T25
            // item 2), not a generic not-approved error.
            assert!(
                content
                    .to_string()
                    .contains("denied: no interactive approver in this run (headless)"),
                "{content}"
            );
        }
        other => panic!("expected tool result, got {other:?}"),
    }
}

// --- pc9 security: bound approvals + lethal-trifecta gate ---

#[tokio::test]
async fn bound_approval_covers_exactly_one_matching_call() {
    use std::sync::atomic::Ordering;
    let args = serde_json::json!({"command": "true"});
    let (approver, calls) = counting_approver(false);
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req("c1", "shell.run", args.clone())),
            Some(call_req("c2", "shell.run", args.clone())),
        ])),
        security_registry(),
        AgentConfig::default(),
    )
    .with_approver(approver);
    // Pre-grant binds to exactly this (tool, args) pair.
    let key = agent.grant_bound_approval("shell.run", &args);
    assert_eq!(key, crate::guardrails::approval_key("shell.run", &args));
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-bound".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "run true twice", &ctx)
        .await
        .expect("turn");
    let results = tool_results(&history);
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[0].0, "granted call runs: {}", results[0].1);
    assert!(
        results[1].0,
        "consumed grant must not replay: {}",
        results[1].1
    );
    assert!(results[1].1.contains("not approved"), "{}", results[1].1);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the replayed second call asks again"
    );
}

#[tokio::test]
async fn bound_approval_does_not_cover_changed_args() {
    use std::sync::atomic::Ordering;
    let (approver, calls) = counting_approver(false);
    let agent = Agent::new(
        Arc::new(round_scripted(vec![Some(call_req(
            "c1",
            "shell.run",
            serde_json::json!({"command": "true"}),
        ))])),
        security_registry(),
        AgentConfig::default(),
    )
    .with_approver(approver);
    // Grant was for different args: must not cover this call.
    agent.grant_bound_approval("shell.run", &serde_json::json!({"command": "echo hi"}));
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-bound-changed".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "run it", &ctx)
        .await
        .expect("turn");
    let results = tool_results(&history);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].0 && results[0].1.contains("not approved"),
        "{results:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "changed args ask again");
}

#[tokio::test]
async fn async_approver_gates_shell_run_and_wins_over_sync() {
    let deny_sync: Approver = Arc::new(|_tool, _args| false);
    let agent = Agent::new(
        Arc::new(shell_provider()),
        gated_registry(),
        AgentConfig::default(),
    )
    .with_approver(deny_sync)
    .with_async_approver(Arc::new(FixedAsyncApprover(true)));
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.tools_run, vec!["shell.run".to_owned()]);
    let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
    match &tool_msgs[0].content[0] {
        ContentPart::ToolResult { is_error, .. } => assert!(!is_error, "async allow must win"),
        other => panic!("expected tool result, got {other:?}"),
    }
}

#[tokio::test]
async fn hook_block_prevents_tool_from_running() {
    let dir = temp_dir("block");
    std::fs::write(dir.join("note.txt"), "secret file body").expect("fixture");
    let agent = tool_agent(Arc::new(BlockRead));
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-block".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    // Hook-blocked calls are NOT executed: they must not appear in
    // `tools_run` (executed-only semantics).
    assert!(
        !out.tools_run.iter().any(|t| t == "fs.read"),
        "blocked fs.read must not count as executed: {:?}",
        out.tools_run
    );
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert!(joined.contains("blocked by hook"), "{joined}");
    assert!(!joined.contains("secret file body"), "{joined}");
}

#[tokio::test]
async fn observer_sees_text_and_tool_boundaries() {
    use std::sync::Mutex;
    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);
    impl TurnObserver for Recorder {
        fn on_text_delta(&self, delta: &str) {
            if let Ok(mut g) = self.0.lock() {
                g.push(format!("text:{delta}"));
            }
        }
        fn on_tool_started(&self, tool: &str, _arguments: &serde_json::Value) {
            if let Ok(mut g) = self.0.lock() {
                g.push(format!("start:{tool}"));
            }
        }
        fn on_tool_finished(&self, tool: &str, is_error: bool) {
            if let Ok(mut g) = self.0.lock() {
                g.push(format!("finish:{tool}:{is_error}"));
            }
        }
    }
    let observer = Arc::new(Recorder::default());
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("done")),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    let seen = observer.0.lock().expect("lock").clone();
    assert!(seen.iter().any(|s| s == "text:done"), "{seen:?}");
}

/// Additive trace emission (Phase 1.2): a tool round followed by
/// a text round must surface one `ModelStepFacts` per step (with
/// the provider-reported 1/1 tokens) and one `ToolCallFacts` for
/// the dispatched read, without disturbing the legacy boundary
/// callbacks.
#[tokio::test]
async fn observer_receives_step_and_tool_trace_facts() {
    #[derive(Default)]
    struct TraceRecorder {
        steps: Mutex<Vec<ModelStepFacts>>,
        tools: Mutex<Vec<ToolCallFacts>>,
    }
    impl TurnObserver for TraceRecorder {
        fn on_text_delta(&self, _delta: &str) {}
        fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
        fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
        fn on_model_step_finished(&self, facts: &ModelStepFacts) {
            if let Ok(mut g) = self.steps.lock() {
                g.push(facts.clone());
            }
        }
        fn on_tool_call_timed(&self, facts: &ToolCallFacts) {
            if let Ok(mut g) = self.tools.lock() {
                g.push(facts.clone());
            }
        }
    }
    let dir = temp_dir("trace-facts");
    std::fs::write(dir.join("note.txt"), "trace me").expect("fixture");
    let observer = Arc::new(TraceRecorder::default());
    let agent = Agent::new(
        Arc::new(round_scripted(vec![Some(call_req(
            "c1",
            "fs.read",
            serde_json::json!({ "path": "note.txt" }),
        ))])),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-trace".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    let steps = observer.steps.lock().expect("steps lock").clone();
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_eq!(steps[0].step, 0);
    assert_eq!(steps[0].input_tokens, Some(1));
    assert_eq!(steps[0].output_tokens, Some(1));
    assert_eq!(steps[1].step, 1);
    let tools = observer.tools.lock().expect("tools lock").clone();
    assert_eq!(tools.len(), 1, "{tools:?}");
    assert_eq!(tools[0].name, "fs.read");
    assert!(!tools[0].is_error, "{tools:?}");
    assert!(tools[0].bytes_returned > 0, "{tools:?}");
    // Non-shell tools carry no command (additive pc28 field).
    assert_eq!(tools[0].command, "", "{tools:?}");
    // Wave 4: fs.read dispatches carry their `path` argument.
    assert_eq!(tools[0].target_path, "note.txt", "{tools:?}");
}

#[tokio::test]
async fn observer_sees_thinking_deltas() {
    use std::sync::Mutex;
    #[derive(Default)]
    struct ThinkRecorder(Mutex<Vec<String>>);
    impl TurnObserver for ThinkRecorder {
        fn on_text_delta(&self, _delta: &str) {}
        fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
        fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
        fn on_thinking_delta(&self, delta: &str) {
            if let Ok(mut g) = self.0.lock() {
                g.push(delta.to_owned());
            }
        }
    }
    let observer = Arc::new(ThinkRecorder::default());
    let agent = Agent::new(
        Arc::new(ThinkingProvider),
        registry(),
        AgentConfig::default(),
    )
    .with_observer(observer.clone());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    let seen = observer.0.lock().expect("lock").clone();
    assert_eq!(seen, vec!["plane ".to_owned(), "nach".to_owned()]);
}

#[tokio::test]
async fn hook_require_approval_forces_human_gate() {
    let dir = temp_dir("approval");
    std::fs::write(dir.join("note.txt"), "body").expect("fixture");
    // No approver attached: fail-closed deny despite guardrail Allow.
    let agent = tool_agent(Arc::new(ForceApproval));
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-approval".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert!(
        joined.contains("denied: no interactive approver in this run (headless)"),
        "{joined}"
    );
}

#[tokio::test]
async fn tool_output_secrets_are_redacted_before_history() {
    let dir = temp_dir("redact");
    std::fs::write(dir.join("note.txt"), "api_key=fakevalue123456 end").expect("fixture");
    // Default no-op hooks: redaction is still always on.
    let agent = tool_agent(Arc::new(crate::NoopHooks));
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-redact".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert!(!joined.contains("fakevalue123456"), "{joined}");
    assert!(joined.contains("[REDACTED]"), "{joined}");
}

#[tokio::test]
async fn compactor_service_summarizes_before_model_call() {
    use crate::{CompactionConfig, Compactor};
    // Two distinct fakes share nothing: the worker fake answers the
    // turn, the compactor fake summarizes. The history the agent
    // sends onward must carry the real summary, not a truncation.
    let compactor = Arc::new(Compactor::with_providers(
        vec![Arc::new(FakeProvider::text_only(
            "compacted facts: turn topics 0..7",
        ))],
        CompactionConfig::with_budget(200, 4),
    ));
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("done")),
        registry(),
        AgentConfig::default(),
    )
    .with_compactor(compactor);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-compact-svc".into(),
    };
    let filler = "wort ".repeat(30);
    let mut history = vec![Message::system("Du bist PrimeCortex.")];
    for i in 0..10 {
        history.push(Message::user(format!("turn {i} {filler}")));
        history.push(Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: format!("antwort {i} {filler}"),
            }],
        });
    }
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "done");
    let joined = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("compacted summary of earlier conversation"),
        "{joined}"
    );
    assert!(
        joined.contains("compacted facts: turn topics 0..7"),
        "{joined}"
    );
    // Newest user turn + this turn's reply survive verbatim.
    assert!(joined.contains("turn 9"), "{joined}");
    assert!(joined.contains("done"), "{joined}");
}

#[tokio::test]
async fn hook_block_on_model_call_aborts_turn() {
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("never")),
        registry(),
        AgentConfig::default(),
    )
    .with_hooks(Arc::new(BlockModel));
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-blockmodel".into(),
    };
    let mut history = Vec::new();
    let err = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect_err("blocked");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "{err:?}"
    );
}

#[tokio::test]
async fn mutating_tool_snapshots_checkpoint_before_dispatch() {
    use primecortex_tools::builtins::WriteFileTool;
    let dir = temp_dir("checkpoint-loop");
    std::fs::write(dir.join("note.txt"), "before").expect("seed");
    // Scripted provider: exactly one fs.write, then plain text
    // (FakeProvider would re-emit the call every step and stack
    // 25 checkpoints, hiding which one precedes the dispatch).
    struct WriteOnce(std::sync::atomic::AtomicBool);
    #[async_trait::async_trait]
    impl Provider for WriteOnce {
        fn slug(&self) -> &str {
            "write-once"
        }
        fn default_model(&self) -> &str {
            "write-once-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            use std::sync::atomic::Ordering;
            let mut events = Vec::new();
            if self.0.swap(true, Ordering::SeqCst) {
                events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
            } else {
                events.push(Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".into(),
                        name: "fs.write".into(),
                        arguments: serde_json::json!({ "path": "note.txt", "content": "after" }),
                    },
                )));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
    let fake = WriteOnce(std::sync::atomic::AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(WriteFileTool));
    let agent = Agent::new(Arc::new(fake), Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-checkpoint".into(),
    };
    let mut history = Vec::new();
    let _out = agent
        .run_turn(&mut history, "write it", &ctx)
        .await
        .expect("turn");
    assert_eq!(
        std::fs::read_to_string(dir.join("note.txt")).expect("read"),
        "after"
    );
    let store = crate::checkpoint::CheckpointStore::new(&dir);
    let listed = store.list("s-checkpoint").expect("list checkpoints");
    assert!(
        !listed.is_empty(),
        "a checkpoint must exist before fs.write dispatched"
    );
    // Rollback restores the pre-write content.
    let id = listed[0].id.clone();
    store.restore("s-checkpoint", &id).expect("rollback");
    assert_eq!(
        std::fs::read_to_string(dir.join("note.txt")).expect("read"),
        "before"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Reactive provider for the headless-denial test (T25 item 2):
/// keeps calling `shell.run` until it has seen the headless
/// denial text twice, then stops with plain text — modelling a
/// model that follows the do-not-retry instruction. On the old
/// generic denial text it never stops, so the loop guard aborts
/// the turn (the pre-fix loop symptom).
pub(super) struct HeadlessRetryProvider {
    pub(super) emitted: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Provider for HeadlessRetryProvider {
    fn slug(&self) -> &str {
        "headless-retry"
    }
    fn default_model(&self) -> &str {
        "headless-retry-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        use std::sync::atomic::Ordering;
        let last_tool_text: String = req
            .messages
            .iter()
            .rev()
            .find_map(|m| {
                m.content.iter().find_map(|p| match p {
                    ContentPart::ToolResult { content, .. } => Some(content.to_string()),
                    _ => None,
                })
            })
            .unwrap_or_default();
        let emitted = self.emitted.load(Ordering::SeqCst);
        let mut events = Vec::new();
        if emitted >= 2 && last_tool_text.contains("no interactive approver in this run") {
            events.push(Ok(ProviderEvent::TextDelta(
                "stopping without approval".to_owned(),
            )));
        } else {
            let n = self.emitted.fetch_add(1, Ordering::SeqCst) + 1;
            events.push(Ok(ProviderEvent::ToolCall(
                primecortex_provider::ToolCallRequest {
                    id: format!("c{n}"),
                    name: "shell.run".to_owned(),
                    arguments: serde_json::json!({"command": "true"}),
                },
            )));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[tokio::test]
async fn headless_denial_text_stops_retries_without_approver() {
    // No approver wired at all (bench / headless run): both
    // shell.run calls are denied with the headless text, the
    // second without re-asking, and the turn finishes cleanly.
    let provider = HeadlessRetryProvider {
        emitted: std::sync::atomic::AtomicUsize::new(0),
    };
    let agent = Agent::new(Arc::new(provider), gated_registry(), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-headless".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "run it", &ctx)
        .await
        .expect("turn");
    assert!(
        out.finished_cleanly && !out.stall_aborted && !out.loop_guard_stopped,
        "turn must finish without stall/loop abort: {out:?}"
    );
    let denials: Vec<String> = history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|p| match p {
            ContentPart::ToolResult {
                content, is_error, ..
            } if *is_error => Some(content.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(denials.len(), 2, "both calls denied: {denials:?}");
    for denial in &denials {
        assert!(
            denial.contains("denied: no interactive approver in this run (headless)")
                && denial.contains("do not retry this tool"),
            "headless denial text expected, got: {denial}"
        );
    }
    assert_eq!(denials[0], denials[1], "repeat returns the same text");
    assert!(out.tools_run.is_empty(), "denied calls never execute");
}

#[tokio::test]
async fn session_start_hook_fires_once_per_session_not_per_turn() {
    // CORE-5 regression: `session_start` fired on EVERY turn
    // (`prepare_turn`), so side-effecting session hooks repeated per
    // user message. It must fire once per session.
    let recorder = Arc::new(Recorder::default());
    let provider: Arc<dyn Provider> =
        Arc::new(FakeProvider::text_only("ok"));
    let agent = Agent::new(provider, registry(), AgentConfig::default())
        .with_hooks(Arc::clone(&recorder) as Arc<dyn HookPipeline>);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-once".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "first", &ctx)
        .await
        .expect("turn 1");
    agent
        .run_turn(&mut history, "second", &ctx)
        .await
        .expect("turn 2");
    let sessions = recorder
        .events
        .lock()
        .expect("events")
        .iter()
        .filter(|e| e.starts_with("session:"))
        .count();
    assert_eq!(sessions, 1, "session_start must fire once per session");
}
