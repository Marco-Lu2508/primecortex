//! Agent tests: effect-ledger dispatch behaviour.

use async_trait::async_trait;
use primecortex_tools::builtins::{ReadFileTool, WriteFileTool};
use primecortex_types::Session;
use std::sync::atomic::{AtomicBool, Ordering};

use primecortex_tools::{ToolContext, ToolRegistry};

use super::super::*;

/// Scripted provider: emits exactly one tool call, then plain text.
struct OnceToolProvider {
    done: AtomicBool,
    name: &'static str,
    arguments: serde_json::Value,
}

#[async_trait]
impl Provider for OnceToolProvider {
    fn slug(&self) -> &str {
        "ledger-once"
    }
    fn default_model(&self) -> &str {
        "ledger-once-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let events = if self.done.swap(true, Ordering::SeqCst) {
            vec![Ok(ProviderEvent::TextDelta("done".to_owned()))]
        } else {
            vec![Ok(ProviderEvent::ToolCall(
                primecortex_provider::ToolCallRequest {
                    id: "c1".to_owned(),
                    name: self.name.to_owned(),
                    arguments: self.arguments.clone(),
                },
            ))]
        };
        let mut events = events;
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn ledger_temp_dir(tag: &str) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pc-ledger-agent-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.canonicalize().expect("canonical")
}

struct Fixture {
    agent: Agent,
    ctx: ToolContext,
    store: Arc<crate::session_store::SessionStore>,
    session: Session,
    dir: std::path::PathBuf,
}

fn fixture(tag: &str, tool: &str, arguments: serde_json::Value, enabled: bool) -> Fixture {
    let dir = ledger_temp_dir(tag);
    std::fs::write(dir.join("note.txt"), "before").expect("seed");
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("store"));
    let session = Session::new_draft("fake", "fake-model", "/tmp");
    store.save(&session, &[]).expect("save session");
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(WriteFileTool));
    reg.register(Arc::new(ReadFileTool));
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        effect_ledger_enabled: enabled,
        ..AgentConfig::default()
    };
    let provider = OnceToolProvider {
        done: AtomicBool::new(false),
        name: tool_name(tool),
        arguments,
    };
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), cfg);
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: session.id.to_string(),
    };
    Fixture {
        agent,
        ctx,
        store,
        session,
        dir,
    }
}

// `OnceToolProvider` stores a &'static name; map the two test tools.
fn tool_name(name: &str) -> &'static str {
    match name {
        "fs.write" => "fs.write",
        "fs.read" => "fs.read",
        other => panic!("unknown test tool {other}"),
    }
}

fn write_args() -> serde_json::Value {
    serde_json::json!({ "path": "note.txt", "content": "after" })
}

fn tool_results(history: &[Message]) -> Vec<(bool, String)> {
    history
        .iter()
        .filter_map(|m| match &m.content.first() {
            Some(ContentPart::ToolResult {
                is_error, content, ..
            }) => Some((*is_error, content.to_string())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn mutating_dispatch_is_ledgered_pending_to_completed() {
    let fx = fixture("completed", "fs.write", write_args(), true);
    let mut history = Vec::new();
    fx.agent
        .run_turn(&mut history, "write it", &fx.ctx)
        .await
        .expect("turn");
    assert_eq!(
        std::fs::read_to_string(fx.dir.join("note.txt")).expect("read"),
        "after"
    );
    let results = tool_results(&history);
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "tool result must not be an error");

    let entries = fx.store.ledger_entries(fx.session.id, 10).expect("entries");
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e.tool, "fs.write");
    assert_eq!(e.status, "completed");
    assert_eq!(e.effect_key, format!("{}:1:0", fx.session.id));
    assert_eq!(e.turn_index, 1);
    assert!(e.result_hash.is_some());
    assert_eq!(e.args_hash.len(), 64);
    let report = fx.store.ledger_verify(fx.session.id).expect("verify");
    assert!(report.chain_ok && report.checked == 1 && report.pending_seqs.is_empty());
    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[tokio::test]
async fn preseeded_pending_blocks_retry_and_stays_flagged() {
    // Kill-9 simulation: a previous process logged the pending
    // row for this exact deterministic effect key and died before
    // finalizing (maybe before/during execution — unknowable).
    let fx = fixture("kill9", "fs.write", write_args(), true);
    let key = format!("{}:1:0", fx.session.id);
    let (seeded, created) = fx
        .store
        .ledger_begin(
            &fx.session.id.to_string(),
            1,
            &key,
            "fs.write",
            &crate::session_store::ledger_text_hash("seed-args"),
        )
        .expect("seed pending");
    assert!(created);

    let mut history = Vec::new();
    fx.agent
        .run_turn(&mut history, "write it", &fx.ctx)
        .await
        .expect("turn");
    assert_eq!(
        std::fs::read_to_string(fx.dir.join("note.txt")).expect("read"),
        "before",
        "a recorded-but-unfinalized effect must never re-execute"
    );
    let results = tool_results(&history);
    assert_eq!(results.len(), 1);
    assert!(results[0].0, "blocked tool must surface as an error result");
    assert!(
        results[0].1.contains("already recorded"),
        "error must name the ledger refusal: {}",
        results[0].1
    );
    let entries = fx.store.ledger_entries(fx.session.id, 10).expect("entries");
    assert_eq!(entries.len(), 1, "retry must not append a second row");
    assert_eq!(entries[0].status, "pending");
    let report = fx.store.ledger_verify(fx.session.id).expect("verify");
    assert!(report.chain_ok, "pending alone does not break the chain");
    assert_eq!(report.pending_seqs, vec![seeded.seq]);
    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[tokio::test]
async fn failing_mutating_tool_is_ledgered_as_failed() {
    let fx = fixture(
        "failed",
        "fs.write",
        serde_json::json!({ "path": "adir", "content": "x" }),
        true,
    );
    std::fs::create_dir(fx.dir.join("adir")).expect("adir");
    let mut history = Vec::new();
    fx.agent
        .run_turn(&mut history, "write it", &fx.ctx)
        .await
        .expect("turn");
    let entries = fx.store.ledger_entries(fx.session.id, 10).expect("entries");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].status, "failed");
    assert!(entries[0].result_hash.is_some());
    let report = fx.store.ledger_verify(fx.session.id).expect("verify");
    assert!(report.chain_ok && report.pending_seqs.is_empty());
    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[tokio::test]
async fn opt_out_and_readonly_tools_leave_no_ledger_rows() {
    // cfg opt-out: tool runs, nothing is ledgered.
    let fx = fixture("optout", "fs.write", write_args(), false);
    let mut history = Vec::new();
    fx.agent
        .run_turn(&mut history, "write it", &fx.ctx)
        .await
        .expect("turn");
    assert_eq!(
        std::fs::read_to_string(fx.dir.join("note.txt")).expect("read"),
        "after",
        "opt-out must not block the tool"
    );
    assert!(
        fx.store
            .ledger_entries(fx.session.id, 10)
            .expect("entries")
            .is_empty()
    );
    let _ = std::fs::remove_dir_all(&fx.dir);

    // Read-only tool: dispatched normally, never ledgered.
    let fx = fixture(
        "readonly",
        "fs.read",
        serde_json::json!({ "path": "note.txt" }),
        true,
    );
    let mut history = Vec::new();
    fx.agent
        .run_turn(&mut history, "read it", &fx.ctx)
        .await
        .expect("turn");
    let results = tool_results(&history);
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "read must succeed: {}", results[0].1);
    assert!(
        fx.store
            .ledger_entries(fx.session.id, 10)
            .expect("entries")
            .is_empty(),
        "read-only tools are outside the ledger scope"
    );
    let _ = std::fs::remove_dir_all(&fx.dir);
}

#[tokio::test]
async fn no_store_attached_means_no_ledger_but_tool_runs() {
    // Ephemeral embedding (no SessionStore): nothing durable to
    // log into — the tool still runs (documented ledger-off case).
    let dir = ledger_temp_dir("nostore");
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(WriteFileTool));
    let provider = OnceToolProvider {
        done: AtomicBool::new(false),
        name: "fs.write",
        arguments: write_args(),
    };
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-no-store".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "write it", &ctx)
        .await
        .expect("turn");
    assert_eq!(
        std::fs::read_to_string(dir.join("note.txt")).expect("read"),
        "after"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --- pc16: side-call routing (Masterplan 2.3, fake counting only) ---
// (in this module: the `tests` module helpers above are not in
// scope here, so the counting fake is local and the scripted
// worker-side provider is this module's `OnceToolProvider`.)

use std::sync::Mutex;

/// Counting fake for side-call routing assertions: answers every
/// call with the same scripted text and records the call count.
struct SideCountingProvider {
    text: String,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for SideCountingProvider {
    fn slug(&self) -> &str {
        "side-counting-fake"
    }
    fn default_model(&self) -> &str {
        "side-counting-fake-model"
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

/// Count profile-fact rows (local copy of the `tests`-module
/// helper, which is not visible from this module).
fn side_profile_row_count(memory: &Arc<Mutex<primecortex_memory::MemoryStore>>) -> usize {
    memory
        .lock()
        .expect("lock")
        .recall("", 100)
        .expect("recall")
        .iter()
        .filter(|e| e.tags.iter().any(|t| t == crate::profile::PROFILE_TAG))
        .count()
}

#[tokio::test]
async fn side_provider_takes_reflection_and_profile_reviewer_without_it() {
    use std::sync::atomic::Ordering::SeqCst;
    // Scripted reply parseable as one profile fact; the reflector
    // simply stores it as reflection text (content irrelevant).
    let fact_reply = "[{\"kind\":\"fact\",\"text\":\"Host Side betreibt Stack Side\",\
                      \"importance\":9}]"
        .to_owned();
    // Part A (side provider set — the `PRIMECORTEX_SIDE_MODEL` wiring
    // outcome in `attach_learning`): a tool-error turn fires the
    // Reflector AND (nudge interval 0) the ProfileExtractor; both
    // must land on the SIDE provider, the Reviewer stays at zero.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer = Arc::new(SideCountingProvider {
        text: "REVIEWER-SHOULD-NOT-RUN".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let side = Arc::new(SideCountingProvider {
        text: fact_reply.clone(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        reflector_provider: Some(reviewer.clone()),
        side_provider: Some(side.clone()),
        profile_store: Some(Arc::clone(&memory)),
        profile_nudge_interval: 0,
        ..AgentConfig::default()
    };
    let provider = OnceToolProvider {
        done: AtomicBool::new(false),
        name: "nope.tool",
        arguments: serde_json::json!({}),
    };
    let agent = Agent::new(Arc::new(provider), Arc::new(ToolRegistry::new()), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-side-routing".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "no, Host Side betreibt Stack Side", &ctx)
        .await
        .expect("turn");
    assert!(
        side.calls.load(SeqCst) >= 2,
        "side provider must serve reflector + profile (>=2), got {}",
        side.calls.load(SeqCst)
    );
    assert_eq!(
        reviewer.calls.load(SeqCst),
        0,
        "reviewer must stay untouched while a side provider is set"
    );
    assert!(
        side_profile_row_count(&memory) >= 1,
        "profile fact from the side provider must persist"
    );

    // Part B (no side provider — env unset): identical turn, both
    // side-calls go to the Reviewer exactly as before.
    let store2 =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let memory2 = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let reviewer2 = Arc::new(SideCountingProvider {
        text: fact_reply,
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store2)),
        reflector_provider: Some(reviewer2.clone()),
        profile_store: Some(Arc::clone(&memory2)),
        profile_nudge_interval: 0,
        ..AgentConfig::default()
    };
    let provider = OnceToolProvider {
        done: AtomicBool::new(false),
        name: "nope.tool",
        arguments: serde_json::json!({}),
    };
    let agent = Agent::new(Arc::new(provider), Arc::new(ToolRegistry::new()), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-no-side-routing".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "no, Host Side betreibt Stack Side", &ctx)
        .await
        .expect("turn");
    assert!(
        reviewer2.calls.load(SeqCst) >= 2,
        "without a side provider the reviewer serves both calls, got {}",
        reviewer2.calls.load(SeqCst)
    );
    assert!(side_profile_row_count(&memory2) >= 1);
}

#[tokio::test]
async fn side_provider_routes_compaction_when_compactor_attached() {
    use std::sync::atomic::Ordering::SeqCst;
    // Attached Compactor chain counts on its own fake; the side
    // provider must take the summarization call instead. Without
    // `side_provider` the existing compactor-service test covers
    // the unchanged Compactor-role path.
    let compactor_fake = Arc::new(SideCountingProvider {
        text: "compactor-role summary".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let side = Arc::new(SideCountingProvider {
        text: "side summary".to_owned(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let compactor = Arc::new(crate::Compactor::with_providers(
        vec![compactor_fake.clone()],
        crate::CompactionConfig::with_budget(200, 4),
    ));
    let cfg = AgentConfig {
        side_provider: Some(side.clone()),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(primecortex_provider::fake::FakeProvider::text_only("done")),
        Arc::new(ToolRegistry::new()),
        cfg,
    )
    .with_compactor(compactor);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-side-compaction".into(),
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
    let prefix_before = history[0].plain_text();
    let out = agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "done");
    assert!(
        side.calls.load(SeqCst) >= 1,
        "side provider must summarize, got {}",
        side.calls.load(SeqCst)
    );
    assert_eq!(
        compactor_fake.calls.load(SeqCst),
        0,
        "attached compactor chain must stay untouched while side provider is set"
    );
    let joined = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("side summary"), "{joined}");
    assert!(
        joined.contains("compacted summary of earlier conversation"),
        "{joined}"
    );
    // Prefix unchanged by the routed compaction.
    assert_eq!(history[0].plain_text(), prefix_before);
    assert_eq!(history[0].role, Role::System);
}

#[tokio::test]
async fn mid_turn_lessons_stay_append_only_for_prompt_cache() {
    #[derive(Default)]
    struct RecordingProvider {
        requests: std::sync::Mutex<Vec<CompletionRequest>>,
        step: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for RecordingProvider {
        fn slug(&self) -> &str {
            "recording"
        }
        fn default_model(&self) -> &str {
            "recording-model"
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>,
            >,
        > {
            self.requests.lock().unwrap().push(req);
            let idx = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let events: Vec<primecortex_types::Result<ProviderEvent>> = match idx {
                0 => vec![
                    Ok(ProviderEvent::ToolCall(
                        primecortex_provider::ToolCallRequest {
                            id: "c1".into(),
                            name: "fs.read".into(),
                            arguments: serde_json::json!({"path": "crates/foo/widget.rs"}),
                        },
                    )),
                    Ok(ProviderEvent::Done {
                        finish_reason: "tool_calls".into(),
                        prompt_tokens: Some(10),
                        completion_tokens: Some(5),
                    }),
                ],
                1 => vec![
                    Ok(ProviderEvent::ToolCall(
                        primecortex_provider::ToolCallRequest {
                            id: "c2".into(),
                            name: "fs.read".into(),
                            arguments: serde_json::json!({"path": "crates/foo/widget.rs"}),
                        },
                    )),
                    Ok(ProviderEvent::Done {
                        finish_reason: "tool_calls".into(),
                        prompt_tokens: Some(12),
                        completion_tokens: Some(5),
                    }),
                ],
                _ => vec![
                    Ok(ProviderEvent::TextDelta("done".into())),
                    Ok(ProviderEvent::Done {
                        finish_reason: "stop".into(),
                        prompt_tokens: Some(14),
                        completion_tokens: Some(2),
                    }),
                ],
            };
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    let dir = std::env::temp_dir().join(format!("pc-append-only-cache-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("crates/foo")).unwrap();
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget").unwrap();
    let store = Arc::new(crate::session_store::SessionStore::in_memory().unwrap());
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().unwrap(),
    ));
    {
        let guard = memory.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut lesson = primecortex_memory::Lesson::new(
            "CACHEMARKER crates/foo/widget.rs: check widget invariant".to_owned(),
            primecortex_memory::LessonProvenance::verified(
                "seed".to_owned(),
                "seed".to_owned(),
                now,
            ),
        );
        lesson.scope_glob = "crates/foo/**".to_owned();
        lesson.trigger = primecortex_memory::LessonTrigger::FirstTouch;
        lesson.force = true;
        guard.upsert_lesson(&lesson).unwrap();
    }
    let provider = Arc::new(RecordingProvider::default());
    let cfg = AgentConfig {
        reflections: Some(store),
        profile_store: Some(memory),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        provider.clone(),
        Arc::new(primecortex_tools::builtin_registry()),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-append-only".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "check widget", &ctx)
        .await
        .unwrap();
    assert!(out.finished_cleanly);
    let reqs = provider.requests.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    // Turn-start User[0] must remain 100% byte-identical across all 3 steps!
    assert_eq!(reqs[0].messages[0], reqs[1].messages[0]);
    assert_eq!(reqs[1].messages[0], reqs[2].messages[0]);
    // Step 2 must carry the FirstTouch lesson attached to Tool[0], NOT User[0]!
    let step1_joined: String = reqs[1]
        .messages
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(step1_joined.contains("CACHEMARKER"), "{step1_joined}");
    assert!(!reqs[1].messages[0].plain_text().contains("CACHEMARKER"));
    // Prefix up to step 1's last message must stay byte-identical in step 2!
    assert_eq!(
        reqs[1].messages[..reqs[1].messages.len()],
        reqs[2].messages[..reqs[1].messages.len()]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn streaming_readonly_tool_predispatch_starts_before_stream_done() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct SlowReadTool {
        started: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl primecortex_tools::Tool for SlowReadTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                // Allowlisted speculative name (T7B item 4): the
                // pre-dispatch timing assertion needs a tool the
                // allowlist admits.
                name: "fs.read".into(),
                description: "read-only test tool".into(),
                parameters: serde_json::json!({"type": "object"}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _args: serde_json::Value,
        ) -> primecortex_types::Result<primecortex_types::ToolOutput> {
            self.started.store(true, Ordering::SeqCst);
            Ok(primecortex_types::ToolOutput::ok(
                serde_json::json!({"ok": true}),
            ))
        }
    }
    struct StreamingGapProvider {
        step: std::sync::atomic::AtomicUsize,
        tool_started_during_stream: Arc<AtomicBool>,
        observed_started_mid_stream: Arc<AtomicBool>,
    }
    #[async_trait::async_trait]
    impl Provider for StreamingGapProvider {
        fn slug(&self) -> &str {
            "streaming-gap"
        }
        fn default_model(&self) -> &str {
            "streaming-gap-model"
        }
        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>,
            >,
        > {
            let s = self.step.fetch_add(1, Ordering::SeqCst);
            let flag = Arc::clone(&self.tool_started_during_stream);
            let obs = Arc::clone(&self.observed_started_mid_stream);
            if s == 0 {
                let stream = futures::stream::unfold(0u8, move |stage| {
                    let flag = Arc::clone(&flag);
                    let obs = Arc::clone(&obs);
                    async move {
                        match stage {
                            0 => Some((
                                Ok(ProviderEvent::ToolCall(
                                    primecortex_provider::ToolCallRequest {
                                        id: "t1".into(),
                                        name: "fs.read".into(),
                                        arguments: serde_json::json!({}),
                                    },
                                )),
                                1,
                            )),
                            1 => {
                                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                                if flag.load(Ordering::SeqCst) {
                                    obs.store(true, Ordering::SeqCst);
                                }
                                Some((
                                    Ok(ProviderEvent::Done {
                                        finish_reason: "tool_calls".into(),
                                        prompt_tokens: Some(5),
                                        completion_tokens: Some(3),
                                    }),
                                    2,
                                ))
                            }
                            _ => None,
                        }
                    }
                });
                Ok(Box::pin(stream))
            } else {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(ProviderEvent::TextDelta("finished".into())),
                    Ok(ProviderEvent::Done {
                        finish_reason: "stop".into(),
                        prompt_tokens: Some(5),
                        completion_tokens: Some(2),
                    }),
                ])))
            }
        }
    }

    let started = Arc::new(AtomicBool::new(false));
    let observed = Arc::new(AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SlowReadTool {
        started: Arc::clone(&started),
    }));
    let provider = Arc::new(StreamingGapProvider {
        step: std::sync::atomic::AtomicUsize::new(0),
        tool_started_during_stream: started,
        observed_started_mid_stream: Arc::clone(&observed),
    });
    let agent = Agent::new(provider, Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-predispatch".into(),
    };
    let mut history = Vec::new();
    let out = agent.run_turn(&mut history, "go", &ctx).await.unwrap();
    assert!(out.finished_cleanly);
    assert_eq!(out.tools_run, vec!["fs.read".to_owned()]);
    assert!(
        observed.load(Ordering::SeqCst),
        "read-only tool must pre-dispatch while stream is still open"
    );
}
