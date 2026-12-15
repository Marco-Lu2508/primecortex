//! Agent tests: parallel_security.

use crate::Guardrails;
use async_trait::async_trait;
use std::sync::Mutex;

use primecortex_tools::{ToolContext, ToolRegistry};
use tokio_util::sync::CancellationToken;

use super::super::*;

use super::common::*;

pub(super) fn cfg_with_trifecta(mode: crate::guardrails::TrifectaMode) -> AgentConfig {
    AgentConfig {
        guardrails: Guardrails {
            trifecta: mode,
            ..Guardrails::default()
        },
        ..AgentConfig::default()
    }
}

/// Provider replaying one whole batch of tool calls per round
/// (empty round = plain text finish).
pub(super) struct BatchScriptProvider {
    pub(super) rounds:
        Mutex<std::collections::VecDeque<Vec<primecortex_provider::ToolCallRequest>>>,
}

#[async_trait]
impl Provider for BatchScriptProvider {
    fn slug(&self) -> &str {
        "batch-scripted"
    }
    fn default_model(&self) -> &str {
        "batch-scripted-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let batch = self
            .rounds
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_default();
        let mut events = Vec::new();
        if batch.is_empty() {
            events.push(Ok(ProviderEvent::TextDelta("after".to_owned())));
        }
        for call in &batch {
            events.push(Ok(ProviderEvent::ToolCall(call.clone())));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

pub(super) fn batch_scripted(
    rounds: Vec<Vec<primecortex_provider::ToolCallRequest>>,
) -> BatchScriptProvider {
    BatchScriptProvider {
        rounds: Mutex::new(rounds.into_iter().collect()),
    }
}

/// Mutating stub: must always run on the serial path.
pub(super) struct StubWriteTool {
    pub(super) log: SharedLog,
}

#[async_trait]
impl primecortex_tools::Tool for StubWriteTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "stub.write".to_owned(),
            description: "fake write".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: true,
        }
    }
    async fn run(
        &self,
        _ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<primecortex_types::ToolOutput> {
        let tag = arguments
            .get("tag")
            .and_then(|v| v.as_str())
            .unwrap_or("?")
            .to_owned();
        self.log.lock().expect("log").push(format!("{tag}:start"));
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        self.log.lock().expect("log").push(format!("{tag}:end"));
        Ok(primecortex_types::ToolOutput::ok(
            serde_json::json!({ "tag": tag }),
        ))
    }
}

pub(super) fn sleepy_read_setup() -> (SharedLog, SharedCount, SharedCount, SleepyReadTool) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let max_inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let tool = SleepyReadTool {
        log: Arc::clone(&log),
        inflight: Arc::clone(&inflight),
        max_inflight: Arc::clone(&max_inflight),
        cancel_token: None,
        cancel_after_ms: 0,
    };
    (log, inflight, max_inflight, tool)
}

pub(super) fn tool_result_ids(history: &[Message]) -> Vec<(String, bool, String)> {
    history
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| match &m.content[0] {
            ContentPart::ToolResult {
                tool_call_id,
                is_error,
                content,
                ..
            } => (tool_call_id.clone(), *is_error, content.to_string()),
            other => panic!("expected tool result, got {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn trifecta_block_refuses_egress_after_untrusted_result() {
    use std::sync::atomic::Ordering;
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req("c1", "web.fetch", serde_json::json!({}))),
            Some(call_req("c2", "web.search", serde_json::json!({}))),
        ])),
        security_registry(),
        cfg_with_trifecta(crate::guardrails::TrifectaMode::Block),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-tri-block".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "summarize then send", &ctx)
        .await
        .expect("turn");
    let results = tool_results(&history);
    assert_eq!(results.len(), 2, "{results:?}");
    // First result ran and carries the provenance marker.
    assert!(!results[0].0, "web.fetch must run: {}", results[0].1);
    assert!(
        results[0].1.contains("_provenance"),
        "marker: {}",
        results[0].1
    );
    // Egress refused by policy before any approval path.
    assert!(results[1].0, "egress must be an error: {}", results[1].1);
    assert!(
        results[1].1.contains("lethal-trifecta"),
        "trifecta reason: {}",
        results[1].1
    );
    let _ = Ordering::SeqCst;
}

#[tokio::test]
async fn trifecta_confirm_asks_human_for_egress_after_untrusted_result() {
    use std::sync::atomic::Ordering;
    let (approver, calls) = counting_approver(false);
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req("c1", "web.fetch", serde_json::json!({}))),
            Some(call_req("c2", "web.search", serde_json::json!({}))),
        ])),
        security_registry(),
        cfg_with_trifecta(crate::guardrails::TrifectaMode::Confirm),
    )
    .with_approver(approver);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-tri-confirm".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "summarize then send", &ctx)
        .await
        .expect("turn");
    let results = tool_results(&history);
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(!results[0].0, "first fetch runs: {}", results[0].1);
    assert!(results[1].0, "denied egress is error: {}", results[1].1);
    assert!(
        results[1].1.contains("not approved"),
        "human gate path: {}",
        results[1].1
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "exactly the egress call asked a human"
    );
}

// --- pc13: parallel read-only dispatch (Masterplan 1.5) ---

#[tokio::test]
async fn parallel_read_batch_runs_concurrently_and_preserves_order() {
    use std::sync::atomic::Ordering;
    let (_log, _inflight, max_inflight, read_tool) = sleepy_read_setup();
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(read_tool));
    // Decreasing sleeps: completion order would be c,b,a — the
    // history must still be a,b,c (original batch order).
    let provider = batch_scripted(vec![
        vec![
            call_req(
                "r1",
                "stub.read",
                serde_json::json!({ "tag": "a", "sleep_ms": 300 }),
            ),
            call_req(
                "r2",
                "stub.read",
                serde_json::json!({ "tag": "b", "sleep_ms": 200 }),
            ),
            call_req(
                "r3",
                "stub.read",
                serde_json::json!({ "tag": "c", "sleep_ms": 100 }),
            ),
        ],
        vec![],
    ]);
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-parallel".into(),
    };
    let mut history = Vec::new();
    let started = std::time::Instant::now();
    let out = agent
        .run_turn(&mut history, "read three", &ctx)
        .await
        .expect("turn");
    let elapsed = started.elapsed();
    // Parallelism proof 1: peak concurrency > 1.
    assert!(
        max_inflight.load(Ordering::SeqCst) >= 2,
        "reads must overlap, max={}",
        max_inflight.load(Ordering::SeqCst)
    );
    // Parallelism proof 2: wall well below the serial sum
    // (300+200+100=600ms); generous tolerance for loaded hosts.
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "wall {elapsed:?} must beat serial sum 600ms"
    );
    let results = tool_result_ids(&history);
    assert_eq!(results.len(), 3, "{results:?}");
    let ids: Vec<&str> = results.iter().map(|(id, ..)| id.as_str()).collect();
    assert_eq!(ids, vec!["r1", "r2", "r3"], "original batch order");
    assert!(
        results.iter().all(|(_, is_error, _)| !is_error),
        "{results:?}"
    );
    assert!(
        results[0].2.contains("\"a\"")
            && results[1].2.contains("\"b\"")
            && results[2].2.contains("\"c\""),
        "{results:?}"
    );
    assert_eq!(out.tools_run, vec!["stub.read".to_owned(); 3]);
    assert!(out.finished_cleanly, "{out:?}");
}

#[tokio::test]
async fn mixed_batch_write_runs_serially_after_parallel_reads() {
    use std::sync::atomic::Ordering;
    let (log, _inflight, max_inflight, read_tool) = sleepy_read_setup();
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(read_tool));
    reg.register(Arc::new(StubWriteTool {
        log: Arc::clone(&log),
    }));
    let provider = batch_scripted(vec![
        vec![
            call_req(
                "r1",
                "stub.read",
                serde_json::json!({ "tag": "a", "sleep_ms": 120 }),
            ),
            call_req(
                "r2",
                "stub.read",
                serde_json::json!({ "tag": "b", "sleep_ms": 120 }),
            ),
            call_req("w1", "stub.write", serde_json::json!({ "tag": "w" })),
        ],
        vec![],
    ]);
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-mixed".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read then write", &ctx)
        .await
        .expect("turn");
    let results = tool_result_ids(&history);
    let ids: Vec<&str> = results.iter().map(|(id, ..)| id.as_str()).collect();
    assert_eq!(ids, vec!["r1", "r2", "w1"], "batch order preserved");
    assert_eq!(
        out.tools_run,
        vec![
            "stub.read".to_owned(),
            "stub.read".to_owned(),
            "stub.write".to_owned()
        ]
    );
    assert!(
        max_inflight.load(Ordering::SeqCst) >= 2,
        "reads overlapped before the serial write"
    );
    let log = log.lock().expect("log");
    let pos = |s: &str| log.iter().position(|e| e == s).expect(s);
    assert!(
        pos("w:start") > pos("a:end") && pos("w:start") > pos("b:end"),
        "write must start only after both reads finished: {log:?}"
    );
}

#[tokio::test]
async fn cancel_during_parallel_reads_closes_every_call_honestly() {
    let token = CancellationToken::new();
    let (log, inflight, max_inflight, mut read_tool) = sleepy_read_setup();
    read_tool.cancel_token = Some(token.clone());
    read_tool.cancel_after_ms = 100;
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(read_tool));
    let provider = batch_scripted(vec![vec![
        call_req(
            "r1",
            "stub.read",
            serde_json::json!({ "tag": "a", "sleep_ms": 5000 }),
        ),
        call_req(
            "r2",
            "stub.read",
            serde_json::json!({ "tag": "b", "sleep_ms": 5000 }),
        ),
        call_req(
            "r3",
            "stub.read",
            serde_json::json!({ "tag": "c", "sleep_ms": 5000 }),
        ),
    ]]);
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-cancel".into(),
    };
    let mut history = Vec::new();
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        agent.run_turn_cancellable(&mut history, "read three", &ctx, token),
    )
    .await
    .expect("turn must end promptly after cancel, not after 5s sleeps")
    .expect("turn");
    assert!(out.cancelled, "{out:?}");
    assert!(!out.finished_cleanly, "{out:?}");
    // No corpses: every assistant tool call has exactly one
    // result, in batch order, and every result is a cancel error.
    let call_ids: Vec<String> = history
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|p| match p {
            ContentPart::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let results = tool_result_ids(&history);
    let result_ids: Vec<&str> = results.iter().map(|(id, ..)| id.as_str()).collect();
    let expected: Vec<&str> = call_ids.iter().map(|s| s.as_str()).collect();
    assert_eq!(result_ids, expected, "no orphan/corpses: {results:?}");
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(
        results
            .iter()
            .all(|(_, is_error, content)| *is_error && content.contains("cancelled")),
        "{results:?}"
    );
    let _ = (log, inflight, max_inflight);
}

#[tokio::test]
async fn parallel_batch_loop_guard_still_counts_identical_calls() {
    let (_log, _inflight, _max_inflight, read_tool) = sleepy_read_setup();
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(read_tool));
    let same = serde_json::json!({ "tag": "x", "sleep_ms": 10 });
    let provider = batch_scripted(vec![
        vec![
            call_req("r1", "stub.read", same.clone()),
            call_req("r2", "stub.read", same.clone()),
            call_req("r3", "stub.read", same),
        ],
        vec![],
    ]);
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-loop-batch".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read same thrice", &ctx)
        .await
        .expect("turn");
    let results = tool_result_ids(&history);
    assert_eq!(results.len(), 3, "{results:?}");
    assert!(!results[0].1 && !results[1].1, "first two run: {results:?}");
    assert!(
        results[2].1 && results[2].2.contains("loop-guard"),
        "third identical call nudged, not dispatched: {results:?}"
    );
    // Nudged call is not executed; only the two real runs count.
    assert_eq!(out.tools_run, vec!["stub.read".to_owned(); 2]);
}

#[tokio::test]
async fn trifecta_off_and_unmixed_contexts_do_not_intervene() {
    // Mode off: even after an untrusted result, egress runs.
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req("c1", "web.fetch", serde_json::json!({}))),
            Some(call_req("c2", "web.search", serde_json::json!({}))),
        ])),
        security_registry(),
        cfg_with_trifecta(crate::guardrails::TrifectaMode::Off),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-tri-off".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    let results = tool_results(&history);
    assert_eq!(results.len(), 2);
    assert!(
        results.iter().all(|(is_error, _)| !*is_error),
        "{results:?}"
    );

    // Confirm mode but no untrusted content yet: egress untouched,
    // no human asked (no approver attached would deny if asked).
    let agent = Agent::new(
        Arc::new(round_scripted(vec![Some(call_req(
            "c1",
            "web.search",
            serde_json::json!({}),
        ))])),
        security_registry(),
        cfg_with_trifecta(crate::guardrails::TrifectaMode::Confirm),
    );
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "go", &ctx)
        .await
        .expect("turn");
    let results = tool_results(&history);
    assert_eq!(results.len(), 1);
    assert!(!results[0].0, "unmixed egress must run: {}", results[0].1);
}

/// Interactive/stateful fake (`shell.read` derives interactive+egress
/// capabilities): tracks peak concurrency like `SleepyReadTool`.
pub(super) struct InteractiveReadTool {
    pub(super) log: SharedLog,
    pub(super) inflight: SharedCount,
    pub(super) max_inflight: SharedCount,
}

#[async_trait]
impl primecortex_tools::Tool for InteractiveReadTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "shell.read".to_owned(),
            description: "fake interactive read".to_owned(),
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
        let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_inflight.fetch_max(now, Ordering::SeqCst);
        self.log.lock().expect("log").push(format!("{tag}:start"));
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        self.log.lock().expect("log").push(format!("{tag}:end"));
        self.inflight.fetch_sub(1, Ordering::SeqCst);
        Ok(primecortex_types::ToolOutput::ok(
            serde_json::json!({ "tag": tag }),
        ))
    }
}

#[tokio::test]
async fn interactive_batch_runs_serially_in_batch_order() {
    // CORE-4 regression: Phase-2 parallel eligibility used only the
    // definition flags, so two interactive `shell.read` calls raced
    // via join_all and could misattribute live-session output.
    // Capability-gated eligibility must keep them serial.
    use std::sync::atomic::Ordering;
    let log = Arc::new(Mutex::new(Vec::new()));
    let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let max_inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(InteractiveReadTool {
        log: Arc::clone(&log),
        inflight: Arc::clone(&inflight),
        max_inflight: Arc::clone(&max_inflight),
    }));
    let provider = batch_scripted(vec![
        vec![
            call_req("r1", "shell.read", serde_json::json!({ "tag": "a" })),
            call_req("r2", "shell.read", serde_json::json!({ "tag": "b" })),
        ],
        vec![],
    ]);
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default());
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-core4".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "read session twice", &ctx)
        .await
        .expect("turn");
    assert_eq!(
        max_inflight.load(Ordering::SeqCst),
        1,
        "interactive calls must never overlap"
    );
    let entries = log.lock().expect("log").clone();
    assert_eq!(
        entries,
        vec!["a:start", "a:end", "b:start", "b:end"],
        "serial batch order: {entries:?}"
    );
}
