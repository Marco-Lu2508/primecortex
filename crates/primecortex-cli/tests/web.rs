// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Real HTTP tests for `primecortex web` against loopback only
//! (127.0.0.1, ephemeral ports) with the deterministic fake
//! provider — never a live model, never the public network.

use primecortex_cli::web::{AgentTurnRunner, WebState, router};
use primecortex_core::{AgentConfig, SessionStore};
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::{ToolRegistry, builtin_registry};
use std::sync::Arc;

fn temp_cwd(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pc-web-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize()
        .expect("canonical")
        .to_string_lossy()
        .into_owned()
}

fn test_state(
    provider: Arc<dyn primecortex_provider::Provider>,
    tools: Arc<ToolRegistry>,
    token: Option<String>,
    cwd: &str,
) -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let runner = Arc::new(
        AgentTurnRunner::new(provider, tools, AgentConfig::default()).with_store(store.clone()),
    );
    Arc::new(
        WebState::new(store, runner, "fake", "fake-model", token, cwd.to_owned())
            .with_allow_privileged(true),
    )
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

#[tokio::test]
async fn health_and_empty_session_list_over_http() {
    let cwd = temp_cwd("health");
    let state = test_state(
        Arc::new(FakeProvider::text_only("ready")),
        Arc::new(builtin_registry()),
        None,
        &cwd,
    );
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let health: serde_json::Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health fetch")
        .error_for_status()
        .expect("health 200")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["ok"], serde_json::json!(true));
    assert_eq!(health["token_required"], serde_json::json!(false));

    let list: serde_json::Value = client
        .get(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("list fetch")
        .json()
        .await
        .expect("list json");
    assert_eq!(list["sessions"], serde_json::json!([]));

    let index = client
        .get(format!("{base}/"))
        .send()
        .await
        .expect("index fetch");
    assert!(index.status().is_success());
    let html = index.text().await.expect("index body");
    assert!(html.contains("PrimeCortex"), "index must be the web UI");
    // T6 split: the shell is markup-only; JS lives in ES modules under
    // /ui/js/. The API surface and dictation feature-detects moved with
    // the code — assert on the shell's module entry plus the served
    // dictation module.
    assert!(
        html.contains("/ui/js/main.js"),
        "module entry missing:\n{html}"
    );
    let sessions_js = client
        .get(format!("{base}/ui/js/sessions.js"))
        .send()
        .await
        .expect("sessions.js fetch");
    assert!(sessions_js.status().is_success());
    let sessions_body = sessions_js.text().await.expect("sessions.js body");
    assert!(
        sessions_body.contains("/api/sessions"),
        "UI must call the API"
    );
    // Voice dictation (Web Speech API): the mic button stays in the shell;
    // the feature-detect + secure-context honesty live in dictation.js.
    assert!(html.contains("id=\"mic\""), "mic button missing:\n{html}");
    let dictation = client
        .get(format!("{base}/ui/js/dictation.js"))
        .send()
        .await
        .expect("dictation.js fetch");
    assert!(dictation.status().is_success());
    let dictation_body = dictation.text().await.expect("dictation.js body");
    assert!(
        dictation_body.contains("webkitSpeechRecognition"),
        "SpeechRecognition feature-detect missing:\n{dictation_body}"
    );
    assert!(
        dictation_body.contains("SpeechRecognitionCtor"),
        "dictation handler missing:\n{dictation_body}"
    );
    assert!(
        dictation_body.contains("isSecureContext"),
        "secure-context gate missing:\n{dictation_body}"
    );
    // The secure-context hint text itself lives in the i18n catalog
    // (js/i18n-strings-dyn-*.js); dictation.js references it by key.
    assert!(
        dictation_body.contains("dyn_dict_unavailable_secure"),
        "secure-context hint key missing:\n{dictation_body}"
    );
    let mut catalog_body = String::new();
    for part in ["dyn-a", "dyn-b"] {
        let res = client
            .get(format!("{base}/ui/js/i18n-strings-{part}.js"))
            .send()
            .await
            .expect("catalog fetch");
        assert!(res.status().is_success());
        catalog_body.push_str(&res.text().await.expect("catalog body"));
    }
    assert!(
        catalog_body.contains("localhost or HTTPS"),
        "secure-context hint text missing from catalog"
    );

    handle.abort();
}

#[tokio::test]
async fn chat_turn_streams_text_and_tool_card() {
    let cwd = temp_cwd("chat");
    // Scripted two-round provider below (FakeProvider replays
    // identically and would loop).
    std::fs::write(format!("{cwd}/note.txt"), "file body").expect("fixture");
    // Scripted two-round behaviour needs a stateful provider; the
    // FakeProvider replays identically, so guardrails would loop.
    // Use a tiny counting provider instead.
    struct OnceToolProvider(std::sync::atomic::AtomicBool);
    #[async_trait::async_trait]
    impl primecortex_provider::Provider for OnceToolProvider {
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
            use std::sync::atomic::Ordering;
            let mut events = Vec::new();
            if self.0.swap(true, Ordering::SeqCst) {
                events.push(Ok(primecortex_provider::ProviderEvent::TextDelta(
                    "after tool".to_owned(),
                )));
            } else {
                events.push(Ok(primecortex_provider::ProviderEvent::TextDelta(
                    "web hello ".to_owned(),
                )));
                events.push(Ok(primecortex_provider::ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "fs.read".to_owned(),
                        arguments: serde_json::json!({"path": "note.txt"}),
                    },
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
    let provider: Arc<dyn primecortex_provider::Provider> =
        Arc::new(OnceToolProvider(std::sync::atomic::AtomicBool::new(false)));
    let state = test_state(provider, Arc::new(builtin_registry()), None, &cwd);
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
        .json(&serde_json::json!({"text": "read the note"}))
        .send()
        .await
        .expect("chat fetch");
    assert!(resp.status().is_success(), "chat status {}", resp.status());
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(ct.contains("text/event-stream"), "content-type {ct}");
    let body = resp.text().await.expect("chat body");
    assert!(body.contains("event: text_delta"), "body:\n{body}");
    assert!(body.contains("web hello"), "streamed text missing:\n{body}");
    assert!(
        body.contains("event: tool_started"),
        "tool card missing:\n{body}"
    );
    assert!(body.contains("fs.read"), "tool name missing:\n{body}");
    assert!(
        body.contains("event: tool_finished"),
        "tool finish missing:\n{body}"
    );
    assert!(body.contains("event: done"), "done frame missing:\n{body}");

    // The turn persisted through the sink.
    let shown: serde_json::Value = client
        .get(format!("{base}/api/sessions/{id}"))
        .send()
        .await
        .expect("show")
        .json()
        .await
        .expect("show json");
    let joined = shown["messages"].to_string();
    assert!(joined.contains("read the note"), "persisted: {joined}");
    assert!(joined.contains("after tool"), "persisted: {joined}");

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approval_flow_over_http() {
    let cwd = temp_cwd("approve");
    struct ShellOnceProvider(std::sync::atomic::AtomicBool);
    #[async_trait::async_trait]
    impl primecortex_provider::Provider for ShellOnceProvider {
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
            use std::sync::atomic::Ordering;
            let mut events = Vec::new();
            if self.0.swap(true, Ordering::SeqCst) {
                events.push(Ok(primecortex_provider::ProviderEvent::TextDelta(
                    "approved and ran".to_owned(),
                )));
            } else {
                events.push(Ok(primecortex_provider::ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "shell.run".to_owned(),
                        arguments: serde_json::json!({"command": "true"}),
                    },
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
    let provider: Arc<dyn primecortex_provider::Provider> =
        Arc::new(ShellOnceProvider(std::sync::atomic::AtomicBool::new(false)));
    let state = test_state(provider, Arc::new(builtin_registry()), None, &cwd);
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

    // Streaming variant: read chunks, answer approval mid-stream.
    let mut resp = client
        .post(format!("{base}/api/sessions/{id}/chat"))
        .json(&serde_json::json!({"text": "run true please"}))
        .send()
        .await
        .expect("chat stream");
    assert!(resp.status().is_success());
    let mut body = String::new();
    let mut answered = false;
    while let Some(chunk) = resp.chunk().await.expect("chunk") {
        body.push_str(std::str::from_utf8(&chunk).expect("utf8"));
        if !answered && body.contains("approval_requested") {
            // Extract approval_id from the frame JSON.
            let aid = extract_approval_id(&body).expect("approval id in frame");
            let ans = client
                .post(format!("{base}/api/sessions/{id}/approve"))
                .json(&serde_json::json!({"approval_id": aid, "approved": true}))
                .send()
                .await
                .expect("approve");
            assert!(ans.status().is_success(), "approve status {}", ans.status());
            answered = true;
        }
        if body.contains("event: done") {
            break;
        }
    }
    assert!(answered, "approval must have been requested:\n{body}");
    assert!(body.contains("shell.run"), "gated tool in frames:\n{body}");
    assert!(
        body.contains("approved and ran"),
        "post-approval text:\n{body}"
    );
    handle.abort();
}

fn extract_approval_id(body: &str) -> Option<String> {
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data:")
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(data.trim())
            && let Some(aid) = v.get("approval_id").and_then(serde_json::Value::as_str)
        {
            return Some(aid.to_owned());
        }
    }
    None
}

#[tokio::test]
async fn token_gate_rejects_without_token_and_accepts_bearer() {
    let cwd = temp_cwd("token");
    let state = test_state(
        Arc::new(FakeProvider::text_only("ready")),
        Arc::new(builtin_registry()),
        Some("s3cret-test-token".to_owned()),
        &cwd,
    );
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let no_token = client
        .get(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("fetch");
    assert_eq!(no_token.status().as_u16(), 401);

    let wrong = client
        .get(format!("{base}/api/sessions"))
        .bearer_auth("nope")
        .send()
        .await
        .expect("fetch");
    assert_eq!(wrong.status().as_u16(), 401);

    let ok = client
        .get(format!("{base}/api/sessions"))
        .bearer_auth("s3cret-test-token")
        .send()
        .await
        .expect("fetch");
    assert!(
        ok.status().is_success(),
        "bearer must pass: {}",
        ok.status()
    );

    // /v1 is gated the same way.
    let models_no = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("fetch v1 no token");
    assert_eq!(models_no.status().as_u16(), 401);
    let models_ok = client
        .get(format!("{base}/v1/models"))
        .bearer_auth("s3cret-test-token")
        .send()
        .await
        .expect("fetch v1 models");
    assert!(models_ok.status().is_success());

    // /health stays open for probes.
    let health = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health");
    assert!(health.status().is_success());
    let hv: serde_json::Value = health.json().await.expect("health json");
    assert_eq!(hv["token_required"], serde_json::json!(true));

    handle.abort();
}

#[tokio::test]
async fn openai_compat_models_and_streaming_completion() {
    let cwd = temp_cwd("openai");
    let state = test_state(
        Arc::new(FakeProvider::text_only("openai hello")),
        Arc::new(builtin_registry()),
        None,
        &cwd,
    );
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let models: serde_json::Value = client
        .get(format!("{base}/v1/models"))
        .send()
        .await
        .expect("models")
        .json()
        .await
        .expect("models json");
    assert_eq!(models["object"], serde_json::json!("list"));
    assert_eq!(models["data"][0]["id"], serde_json::json!("fake-model"));
    assert_eq!(models["data"][0]["object"], serde_json::json!("model"));

    // Non-streaming completion (Open WebUI/LibreChat default probe).
    let completion: serde_json::Value = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "fake-model",
            "messages": [{"role": "user", "content": "say hi"}],
            "stream": false,
        }))
        .send()
        .await
        .expect("completion")
        .json()
        .await
        .expect("completion json");
    assert_eq!(completion["object"], serde_json::json!("chat.completion"));
    let content = completion["choices"][0]["message"]["content"]
        .as_str()
        .expect("content");
    assert!(content.contains("openai hello"), "got: {content}");
    assert_eq!(
        completion["choices"][0]["finish_reason"],
        serde_json::json!("stop")
    );

    // Streaming completion: SSE chunks + [DONE].
    let resp = client
        .post(format!("{base}/v1/chat/completions"))
        .json(&serde_json::json!({
            "model": "fake-model",
            "messages": [{"role": "user", "content": "stream please"}],
            "stream": true,
        }))
        .send()
        .await
        .expect("stream completion");
    assert!(resp.status().is_success());
    let body = resp.text().await.expect("stream body");
    assert!(body.contains("chat.completion.chunk"), "body:\n{body}");
    assert!(body.contains("openai hello"), "streamed text:\n{body}");
    assert!(body.contains("data: [DONE]"), "DONE sentinel:\n{body}");

    // Stateless: no session rows leaked from /v1 turns.
    let list: serde_json::Value = client
        .get(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("list json");
    assert_eq!(list["sessions"], serde_json::json!([]));

    handle.abort();
}

#[tokio::test]
async fn session_create_show_delete_lifecycle() {
    let cwd = temp_cwd("lifecycle");
    let state = test_state(
        Arc::new(FakeProvider::text_only("ready")),
        Arc::new(builtin_registry()),
        None,
        &cwd,
    );
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("json");
    let id = created["session"]["id"].as_str().expect("id").to_owned();

    let shown: serde_json::Value = client
        .get(format!("{base}/api/sessions/{id}"))
        .send()
        .await
        .expect("show")
        .json()
        .await
        .expect("show json");
    assert_eq!(shown["session"]["id"], serde_json::json!(id));
    assert_eq!(shown["messages"], serde_json::json!([]));

    let del = client
        .delete(format!("{base}/api/sessions/{id}"))
        .send()
        .await
        .expect("delete");
    assert!(del.status().is_success());

    let gone = client
        .get(format!("{base}/api/sessions/{id}"))
        .send()
        .await
        .expect("show gone");
    assert_eq!(gone.status().as_u16(), 404);

    handle.abort();
}

#[tokio::test]
async fn mcp_github_subagents_and_session_fork_compact_endpoints() {
    let cwd = temp_cwd("integrations-web");
    let state = test_state(
        Arc::new(FakeProvider::text_only("ready")),
        Arc::new(builtin_registry()),
        None,
        &cwd,
    );
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    // 1. /api/mcp initially empty with 11 presets
    let initial: serde_json::Value = client
        .get(format!("{base}/api/mcp"))
        .send()
        .await
        .expect("get mcp")
        .json()
        .await
        .expect("json");
    assert_eq!(initial["presets"].as_array().map(Vec::len), Some(11));

    // 2. Install preset + add custom server + remove preset
    let inst = client
        .post(format!("{base}/api/mcp/install"))
        .json(&serde_json::json!({"preset": "context7"}))
        .send()
        .await
        .expect("install");
    assert!(inst.status().is_success());

    let added = client
        .post(format!("{base}/api/mcp/add"))
        .json(&serde_json::json!({
            "name": "custom-http",
            "target": "https://example.test/mcp",
            "auth_header": "secret-token-xyz",
            "deferred": true
        }))
        .send()
        .await
        .expect("add");
    assert!(added.status().is_success());

    let after: serde_json::Value = client
        .get(format!("{base}/api/mcp"))
        .send()
        .await
        .expect("get mcp after")
        .json()
        .await
        .expect("json");
    assert_eq!(after["servers"].as_array().map(Vec::len), Some(2));
    assert!(!after.to_string().contains("secret-token-xyz"));

    let del = client
        .delete(format!("{base}/api/mcp/context7"))
        .send()
        .await
        .expect("delete");
    assert!(del.status().is_success());

    // 3. GitHub connect + status + disconnect
    let gh_conn = client
        .post(format!("{base}/api/github/connect"))
        .json(&serde_json::json!({"token": "ghp_webtest_token_424242"}))
        .send()
        .await
        .expect("gh connect");
    assert!(gh_conn.status().is_success());
    let gh_st: serde_json::Value = client
        .get(format!("{base}/api/github"))
        .send()
        .await
        .expect("gh status")
        .json()
        .await
        .expect("json");
    assert_eq!(gh_st["connected"], true);
    assert_eq!(gh_st["mcp_enabled"], false);
    assert!(!gh_st.to_string().contains("424242"));

    let gh_disc = client
        .delete(format!("{base}/api/github"))
        .send()
        .await
        .expect("gh disconnect");
    assert!(gh_disc.status().is_success());

    // 4. /api/subagents + unknown stop returns 404
    let subs: serde_json::Value = client
        .get(format!("{base}/api/subagents"))
        .send()
        .await
        .expect("get subagents")
        .json()
        .await
        .expect("json");
    assert_eq!(subs["count"], 0);
    assert_eq!(subs["max_depth"], 3);
    let stop_missing = client
        .post(format!("{base}/api/subagents/sub-missing/stop"))
        .send()
        .await
        .expect("stop missing");
    assert_eq!(stop_missing.status().as_u16(), 404);

    // 5. Session fork + compact + workspace diff
    let created: serde_json::Value = client
        .post(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("json");
    let sid = created["session"]["id"].as_str().expect("sid");
    let forked: serde_json::Value = client
        .post(format!("{base}/api/sessions/{sid}/fork"))
        .send()
        .await
        .expect("fork")
        .json()
        .await
        .expect("json");
    assert_ne!(forked["session"]["id"].as_str(), Some(sid));
    let compacted: serde_json::Value = client
        .post(format!("{base}/api/sessions/{sid}/compact"))
        .send()
        .await
        .expect("compact")
        .json()
        .await
        .expect("json");
    assert_eq!(compacted["session_id"], sid);
    let diff = client
        .get(format!("{base}/api/workspace/diff"))
        .send()
        .await
        .expect("diff");
    assert!(diff.status().is_success());

    handle.abort();
}
