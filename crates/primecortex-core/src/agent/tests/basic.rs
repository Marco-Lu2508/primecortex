//! Agent tests: basic.

use crate::hooks::HookPipeline;
use primecortex_provider::fake::FakeProvider;
use std::sync::Mutex;

use primecortex_tools::ToolContext;
use tokio_util::sync::CancellationToken;

use super::super::*;

use super::common::*;

pub(super) struct CompactOnce;

impl HookPipeline for CompactOnce {
    fn pre_compact(&self, message_count: usize) -> Option<usize> {
        if message_count > 4 { Some(4) } else { None }
    }
}

/// Provider that emits one text reply and a scripted terminal
/// finish reason (`None` = stream ends WITHOUT any Done).
pub(super) struct FinishScriptProvider {
    pub(super) finish: Option<String>,
}

#[async_trait::async_trait]
impl Provider for FinishScriptProvider {
    fn slug(&self) -> &str {
        "finish-script"
    }
    fn default_model(&self) -> &str {
        "finish-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let mut events = vec![Ok(ProviderEvent::TextDelta("ok".to_owned()))];
        if let Some(finish) = &self.finish {
            events.push(Ok(ProviderEvent::Done {
                finish_reason: finish.clone(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
        }
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

/// Encrypted-only provider: reasoning tokens, no thinking text.
pub(super) struct EncryptedReasoningProvider;

#[async_trait::async_trait]
impl Provider for EncryptedReasoningProvider {
    fn slug(&self) -> &str {
        "encrypted-fixture"
    }
    fn default_model(&self) -> &str {
        "muse-fixture"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let events = vec![
            Ok(ProviderEvent::ReasoningUsage {
                reasoning_tokens: Some(42),
            }),
            Ok(ProviderEvent::TextDelta("answer".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(10),
                completion_tokens: Some(50),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[tokio::test]
async fn reasoning_tokens_fold_without_double_counting() {
    let agent = Agent::new(
        Arc::new(EncryptedReasoningProvider),
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.usage.reasoning_tokens, 42);
    assert_eq!(out.usage.reasoning_turns_reported, 1);
    // Subset semantics: completion stays 50, never 50 + 42.
    assert_eq!(out.usage.completion_tokens, 50);
    assert_eq!(agent.session_usage().reasoning_tokens, 42);
}

#[tokio::test]
async fn text_turn_completes() {
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("done")),
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "done");
    assert!(out.finished_cleanly);
    assert!(!out.cancelled);
    assert_eq!(out.stop_reason(), "end_turn");
    assert_eq!(history.len(), 2);
    // FakeProvider reports 1/1 tokens on Done.
    assert_eq!(out.usage.prompt_tokens, 1);
    assert_eq!(out.usage.completion_tokens, 1);
}

#[tokio::test]
async fn sink_receives_finished_turn() {
    use crate::sink::SessionSink;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<(primecortex_types::SessionId, Vec<Message>, usize)>>);

    impl SessionSink for RecordingSink {
        fn on_turn(
            &self,
            sid: primecortex_types::SessionId,
            history: &[Message],
            steps: usize,
        ) -> Result<()> {
            self.0
                .lock()
                .expect("lock")
                .push((sid, history.to_vec(), steps));
            Ok(())
        }
    }

    let sink = Arc::new(RecordingSink::default());
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("done")),
        registry(),
        AgentConfig::default(),
    )
    .with_sink(sink.clone());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: uuid::Uuid::new_v4().to_string(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    let calls = sink.0.lock().expect("lock");
    assert_eq!(calls.len(), 1, "sink called once per finished turn");
    assert_eq!(calls[0].1, history);
    assert_eq!(calls[0].2, 1);
}

#[tokio::test]
async fn store_sink_persists_turn_and_resumes() {
    let store = Arc::new(crate::SessionStore::in_memory().expect("store"));
    let session = primecortex_types::Session::new_draft("fake", "fake-model", "/tmp");
    let sink = Arc::new(crate::StoreSink::new(Arc::clone(&store), session.clone()));
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("persisted")),
        registry(),
        AgentConfig::default(),
    )
    .with_sink(sink);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: session.id.to_string(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "save me", &ctx)
        .await
        .expect("turn");
    let (loaded, back) = store.resume(session.id).expect("resume");
    assert_eq!(loaded.id, session.id);
    assert_eq!(back, history);
}

#[tokio::test]
async fn pre_cancelled_turn_reports_cancelled() {
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("done")),
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s".into(),
    };
    let token = CancellationToken::new();
    token.cancel();
    let mut history = Vec::new();
    let out = agent
        .run_turn_cancellable(&mut history, "hi", &ctx, token)
        .await
        .expect("turn");
    assert!(out.cancelled);
    assert!(!out.finished_cleanly);
    assert_eq!(out.stop_reason(), "cancelled");
    // User message is recorded; no assistant reply was produced.
    assert_eq!(history.len(), 1);
}

#[tokio::test]
async fn hooks_observe_turn_and_compaction_fires() {
    let rec = Arc::new(Recorder::default());
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("done")),
        registry(),
        AgentConfig::default(),
    )
    .with_hooks(rec.clone());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-obs".into(),
    };
    let mut history: Vec<Message> = (0..8).map(|i| Message::user(format!("m{i}"))).collect();
    agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    {
        let events = rec.events.lock().expect("lock");
        assert!(events.iter().any(|e| e == "session:s-obs"), "{events:?}");
        assert!(
            events.iter().any(|e| e.starts_with("post-model:")),
            "{events:?}"
        );
    }

    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("hi")),
        registry(),
        AgentConfig::default(),
    )
    .with_hooks(Arc::new(CompactOnce));
    let mut history: Vec<Message> = (0..10).map(|i| Message::user(format!("m{i}"))).collect();
    agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert!(history.len() <= 6, "compacted history: {}", history.len());
}

#[tokio::test]
async fn wire_finish_reasons_map_to_canonical_stop_and_missing_done_is_not_clean() {
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-finish".into(),
    };
    for raw in ["stop", "end_turn", "STOP", "completed", "complete"] {
        let agent = Agent::new(
            Arc::new(FinishScriptProvider {
                finish: Some(raw.to_owned()),
            }),
            registry(),
            AgentConfig::default(),
        );
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert!(
            out.finished_cleanly,
            "wire reason {raw} must be a clean canonical stop: {out:?}"
        );
        assert_eq!(out.stop_reason(), "end_turn");
    }
    for raw in ["length", "max_tokens", "tool_calls"] {
        let agent = Agent::new(
            Arc::new(FinishScriptProvider {
                finish: Some(raw.to_owned()),
            }),
            registry(),
            AgentConfig::default(),
        );
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert!(
            !out.finished_cleanly,
            "wire reason {raw} without calls must not be clean: {out:?}"
        );
    }
    // Stream ends with NO Done at all: text arrived, but the turn
    // was cut — never a clean finish.
    let agent = Agent::new(
        Arc::new(FinishScriptProvider { finish: None }),
        registry(),
        AgentConfig::default(),
    );
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "ok");
    assert!(
        !out.finished_cleanly,
        "missing Done must not count as clean: {out:?}"
    );
}

#[tokio::test]
async fn malformed_tool_arguments_are_never_dispatched() {
    let dir = temp_dir("malformed-args");
    std::fs::write(dir.join("note.txt"), "secret body").expect("fixture");
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-malformed".into(),
    };
    // Marked arguments (as a wire assembly emits for truncated
    // JSON via parse_tool_arguments): fs.read must NOT run — the
    // file body must never reach the history.
    let marked = primecortex_provider::parse_tool_arguments("{\"path\":");
    let provider = round_scripted(vec![Some(call_req("c1", "fs.read", marked)), None]);
    let agent = Agent::new(Arc::new(provider), registry(), AgentConfig::default());
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    assert!(
        out.tools_run.is_empty(),
        "malformed call not executed: {out:?}"
    );
    let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
    assert_eq!(tool_msgs.len(), 1);
    match &tool_msgs[0].content[0] {
        ContentPart::ToolResult {
            is_error, content, ..
        } => {
            assert!(is_error);
            let text = content["error"].as_str().expect("error text");
            assert!(text.contains("malformed JSON arguments"), "{text}");
            assert!(text.contains("{\"path\":"), "raw fragment shown: {text}");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    let joined = history
        .iter()
        .map(|m| serde_json::to_string(m).unwrap_or_default())
        .collect::<String>();
    assert!(
        !joined.contains("secret body"),
        "dispatched read would have leaked the body: {joined}"
    );
    // Literal null arguments (provider that bypassed the marker):
    // same honest refusal, different wording.
    let provider = round_scripted(vec![
        Some(call_req("c1", "fs.read", serde_json::Value::Null)),
        None,
    ]);
    let agent = Agent::new(Arc::new(provider), registry(), AgentConfig::default());
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    assert!(
        out.tools_run.is_empty(),
        "null-args call not executed: {out:?}"
    );
    let tool_msgs: Vec<&Message> = history.iter().filter(|m| m.role == Role::Tool).collect();
    match &tool_msgs[0].content[0] {
        ContentPart::ToolResult {
            is_error, content, ..
        } => {
            assert!(is_error);
            assert!(content.to_string().contains("missing or null"), "{content}");
        }
        other => panic!("expected tool result, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn denied_only_turn_is_quiet_stop_not_clean() {
    // Round 1: call to an unknown tool (guardrail Deny). Round 2:
    // empty reply + stop. Nothing executed, no text -> quiet stop.
    struct DeniedThenEmpty(std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl Provider for DeniedThenEmpty {
        fn slug(&self) -> &str {
            "denied-empty"
        }
        fn default_model(&self) -> &str {
            "denied-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            use std::sync::atomic::Ordering;
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let mut events = Vec::new();
            if n == 0 {
                events.push(Ok(ProviderEvent::ToolCall(call_req(
                    "c1",
                    "nope.tool",
                    serde_json::json!({}),
                ))));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
    let agent = Agent::new(
        Arc::new(DeniedThenEmpty(std::sync::atomic::AtomicUsize::new(0))),
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-denied-quiet".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    assert!(
        out.tools_run.is_empty(),
        "denied calls are not executed: {:?}",
        out.tools_run
    );
    assert!(
        out.quiet_stop,
        "denied-only + empty text = quiet stop: {out:?}"
    );
    assert!(!out.finished_cleanly);
    assert_eq!(out.stop_reason(), "quiet_stop");
}

#[tokio::test]
async fn paging_tools_page_out_and_in_work_within_one_turn() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct PagingScript {
        calls: AtomicUsize,
        captured: Arc<Mutex<Vec<String>>>,
        page_id: String,
    }
    #[async_trait::async_trait]
    impl Provider for PagingScript {
        fn slug(&self) -> &str {
            "paging-script"
        }
        fn default_model(&self) -> &str {
            "paging-model"
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            let joined: String = req
                .messages
                .iter()
                .map(|m| m.plain_text())
                .collect::<Vec<_>>()
                .join("\n");
            if let Ok(mut g) = self.captured.lock() {
                g.push(joined);
            }
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            let mut events = Vec::new();
            match n {
                0 => {
                    events.push(Ok(ProviderEvent::ToolCall(call_req(
                        "p1",
                        "memory.page_out",
                        serde_json::json!({"page_id": self.page_id}),
                    ))));
                    events.push(Ok(ProviderEvent::Done {
                        finish_reason: "tool_calls".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }));
                }
                1 => {
                    events.push(Ok(ProviderEvent::ToolCall(call_req(
                        "p2",
                        "memory.page_in",
                        serde_json::json!({"page_id": self.page_id}),
                    ))));
                    events.push(Ok(ProviderEvent::Done {
                        finish_reason: "tool_calls".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }));
                }
                _ => {
                    events.push(Ok(ProviderEvent::TextDelta("done".to_owned())));
                    events.push(Ok(ProviderEvent::Done {
                        finish_reason: "stop".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }));
                }
            }
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
    let assistant = |text: &str| Message {
        role: Role::Assistant,
        content: vec![ContentPart::Text {
            text: text.to_owned(),
        }],
    };
    // Seed history so the second page (messages 4..8 at page_size 4,
    // current user message included) exists. Page ids are content
    // hashes (item 6): compute the exact id the loop will derive for
    // that chunk (identical at every step — the chunk is full and
    // its content never changes during the turn).
    let mut history = vec![
        Message::system("sys"),
        Message::user("a-question"),
        assistant("a-answer"),
        Message::user("b-question"),
        assistant("b-answer"),
        Message::user("c-question"),
        assistant("c-answer"),
    ];
    let page_chunk = vec![
        assistant("b-answer"),
        Message::user("c-question"),
        assistant("c-answer"),
        Message::user("now page things"),
    ];
    let page_id = crate::paging::PagedHistory::pageify(&page_chunk, 4).pages()[0]
        .id
        .clone();
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cfg = AgentConfig {
        paging_budget: Some(1_000_000),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(PagingScript {
            calls: AtomicUsize::new(0),
            captured: Arc::clone(&captured),
            page_id: page_id.clone(),
        }),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-paging".into(),
    };
    let out = agent
        .run_turn(&mut history, "now page things", &ctx)
        .await
        .expect("turn");
    assert_eq!(
        out.tools_run,
        vec!["memory.page_out".to_owned(), "memory.page_in".to_owned()],
        "both paging tools executed: {out:?}"
    );
    assert!(out.finished_cleanly, "{out:?}");
    let results: Vec<&serde_json::Value> = history
        .iter()
        .filter(|m| m.role == Role::Tool)
        .filter_map(|m| match &m.content[0] {
            ContentPart::ToolResult {
                content,
                is_error: false,
                ..
            } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "both page results are non-error");
    assert_eq!(results[0]["status"], serde_json::json!("out"));
    assert_eq!(results[1]["status"], serde_json::json!("in-context"));
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 3, "three model calls: {seen:?}");
    assert!(
        seen[1].contains(&format!("[page-out: {page_id}")),
        "request after page_out must carry the stub: {}",
        seen[1]
    );
    assert!(
        !seen[2].contains(&format!("[page-out: {page_id}")),
        "request after page_in must be restored verbatim: {}",
        seen[2]
    );
}

#[test]
fn quiet_stop_classification_table() {
    assert!(is_quiet_stop("", &[], false));
    assert!(is_quiet_stop("  \n\t ", &[], false));
    assert!(
        !is_quiet_stop("done", &[], false),
        "substance is no quiet stop"
    );
    assert!(
        !is_quiet_stop("", &["fs.read".to_owned()], false),
        "executed tools are substance"
    );
    assert!(!is_quiet_stop("", &[], true), "cancelled is not quiet");
}

#[test]
fn canonical_arguments_sort_object_keys_recursively() {
    let a = serde_json::json!({"b": 1, "a": {"d": 4, "c": 3}});
    let b = serde_json::json!({"a": {"c": 3, "d": 4}, "b": 1});
    assert_eq!(canonical_arguments(&a), canonical_arguments(&b));
    assert_eq!(
        tool_call_signature("fs.read", &a),
        tool_call_signature("fs.read", &b),
        "key order must not hide a repeat"
    );
    assert_ne!(
        tool_call_signature("fs.read", &a),
        tool_call_signature("fs.write", &b),
        "tool name is part of the signature"
    );
}

#[tokio::test]
async fn quiet_stop_turn_is_not_a_success() {
    // Empty provider reply, no tools, normal stop => quiet_stop.
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("")),
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-quiet".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "do something", &ctx)
        .await
        .expect("turn");
    assert!(
        out.quiet_stop,
        "empty turn must classify as quiet_stop: {out:?}"
    );
    assert!(!out.finished_cleanly, "quiet stop must not count as clean");
    assert!(!out.loop_guard_stopped);
    assert_eq!(out.stop_reason(), "quiet_stop");
}

#[tokio::test]
async fn quiet_stop_pools_as_expel_failure_not_success() {
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(FakeProvider::text_only("   ")), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-quiet-pool".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "fix the flaky test", &ctx)
        .await
        .expect("turn");
    assert!(out.quiet_stop);
    let guard = memory.lock().expect("lock");
    let mut fail_query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    fail_query.tags = vec![primecortex_memory::expel::POOL_FAILURE_TAG.to_owned()];
    let failures = guard.recall_scored(&fail_query, 10).expect("failure pool");
    assert!(
        !failures.is_empty(),
        "quiet stop must pool as ExpeL failure, never success"
    );
    let mut ok_query = primecortex_memory::RecallQuery::at("", chrono::Utc::now().timestamp());
    ok_query.tags = vec![primecortex_memory::expel::POOL_SUCCESS_TAG.to_owned()];
    let successes = guard.recall_scored(&ok_query, 10).expect("success pool");
    assert!(
        successes.is_empty(),
        "quiet stop must not pool a success entry"
    );
    // Reflect label agrees: failure, not success.
    assert_eq!(
        crate::reflect::turn_outcome_label(
            out.finished_cleanly,
            false,
            false,
            false,
            out.tools_run.len(),
            None,
        ),
        "failure"
    );
}

#[test]
fn agent_new_applies_profile_to_registry() {
    let builtins = Arc::new(primecortex_tools::builtin_registry());
    let names = |cfg: AgentConfig| {
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("x")),
            Arc::clone(&builtins),
            cfg,
        );
        let names: Vec<String> = agent
            .tools
            .definitions()
            .iter()
            .map(|d| d.name.clone())
            .collect();
        (agent.profile(), names)
    };
    let (profile, rich_names) = names(AgentConfig::default());
    assert_eq!(profile, HarnessProfile::Rich);
    assert_eq!(rich_names.len(), builtins.definitions().len());

    let (profile, minimal) = names(AgentConfig {
        profile: HarnessProfile::Minimal,
        ..AgentConfig::default()
    });
    assert_eq!(profile, HarnessProfile::Minimal);
    assert_eq!(
        minimal,
        [
            "fs.edit",
            "fs.ls",
            "fs.read",
            "fs.write",
            "git.commit",
            "git.diff",
            "git.status",
            "repo.map",
            "shell.run",
            "web.fetch",
        ]
    );

    let (profile, bash) = names(AgentConfig {
        profile: HarnessProfile::BashOnly,
        ..AgentConfig::default()
    });
    assert_eq!(profile, HarnessProfile::BashOnly);
    assert_eq!(bash, ["shell.run"]);
    // Input registry untouched by construction-time filtering.
    assert!(builtins.contains("code.exec"));
}

// --- pc27: verified sub-trajectory mining (fake providers only) ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_streaming_aborts_turn() {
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

/// Refuses images like a text-only model.
struct BlindProvider {
    calls: Mutex<Vec<bool>>,
}

#[async_trait::async_trait]
impl Provider for BlindProvider {
    fn slug(&self) -> &str {
        "blind"
    }
    fn default_model(&self) -> &str {
        "blind"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let has_image = req
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|p| matches!(p, ContentPart::Media { .. }));
        self.calls.lock().expect("calls").push(has_image);
        if has_image {
            return Err(PrimeCortexError::ProviderDetailed {
                status: Some(404),
                message: "No endpoints found that support image input".into(),
            });
        }
        assert!(
            req.messages
                .iter()
                .any(|m| m.plain_text().contains("cannot see images"))
        );
        FakeProvider::text_only("read it as text").stream(req).await
    }
}

#[tokio::test]
async fn a_model_without_eyes_continues_with_text() {
    let provider = Arc::new(BlindProvider {
        calls: Mutex::new(Vec::new()),
    });
    let agent = Agent::new(
        Arc::clone(&provider) as Arc<dyn Provider>,
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "blind".into(),
    };
    let image = ContentPart::Media {
        mime_type: "image/png".into(),
        data_base64: "QUJD".into(),
        filename: None,
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn_cancellable_with_media(
            &mut history,
            "what is this?",
            vec![image],
            &ctx,
            CancellationToken::new(),
        )
        .await
        .expect("turn");
    assert_eq!(out.text, "read it as text");
    assert_eq!(*provider.calls.lock().expect("calls"), [true, false]);
    assert!(
        history
            .iter()
            .flat_map(|m| &m.content)
            .any(|p| matches!(p, ContentPart::Media { .. })),
        "a later model may still see the image"
    );
}
