//! Smart-profile deferred activation (T28 F1) and the per-turn
//! `tool_search` budget (T28 F2): scripted-provider tests with a
//! fake `browser.open` tool — no Chromium, no network.
//!
//! F1 regression shape (the live loop this pins): under the Smart
//! profile step 1 calls `tool_search("browser open")`; the step-2
//! request MUST advertise `browser.open` with its full schema, and
//! a step-2 `browser.open` call must execute. Against the pre-fix
//! code the step-2 request never carried the activated tool (the
//! cached definitions fingerprint only counted the registry
//! deferred layer, never Smart deferred proxies), so the call was
//! denied by guardrails and the model searched forever.

use super::super::*;
use super::common::*;
use async_trait::async_trait;
use primecortex_tools::builtins::ReadFileTool;
use primecortex_tools::{ToolContext, ToolRegistry};
use std::collections::VecDeque;
use std::sync::Mutex;

/// Scripted provider that also captures the tool definitions of
/// every request, so tests can assert what the NEXT request
/// advertised after a `tool_search` activation.
struct CapturingProvider {
    rounds: Mutex<VecDeque<Option<primecortex_provider::ToolCallRequest>>>,
    request_tools: Arc<Mutex<Vec<Vec<primecortex_types::ToolDefinition>>>>,
}

impl CapturingProvider {
    fn new(
        rounds: Vec<Option<primecortex_provider::ToolCallRequest>>,
    ) -> (
        Self,
        Arc<Mutex<Vec<Vec<primecortex_types::ToolDefinition>>>>,
    ) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                rounds: Mutex::new(rounds.into_iter().collect()),
                request_tools: Arc::clone(&captured),
            },
            captured,
        )
    }
}

#[async_trait]
impl Provider for CapturingProvider {
    fn slug(&self) -> &str {
        "scripted-capturing"
    }
    fn default_model(&self) -> &str {
        "scripted-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        if let Ok(mut g) = self.request_tools.lock() {
            g.push(req.tools.clone());
        }
        let round = self
            .rounds
            .lock()
            .expect("rounds lock")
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

/// Fake `browser.open`: deferred under Smart, mutating like the real
/// tool, records nothing — proves execution via its result content.
struct FakeBrowserOpenTool;

#[async_trait]
impl primecortex_tools::Tool for FakeBrowserOpenTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        primecortex_types::ToolDefinition {
            name: "browser.open".to_owned(),
            description: "Launch a browser session and open a page URL".to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "URL to open"}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }
    async fn run(
        &self,
        _ctx: &ToolContext,
        arguments: serde_json::Value,
    ) -> Result<primecortex_types::ToolOutput> {
        Ok(primecortex_types::ToolOutput::ok(serde_json::json!({
            "opened": arguments.get("url").cloned().unwrap_or(serde_json::Value::Null),
            "session": "fake-browser",
        })))
    }
}

fn smart_agent(provider: CapturingProvider) -> Agent {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ReadFileTool));
    reg.register(Arc::new(FakeBrowserOpenTool));
    let cfg = AgentConfig {
        profile: HarnessProfile::Smart,
        ..AgentConfig::default()
    };
    // Approver attached: the fake browser.open is egress, so the
    // second call in a turn hits the lethal-trifecta confirm path
    // (first result stamps untrusted provenance) — allow it here.
    Agent::new(Arc::new(provider), Arc::new(reg), cfg).with_approver(counting_approver(true).0)
}

fn search_round(id: &str, query: &str) -> Option<primecortex_provider::ToolCallRequest> {
    Some(call_req(
        id,
        "tool_search",
        serde_json::json!({"query": query}),
    ))
}

#[tokio::test]
async fn smart_activation_reaches_next_request_and_executes() {
    let dir = temp_dir("smart-activate");
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-smart-f1".into(),
    };
    let (provider, captured) = CapturingProvider::new(vec![
        search_round("c1", "browser open"),
        Some(call_req(
            "c2",
            "browser.open",
            serde_json::json!({"url": "http://127.0.0.1:9/page.html"}),
        )),
        None,
    ]);
    let agent = smart_agent(provider);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "open the page in the browser", &ctx)
        .await
        .expect("turn");

    let requests = captured.lock().expect("captured lock").clone();
    assert!(
        requests.len() >= 2,
        "expected at least 2 model requests, got {}",
        requests.len()
    );
    // Step 1: browser.open hidden (Smart zero-leak deferral).
    assert!(
        !requests[0].iter().any(|d| d.name == "browser.open"),
        "step-1 request must not advertise browser.open yet: {:?}",
        requests[0]
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>()
    );
    // Step 2 (the F1 assertion): the request after activation MUST
    // advertise browser.open with its FULL schema.
    let step2 = requests[1]
        .iter()
        .find(|d| d.name == "browser.open")
        .unwrap_or_else(|| {
            panic!(
                "step-2 request must advertise browser.open after tool_search; got: {:?}",
                requests[1]
                    .iter()
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
            )
        });
    assert!(
        step2
            .parameters
            .pointer("/properties/url")
            .is_some_and(|v| v.get("type").and_then(|t| t.as_str()) == Some("string")),
        "step-2 browser.open must carry its full schema, got: {}",
        step2.parameters
    );
    // And the step-2 call must EXECUTE.
    assert!(
        out.tools_run.iter().any(|t| t == "browser.open"),
        "browser.open must have executed: {out:?}"
    );
    let results = tool_results(&history);
    let browser_result = results
        .iter()
        .find(|(_, text)| text.contains("opened"))
        .expect("browser.open result in history");
    assert!(
        !browser_result.0,
        "browser.open result must not be an error: {}",
        browser_result.1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tool_search_budget_nudges_then_aborts_a_search_loop() {
    let dir = temp_dir("search-budget");
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-search-budget".into(),
    };
    // Six consecutive searches with VARYING queries (the live loop
    // shape: the identical-args loop guard never fires).
    let (provider, _captured) = CapturingProvider::new(vec![
        search_round("c1", "browser open"),
        search_round("c2", "browser open page"),
        search_round("c3", "x browser"),
        search_round("c4", "dummy browser"),
        search_round("c5", "zzz open"),
        search_round("c6", "final browser"),
        None,
    ]);
    let agent = smart_agent(provider);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "open the page in the browser", &ctx)
        .await
        .expect("turn");

    assert!(
        out.loop_guard_stopped,
        "continued searching must abort via the budget: {out:?}"
    );
    assert!(
        out.steps <= 6,
        "budget abort must land by the 6th search step: {out:?}"
    );
    let searches = tool_results(&history);
    assert_eq!(
        searches.len(),
        6,
        "expected six tool_search results: {searches:?}"
    );
    for (i, (is_error, _)) in searches.iter().take(3).enumerate() {
        assert!(!is_error, "search #{} within budget must run", i + 1);
    }
    for (i, (is_error, text)) in searches.iter().skip(3).take(2).enumerate() {
        assert!(
            *is_error,
            "search #{} over budget must be an error result",
            i + 4
        );
        assert!(
            text.contains("tool_search budget") && text.contains("browser.open"),
            "budget error must tell the model to call the activated tool: {text}"
        );
    }
    assert!(
        searches[5].0 && searches[5].1.contains("tool_search budget"),
        "final search must close with the budget abort text: {:?}",
        searches[5]
    );
    assert_eq!(
        out.tools_run,
        vec!["tool_search".to_owned(); 3],
        "only the three in-budget searches may execute: {out:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tool_search_budget_resets_after_a_non_search_call() {
    let dir = temp_dir("search-budget-reset");
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-search-reset".into(),
    };
    let (provider, _captured) = CapturingProvider::new(vec![
        search_round("c1", "browser open"),
        search_round("c2", "browser page"),
        Some(call_req(
            "c3",
            "browser.open",
            serde_json::json!({"url": "http://127.0.0.1:9/a.html"}),
        )),
        search_round("c4", "browser navigate"),
        search_round("c5", "browser window"),
        Some(call_req(
            "c6",
            "browser.open",
            serde_json::json!({"url": "http://127.0.0.1:9/b.html"}),
        )),
        None,
    ]);
    let agent = smart_agent(provider);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "open pages in the browser", &ctx)
        .await
        .expect("turn");

    assert!(
        out.finished_cleanly,
        "alternating search/use must finish cleanly: {out:?}"
    );
    assert!(
        !out.loop_guard_stopped,
        "budget must reset after a non-search call: {out:?}"
    );
    for (_, text) in tool_results(&history) {
        assert!(
            !text.contains("tool_search budget"),
            "no budget refusal expected: {text}"
        );
    }
    assert_eq!(
        out.tools_run
            .iter()
            .filter(|t| *t == "browser.open")
            .count(),
        2,
        "both browser.open calls must execute: {out:?}; results: {:?}",
        tool_results(&history)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// W5 T31 Smart prefetch: a turn whose user text contains an
/// `http(s)://` URL pre-activates the browser family, so the
/// FIRST request already advertises `browser.open` with its full
/// schema (no `tool_search` step first). A turn without a URL
/// advertises nothing browser-shaped.
#[tokio::test]
async fn smart_url_turn_prefetches_browser_on_first_request() {
    let dir = temp_dir("smart-prefetch-url");
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-smart-prefetch-url".into(),
    };
    let (provider, captured) = CapturingProvider::new(vec![None]);
    let agent = smart_agent(provider);
    let mut history = Vec::new();
    let _out = agent
        .run_turn(
            &mut history,
            "summarise https://example.com/page for me",
            &ctx,
        )
        .await
        .expect("turn");
    let requests = captured.lock().expect("captured lock").clone();
    assert!(!requests.is_empty(), "at least one model request");
    let first = requests[0]
        .iter()
        .find(|d| d.name == "browser.open")
        .expect("URL turn must advertise browser.open in its first request");
    assert!(
        first
            .parameters
            .pointer("/properties/url")
            .is_some_and(|v| v.get("type").and_then(|t| t.as_str()) == Some("string")),
        "first-request browser.open must carry its full schema: {}",
        first.parameters
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn smart_non_url_turn_does_not_prefetch_browser() {
    let dir = temp_dir("smart-prefetch-nourl");
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-smart-prefetch-nourl".into(),
    };
    let (provider, captured) = CapturingProvider::new(vec![None]);
    let agent = smart_agent(provider);
    let mut history = Vec::new();
    let _out = agent
        .run_turn(&mut history, "open the page in the browser", &ctx)
        .await
        .expect("turn");
    let requests = captured.lock().expect("captured lock").clone();
    assert!(!requests.is_empty(), "at least one model request");
    assert!(
        !requests[0].iter().any(|d| d.name == "browser.open"),
        "non-URL turn must not advertise browser.open first: {:?}",
        requests[0]
            .iter()
            .map(|d| d.name.as_str())
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
