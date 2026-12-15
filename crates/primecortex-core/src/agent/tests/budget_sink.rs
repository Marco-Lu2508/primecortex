//! Agent tests: token budgets (T7B item 2) and sink-error handling
//! (item 10). Fake providers only; token counts are scripted.

use async_trait::async_trait;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use primecortex_tools::ToolContext;

use super::super::*;
use super::common::*;

/// Captured `(max_tokens, reasoning_effort)` pairs per request.
type CapturedRequests = Arc<Mutex<Vec<(Option<u32>, String)>>>;

/// Every call reports 100 prompt + 50 completion tokens (150 total)
/// and either asks for `fs.read` or answers with text.
struct UsageScript {
    calls: AtomicUsize,
    tool_calls: bool,
    captured: CapturedRequests,
}

#[async_trait]
impl Provider for UsageScript {
    fn slug(&self) -> &str {
        "usage-script"
    }
    fn default_model(&self) -> &str {
        "usage-script-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        if let Ok(mut g) = self.captured.lock() {
            g.push((req.max_tokens, req.reasoning_effort.clone()));
        }
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut events = Vec::new();
        if self.tool_calls {
            events.push(Ok(ProviderEvent::ToolCall(call_req(
                &format!("u{n}"),
                "fs.read",
                serde_json::json!({"path": "missing.txt"}),
            ))));
        } else {
            events.push(Ok(ProviderEvent::TextDelta("ok".to_owned())));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: if self.tool_calls {
                "tool_calls".to_owned()
            } else {
                "stop".to_owned()
            },
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn usage_agent(tool_calls: bool, cfg: AgentConfig) -> (Agent, Arc<UsageScript>, CapturedRequests) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(UsageScript {
        calls: AtomicUsize::new(0),
        tool_calls,
        captured: Arc::clone(&captured),
    });
    let agent = Agent::new(Arc::clone(&provider) as Arc<dyn Provider>, registry(), cfg);
    (agent, provider, captured)
}

fn ctx() -> ToolContext {
    ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-budget".into(),
    }
}

#[tokio::test]
async fn turn_budget_stops_cleanly_and_never_reports_success() {
    // 150 tokens/call; cap 200 -> call 1 ok (150), call 2 exceeds (300).
    let cfg = AgentConfig {
        budget: AgentBudget {
            max_turn_tokens: Some(200),
            max_session_tokens: None,
        },
        ..AgentConfig::default()
    };
    let (agent, provider, _captured) = usage_agent(true, cfg);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(out.budget_exhausted, "{out:?}");
    assert!(!out.finished_cleanly, "budget stop is never success");
    assert_eq!(out.stop_reason(), "budget_exhausted");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2, "two model calls");
    assert_eq!(out.tools_run.len(), 1, "only the first call dispatched");
    // The exceeding step's call is closed honestly, not dangling.
    let results = tool_results(&history);
    assert_eq!(
        results.len(),
        2,
        "one executed + one budget-closed: {results:?}"
    );
    assert!(
        results[1].1.contains("budget exhausted"),
        "{}",
        results[1].1
    );
}

#[tokio::test]
async fn session_budget_spans_turns_and_blocks_the_second() {
    // 150 tokens/turn; session cap 200 -> turn 1 clean, turn 2 exceeds.
    let cfg = AgentConfig {
        budget: AgentBudget {
            max_turn_tokens: None,
            max_session_tokens: Some(200),
        },
        ..AgentConfig::default()
    };
    let (agent, provider, _captured) = usage_agent(false, cfg);
    let mut history = Vec::new();
    let first = agent
        .run_turn(&mut history, "one", &ctx())
        .await
        .expect("first turn");
    assert!(first.finished_cleanly, "{first:?}");
    assert!(!first.budget_exhausted);
    assert_eq!(agent.session_usage().total(), 150);

    let second = agent
        .run_turn(&mut history, "two", &ctx())
        .await
        .expect("second turn");
    assert!(second.budget_exhausted, "{second:?}");
    assert!(!second.finished_cleanly);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(agent.session_usage().total(), 300);
}

#[tokio::test]
async fn session_usage_folds_even_without_any_cap_configured() {
    // CORE-11 regression: with no budget cap configured,
    // `record_turn_usage` folded nothing and `session_usage()`
    // stayed 0 forever. The ledger must always accumulate.
    let (agent, _provider, _captured) = usage_agent(false, AgentConfig::default());
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "one", &ctx())
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert_eq!(
        agent.session_usage().total(),
        150,
        "uncapped ledger still records provider usage"
    );
}

#[tokio::test]
async fn max_output_tokens_and_reasoning_effort_reach_the_request() {
    let cfg = AgentConfig {
        max_output_tokens: Some(777),
        reasoning_effort: "max".to_owned(),
        ..AgentConfig::default()
    };
    let (agent, _provider, captured) = usage_agent(false, cfg);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(out.finished_cleanly);
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen, vec![(Some(777), "max".to_owned())]);
}

struct FailingSink;
impl SessionSink for FailingSink {
    fn on_turn(
        &self,
        _session_id: primecortex_types::SessionId,
        _history: &[Message],
        _steps: usize,
    ) -> Result<()> {
        Err(primecortex_types::PrimeCortexError::Provider(
            "sink unavailable".to_owned(),
        ))
    }
}

struct OkSink;
impl SessionSink for OkSink {
    fn on_turn(
        &self,
        _session_id: primecortex_types::SessionId,
        _history: &[Message],
        _steps: usize,
    ) -> Result<()> {
        Ok(())
    }
}

/// Provider capturing the joined request messages of every call.
struct CaptureMessages {
    captured: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Provider for CaptureMessages {
    fn slug(&self) -> &str {
        "capture-messages"
    }
    fn default_model(&self) -> &str {
        "capture-messages-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let joined: String = req
            .messages
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        if let Ok(mut g) = self.captured.lock() {
            g.push(joined);
        }
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(ProviderEvent::TextDelta("done".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ])))
    }
}

#[tokio::test]
async fn paging_runs_after_compaction_on_the_same_history() {
    // Item 6 regression: paging used to render a stale
    // pre-compaction clone, so the first request carried the folded
    // middle verbatim and no summary. Now compaction folds first
    // and paging renders that same history.
    let filler = "wort ".repeat(30);
    let mut history = vec![Message::system("Du bist PrimeCortex.")];
    for i in 0..10 {
        let user_text = if i == 2 {
            format!("turn {i} MIDDLE-MARKER-OLD {filler}")
        } else {
            format!("turn {i} {filler}")
        };
        history.push(Message::user(user_text));
        history.push(Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: format!("antwort {i} {filler}"),
            }],
        });
    }
    let captured = Arc::new(Mutex::new(Vec::new()));
    let compaction_cfg = crate::CompactionConfig::with_budget(200, 4);
    let compactor = Arc::new(crate::Compactor::with_providers(
        vec![Arc::new(
            primecortex_provider::fake::FakeProvider::text_only("folded summary text"),
        )],
        compaction_cfg.clone(),
    ));
    let cfg = AgentConfig {
        compaction: compaction_cfg,
        paging_budget: Some(1_000_000),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(CaptureMessages {
            captured: Arc::clone(&captured),
        }),
        registry(),
        cfg,
    )
    .with_compactor(compactor);
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 1, "one model call: {seen:?}");
    assert!(
        seen[0].contains("folded summary text"),
        "request must carry the compaction summary: {}",
        seen[0]
    );
    assert!(
        !seen[0].contains("MIDDLE-MARKER-OLD"),
        "folded middle must not ride along stale: {}",
        seen[0]
    );
    assert!(seen[0].contains("turn 9"), "newest turn verbatim");
}

#[tokio::test]
async fn sink_error_flags_persist_error_without_discarding_the_turn() {
    let provider: Arc<dyn Provider> =
        Arc::new(primecortex_provider::fake::FakeProvider::text_only("done"));
    let agent =
        Agent::new(provider, registry(), AgentConfig::default()).with_sink(Arc::new(FailingSink));
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("sink error must not discard a successful turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(out.persist_error, "{out:?}");
    assert_eq!(out.text, "done");

    let provider: Arc<dyn Provider> =
        Arc::new(primecortex_provider::fake::FakeProvider::text_only("done"));
    let agent =
        Agent::new(provider, registry(), AgentConfig::default()).with_sink(Arc::new(OkSink));
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(out.finished_cleanly);
    assert!(!out.persist_error);
}
