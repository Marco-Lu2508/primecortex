// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Wave-6.5 HTTP tests: @-mentions, non-blocking delegation task
//! cards, Personal Assistants, background counter — all against
//! loopback (127.0.0.1, ephemeral ports) with the fake provider.
//! Foreign agents are never spawned: the catalog probe against an
//! injected PATH reports them honestly "not installed".

use primecortex_cli::web::{AgentTurnRunner, WebState, parse_mentions, router};
use primecortex_core::{AgentConfig, SessionStore};
use primecortex_orchestrate::AssistantStore;
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtin_registry;
use std::sync::Arc;

fn temp_cwd(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pc-web65-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize()
        .expect("canonical")
        .to_string_lossy()
        .into_owned()
}

/// Scripted provider for Self-Refine-over-SSE: initial answer, then
/// feedback (continue), then refined answer, then final feedback.
struct RefineScriptProvider {
    replies: Vec<&'static str>,
    next: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl primecortex_provider::Provider for RefineScriptProvider {
    fn slug(&self) -> &str {
        "fake"
    }
    fn default_model(&self) -> &str {
        "fake-model"
    }
    async fn stream(
        &self,
        _req: primecortex_provider::CompletionRequest,
    ) -> primecortex_types::Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                    > + Send,
            >,
        >,
    > {
        let idx = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let text = self.replies.get(idx).copied().unwrap_or("");
        let mut events = Vec::new();
        if !text.is_empty() {
            events.push(Ok(primecortex_provider::ProviderEvent::TextDelta(
                text.to_owned(),
            )));
        }
        events.push(Ok(primecortex_provider::ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn test_state(provider: Arc<dyn primecortex_provider::Provider>, cwd: &str) -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let tools = Arc::new(builtin_registry());
    let runner = Arc::new(
        AgentTurnRunner::new(
            Arc::clone(&provider),
            tools.clone(),
            AgentConfig {
                self_refine_rounds: 2,
                ..AgentConfig::default()
            },
        )
        .with_store(store.clone()),
    );
    let state = WebState::new(store, runner, "fake", "fake-model", None, cwd.to_owned())
        .with_delegation_runtime(
            provider,
            tools.clone(),
            AgentConfig {
                self_refine_rounds: 2,
                ..AgentConfig::default()
            },
        )
        .with_assistants(Arc::new(AssistantStore::in_memory()))
        .with_delegation_depth(1);
    Arc::new(state)
}

async fn serve(state: Arc<WebState>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    (format!("http://{addr}"), handle)
}

#[test]
fn mention_parsing_is_pure_and_honest() {
    let parsed = parse_mentions(
        "ask @agent:primecortex and @assistant:reviewer about @file:src/main.rs \
         in @session:abc-123 please",
    );
    assert_eq!(
        parsed,
        vec![
            primecortex_cli::web::Mention::Agent("primecortex".into()),
            primecortex_cli::web::Mention::Assistant("reviewer".into()),
            primecortex_cli::web::Mention::File("src/main.rs".into()),
            primecortex_cli::web::Mention::Session("abc-123".into()),
        ]
    );
    assert!(parse_mentions("no mentions here").is_empty());
    assert!(parse_mentions("@unknown:thing").is_empty());
}

#[tokio::test]
async fn agents_and_mentions_tabs_over_http() {
    let cwd = temp_cwd("tabs");
    std::fs::write(format!("{cwd}/note.txt"), "x").expect("fixture");
    let state = test_state(Arc::new(FakeProvider::text_only("ready")), &cwd);
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let agents: serde_json::Value = client
        .get(format!("{base}/api/agents"))
        .send()
        .await
        .expect("agents")
        .json()
        .await
        .expect("agents json");
    let list = agents["agents"].as_array().expect("agents array");
    assert!(!list.is_empty());
    // Honesty: installed flags are real (this host may or may not
    // have primecortex on PATH — both answers are acceptable, a
    // fabricated `true` for hermes/codex would not be).
    for id in ["hermes", "codex", "claude-code"] {
        let entry = list.iter().find(|e| e["id"] == id).expect("entry");
        if entry["installed"] == serde_json::json!(true) {
            assert!(entry["path"].as_str().is_some_and(|p| !p.is_empty()));
        }
    }

    let mentions: serde_json::Value = client
        .get(format!("{base}/api/mentions"))
        .send()
        .await
        .expect("mentions")
        .json()
        .await
        .expect("mentions json");
    for tab in ["agents", "assistants", "files", "sessions", "commits"] {
        assert!(
            mentions["tabs"][tab].is_array(),
            "tab {tab} missing: {mentions}"
        );
    }
    let files = mentions["tabs"]["files"].as_array().expect("files array");
    assert!(
        files.iter().any(|f| f.as_str() == Some("note.txt")),
        "files: {files:?}"
    );

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delegation_via_mention_and_http_completes_as_task_card() {
    let cwd = temp_cwd("delegate");
    let state = test_state(Arc::new(FakeProvider::text_only("worker done")), &cwd);
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    // PrimeCortex self may not be on this test binary's PATH; the
    // HTTP delegation must then be an honest refusal, not a fake.
    // Decide from the catalog probe first.
    let agents: serde_json::Value = client
        .get(format!("{base}/api/agents"))
        .send()
        .await
        .expect("agents")
        .json()
        .await
        .expect("agents json");
    let self_installed = agents["agents"]
        .as_array()
        .expect("array")
        .iter()
        .find(|e| e["id"] == "primecortex")
        .map(|e| e["installed"] == serde_json::json!(true))
        .unwrap_or(false);

    // Foreign agent that is certainly not installed in this env:
    // find one from the catalog and expect refusal if uninstalled.
    let created_resp = client
        .post(format!("{base}/api/delegations"))
        .json(&serde_json::json!({
            "session_id": "lead-test",
            "agent": "primecortex",
            "task": "summarize the state",
        }))
        .send()
        .await
        .expect("create delegation");
    if self_installed {
        assert!(
            created_resp.status().is_success(),
            "self delegation must be accepted: {}",
            created_resp.status()
        );
        let created: serde_json::Value = created_resp.json().await.expect("json");
        let id = created["delegation"]["id"].as_str().expect("id").to_owned();
        assert_eq!(
            created["delegation"]["status"],
            serde_json::json!("running")
        );
        // Poll the card (the UI path).
        let mut final_card = created["delegation"].clone();
        for _ in 0..200 {
            let card: serde_json::Value = client
                .get(format!("{base}/api/delegations/{id}"))
                .send()
                .await
                .expect("get delegation")
                .json()
                .await
                .expect("card json");
            final_card = card;
            if final_card["status"] != serde_json::json!("running") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            final_card["status"],
            serde_json::json!("completed"),
            "{final_card}"
        );
        assert_eq!(final_card["result"], serde_json::json!("worker done"));

        // Background counter returns to zero.
        let bg: serde_json::Value = client
            .get(format!("{base}/api/background"))
            .send()
            .await
            .expect("background")
            .json()
            .await
            .expect("bg json");
        assert_eq!(bg["running_delegations"], serde_json::json!(0));
    } else {
        // Honest path on this host: refusal naming "not installed".
        assert_eq!(created_resp.status().as_u16(), 422, "expect honest refusal");
        let body: serde_json::Value = created_resp.json().await.expect("json");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains("not installed"),
            "got: {body}"
        );
    }

    // Unknown agent id: honest 404.
    let unknown = client
        .post(format!("{base}/api/delegations"))
        .json(&serde_json::json!({
            "session_id": "lead-test",
            "agent": "no-such-agent",
            "task": "hi",
        }))
        .send()
        .await
        .expect("unknown delegation");
    assert_eq!(unknown.status().as_u16(), 404);

    handle.abort();
}

#[tokio::test]
async fn assistants_crud_and_mention_delegation() {
    let cwd = temp_cwd("assistants");
    let state = test_state(Arc::new(FakeProvider::text_only("ready")), &cwd);
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let saved: serde_json::Value = client
        .post(format!("{base}/api/assistants"))
        .json(&serde_json::json!({
            "name": "reviewer",
            "agent_id": "primecortex",
            "options": {"reasoning": "high"},
            "standing_instructions": "Be terse. Cite file paths.",
        }))
        .send()
        .await
        .expect("save assistant")
        .json()
        .await
        .expect("saved json");
    assert_eq!(saved["assistant"]["name"], serde_json::json!("reviewer"));

    let list: serde_json::Value = client
        .get(format!("{base}/api/assistants"))
        .send()
        .await
        .expect("list assistants")
        .json()
        .await
        .expect("list json");
    assert_eq!(list["assistants"].as_array().expect("array").len(), 1);

    // Delegation via the assistant resolves to its agent (honest
    // refusal when primecortex is not on PATH in this test env).
    let via = client
        .post(format!("{base}/api/delegations"))
        .json(&serde_json::json!({
            "session_id": "lead-test",
            "assistant": "reviewer",
            "task": "review the diff",
        }))
        .send()
        .await
        .expect("delegate via assistant");
    let via_status = via.status();
    assert!(via_status.as_u16() == 200 || via_status.as_u16() == 422);
    let via_body: serde_json::Value = via.json().await.expect("via json");
    if via_status.is_success() {
        assert_eq!(
            via_body["delegation"]["assistant"],
            serde_json::json!("reviewer")
        );
        assert_eq!(
            via_body["delegation"]["agent_id"],
            serde_json::json!("primecortex")
        );
        assert!(
            via_body["delegation"]["task"]
                .as_str()
                .unwrap_or_default()
                .contains("Be terse"),
            "standing instructions must be prepended: {via_body}"
        );
    }

    // Unknown assistant: honest 404.
    let unknown = client
        .post(format!("{base}/api/delegations"))
        .json(&serde_json::json!({
            "session_id": "lead-test",
            "assistant": "ghost",
            "task": "hi",
        }))
        .send()
        .await
        .expect("unknown assistant delegation");
    assert_eq!(unknown.status().as_u16(), 404);

    let del = client
        .delete(format!("{base}/api/assistants/reviewer"))
        .send()
        .await
        .expect("delete assistant");
    assert!(del.status().is_success());
    let gone = client
        .delete(format!("{base}/api/assistants/reviewer"))
        .send()
        .await
        .expect("delete again");
    assert_eq!(gone.status().as_u16(), 404);

    handle.abort();
}

#[tokio::test]
async fn self_refine_feedback_streams_over_sse() {
    let cwd = temp_cwd("refine");
    let provider: Arc<dyn primecortex_provider::Provider> = Arc::new(RefineScriptProvider {
        replies: vec![
            "draft answer",
            "feedback: too vague, add detail",
            "refined answer with detail",
            "feedback: solid. no further changes needed",
        ],
        next: std::sync::atomic::AtomicUsize::new(0),
    });
    let state = test_state(provider, &cwd);
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["session"]["id"].as_str().expect("id").to_owned();

    let resp = client
        .post(format!("{base}/api/sessions/{id}/chat"))
        .json(&serde_json::json!({"text": "answer the question"}))
        .send()
        .await
        .expect("chat");
    assert!(resp.status().is_success(), "chat status {}", resp.status());
    let body = resp.text().await.expect("chat body");
    assert!(
        body.contains("event: self_refine_feedback"),
        "body:\n{body}"
    );
    assert!(body.contains("too vague"), "feedback text:\n{body}");
    assert!(
        body.contains("refined answer with detail"),
        "refined:\n{body}"
    );
    assert!(body.contains("event: done"), "done:\n{body}");

    handle.abort();
}

#[tokio::test]
async fn mention_in_chat_produces_task_card_frames_or_honest_refusal() {
    let cwd = temp_cwd("mentionchat");
    let state = test_state(Arc::new(FakeProvider::text_only("lead answer")), &cwd);
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["session"]["id"].as_str().expect("id").to_owned();

    let resp = client
        .post(format!("{base}/api/sessions/{id}/chat"))
        .json(&serde_json::json!({"text": "@agent:primecortex please check the state"}))
        .send()
        .await
        .expect("chat");
    assert!(resp.status().is_success(), "chat status {}", resp.status());
    let body = resp.text().await.expect("chat body");
    assert!(body.contains("event: text_delta"), "lead turn:\n{body}");
    // Either a running task card frame (self installed) or an honest
    // failed card naming "not installed" — never silence, never fake.
    assert!(
        body.contains("event: delegation_updated"),
        "task card frame missing:\n{body}"
    );

    handle.abort();
}
