// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! End-to-end integration tests for Waves 1–4:
//! - A2A AgentCard (`/.well-known/agent.json`) & JSON-RPC `POST /a2a`
//! - Pure-Rust Vault CRUD, BM25 search, and real local Git bare-repo remote sync
//! - Persistent shared PTY Web Terminal API (`/api/terminal/*`)
//! - Dynamic `models.dev` catalog sync against a local `127.0.0.1` mock server
//! - Model-aware reasoning levels, cloud endpoint presets, and pure-Rust OAuth PKCE

use axum::{Router, routing::get};
use primecortex_cli::web::{AgentTurnRunner, WebState, router};
use primecortex_core::{AgentConfig, SessionStore};
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtin_registry;
use reqwest::Client;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tokio::net::TcpListener;

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pc-wave-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

async fn spawn_web_with_data_dir(dir: &std::path::Path) -> (SocketAddr, Client) {
    let provider: Arc<dyn primecortex_provider::Provider> =
        Arc::new(FakeProvider::text_only("a2a-ok"));
    let tools = Arc::new(builtin_registry());
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let runner = Arc::new(
        AgentTurnRunner::new(provider, tools, AgentConfig::default()).with_store(store.clone()),
    );
    let state = Arc::new(
        WebState::new(
            store,
            runner,
            "fake",
            "fake-model",
            None,
            dir.to_string_lossy().into_owned(),
        )
        .with_data_dir(dir.to_path_buf())
        .with_allow_privileged(true),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    (addr, Client::new())
}

#[tokio::test]
async fn a2a_agent_card_and_tasks_send_roundtrip() {
    let dir = temp_dir("a2a");
    let (addr, client) = spawn_web_with_data_dir(&dir).await;

    let card: serde_json::Value = client
        .get(format!("http://{addr}/.well-known/agent.json"))
        .send()
        .await
        .expect("get card")
        .json()
        .await
        .expect("card json");
    assert_eq!(card["name"], "PrimeCortex");
    assert!(card["skills"].as_array().is_some_and(|a| !a.is_empty()));

    let rpc_res: serde_json::Value = client
        .post(format!("http://{addr}/a2a"))
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": "req-1",
            "method": "tasks/send",
            "params": {
                "id": "task-42",
                "message": { "role": "user", "parts": [{ "text": "ping" }] }
            }
        }))
        .send()
        .await
        .expect("a2a send")
        .json()
        .await
        .expect("rpc json");
    assert_eq!(rpc_res["result"]["status"]["state"], "completed");
    // Task ids are server-generated: the client-chosen "task-42" is
    // ignored, and tasks/get resolves the server id.
    let server_id = rpc_res["result"]["id"].as_str().expect("server task id");
    assert_ne!(server_id, "task-42");
    let got: serde_json::Value = client
        .post(format!("http://{addr}/a2a"))
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": "req-2",
            "method": "tasks/get",
            "params": { "id": server_id }
        }))
        .send()
        .await
        .expect("a2a get")
        .json()
        .await
        .expect("get json");
    assert_eq!(got["result"]["id"], server_id);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn vault_crud_bm25_search_and_real_local_git_remote_sync() {
    let dir = temp_dir("vault");
    let bare = temp_dir("vault-bare");
    let init = Command::new("git")
        .args(["init", "--bare"])
        .current_dir(&bare)
        .output()
        .expect("git init --bare");
    assert!(init.status.success(), "git bare init failed");

    let (addr, client) = spawn_web_with_data_dir(&dir).await;

    let saved: serde_json::Value = client
        .post(format!("http://{addr}/api/vault/note"))
        .json(&serde_json::json!({
            "key": "infra/gateway",
            "title": "Edge Reverse Proxy",
            "category": "infra",
            "body": "Caddy reverse proxy listens on 443 and forwards to internal app port 8765.",
            "tags": ["infra", "proxy"]
        }))
        .send()
        .await
        .expect("save note")
        .json()
        .await
        .expect("save json");
    assert_eq!(saved["ok"], true);
    assert!(saved["commit"].as_str().is_some_and(|s| s.len() >= 16));

    let hits: serde_json::Value = client
        .get(format!("http://{addr}/api/vault/search?q=Caddy+proxy"))
        .send()
        .await
        .expect("search")
        .json()
        .await
        .expect("search json");
    assert_eq!(hits["hits"][0]["key"], "infra/gateway");

    let attached: serde_json::Value = client
        .post(format!("http://{addr}/api/vault/remote"))
        .json(&serde_json::json!({
            "remote_url": bare.to_string_lossy().to_string()
        }))
        .send()
        .await
        .expect("attach remote")
        .json()
        .await
        .expect("attach json");
    assert_eq!(attached["ok"], true);

    let synced: serde_json::Value = client
        .post(format!("http://{addr}/api/vault/sync"))
        .send()
        .await
        .expect("sync")
        .json()
        .await
        .expect("sync json");
    assert_eq!(
        synced["pushed"], true,
        "expected push to bare repo: {synced}"
    );

    let listed: serde_json::Value = client
        .get(format!("http://{addr}/api/vault/notes"))
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("list json");
    assert_eq!(listed["doc_count"], 1);
    assert!(listed["git_remote"].as_str().is_some());

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&bare);
}

#[tokio::test]
async fn persistent_pty_web_terminal_open_write_read_kill() {
    let dir = temp_dir("pty");
    let (addr, client) = spawn_web_with_data_dir(&dir).await;

    let opened: serde_json::Value = client
        .post(format!("http://{addr}/api/terminal/open"))
        .json(&serde_json::json!({ "id": "test-term-1" }))
        .send()
        .await
        .expect("open")
        .json()
        .await
        .expect("open json");
    assert_eq!(opened["ok"], true);
    assert_eq!(opened["session"]["id"], "test-term-1");

    let _ = client
        .post(format!("http://{addr}/api/terminal/write"))
        .json(&serde_json::json!({
            "id": "test-term-1",
            "input": "echo PTY_WAVE_OK\n"
        }))
        .send()
        .await
        .expect("write");

    let mut collected = String::new();
    for _ in 0..10 {
        let rd: serde_json::Value = client
            .post(format!("http://{addr}/api/terminal/read"))
            .json(&serde_json::json!({ "id": "test-term-1", "wait_ms": 200 }))
            .send()
            .await
            .expect("read")
            .json()
            .await
            .expect("read json");
        if let Some(s) = rd["output"].as_str() {
            collected.push_str(s);
        }
        if collected.contains("PTY_WAVE_OK") {
            break;
        }
    }
    assert!(
        collected.contains("PTY_WAVE_OK"),
        "expected PTY output to contain marker, got: {collected:?}"
    );

    let killed: serde_json::Value = client
        .delete(format!("http://{addr}/api/terminal/test-term-1"))
        .send()
        .await
        .expect("kill")
        .json()
        .await
        .expect("kill json");
    assert_eq!(killed["killed"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn models_dev_local_sync_reasoning_capabilities_and_oauth_pkce() {
    let mock_app = Router::new().route(
        "/api.json",
        get(|| async {
            serde_json::json!({
                "acme-ai": {
                    "id": "acme-ai",
                    "name": "Acme AI Cloud",
                    "api": "https://api.acme.example/v1",
                    "env": ["ACME_API_KEY"],
                    "models": {
                        "acme-reasoner-2": {
                            "id": "acme-reasoner-2",
                            "name": "Acme Reasoner 2",
                            "reasoning": true,
                            "tool_call": true,
                            "limit": { "context": 256000, "output": 32000 }
                        }
                    }
                }
            })
            .to_string()
        }),
    );
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let mock_addr = mock_listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_app).await;
    });

    let dir = temp_dir("modelsdev");
    let cat = primecortex_provider::models_dev::ModelsDevCatalog::sync_from_url(
        &format!("http://{mock_addr}/api.json"),
        &dir,
    )
    .await
    .expect("sync from local mock");
    assert_eq!(cat.provider_count(), 1);
    assert_eq!(cat.model_count(), 1);

    let (addr, client) = spawn_web_with_data_dir(&dir).await;

    let provs: serde_json::Value = client
        .get(format!("http://{addr}/api/providers"))
        .send()
        .await
        .expect("providers")
        .json()
        .await
        .expect("providers json");

    assert_eq!(
        provs["active_model_info"]["reasoning_levels"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    let list = provs["providers"].as_array().expect("providers array");
    assert!(list.iter().any(|p| p["id"] == "acme-ai"));
    let bedrock = list
        .iter()
        .find(|p| p["id"] == "amazon-bedrock")
        .expect("bedrock present");
    assert!(
        bedrock["endpoint_presets"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );

    let started: serde_json::Value = client
        .post(format!("http://{addr}/api/providers/oauth/start"))
        .json(&serde_json::json!({ "provider": "openai-codex" }))
        .send()
        .await
        .expect("oauth start")
        .json()
        .await
        .expect("oauth start json");
    assert!(
        started["authorize_url"]
            .as_str()
            .is_some_and(|u| u.contains("code_challenge="))
    );

    let exch: serde_json::Value = client
        .post(format!("http://{addr}/api/providers/oauth/exchange"))
        .json(&serde_json::json!({
            "provider": "openai-codex",
            "access_token": "tok-test-dummy-0000"
        }))
        .send()
        .await
        .expect("oauth exchange")
        .json()
        .await
        .expect("oauth exchange json");
    assert_eq!(exch["ok"], true);

    let disc: serde_json::Value = client
        .delete(format!("http://{addr}/api/providers/oauth/openai-codex"))
        .send()
        .await
        .expect("oauth disconnect")
        .json()
        .await
        .expect("oauth disconnect json");
    assert_eq!(disc["removed"], true);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn websocket_pty_live_stream_resize_and_vault_graph_edges() {
    use futures::{SinkExt, StreamExt};
    let dir = temp_dir("ws-pty-graph");
    let (addr, client) = spawn_web_with_data_dir(&dir).await;

    // 1. Vault Knowledge Graph edge API
    let edge_res: serde_json::Value = client
        .post(format!("http://{addr}/api/vault/edge"))
        .json(&serde_json::json!({
            "from": "host:edge-01",
            "relation": "runs",
            "to": "service:caddy"
        }))
        .send()
        .await
        .expect("add edge")
        .json()
        .await
        .expect("edge json");
    assert_eq!(edge_res["ok"], true);
    let notes_res: serde_json::Value = client
        .get(format!("http://{addr}/api/vault/notes"))
        .send()
        .await
        .expect("notes")
        .json()
        .await
        .expect("notes json");
    assert_eq!(notes_res["edge_count"], 1);
    assert_eq!(notes_res["edges"][0]["relation"], "runs");

    // 2. Open persistent PTY session & stream live via WebSocket
    let opened: serde_json::Value = client
        .post(format!("http://{addr}/api/terminal/open"))
        .json(&serde_json::json!({ "id": "ws-term-1" }))
        .send()
        .await
        .expect("open")
        .json()
        .await
        .expect("open json");
    assert_eq!(opened["ok"], true);

    let (mut ws, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/api/terminal/ws/ws-term-1"))
            .await
            .expect("ws connect");

    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({ "type": "resize", "cols": 100, "rows": 30 })
            .to_string()
            .into(),
    ))
    .await
    .expect("ws resize");
    ws.send(tokio_tungstenite::tungstenite::Message::Text(
        serde_json::json!({ "type": "input", "data": "echo WS_STREAM_OK\n" })
            .to_string()
            .into(),
    ))
    .await
    .expect("ws input");

    let mut received = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(txt)))) =
            tokio::time::timeout(std::time::Duration::from_millis(300), ws.next()).await
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt)
            && let Some(data) = val["data"].as_str()
        {
            received.push_str(data);
            if received.contains("WS_STREAM_OK") {
                break;
            }
        }
    }
    assert!(
        received.contains("WS_STREAM_OK"),
        "expected WebSocket PTY stream to contain WS_STREAM_OK, got: {received:?}"
    );
    let _ = ws.close(None).await;
    let _ = client
        .delete(format!("http://{addr}/api/terminal/ws-term-1"))
        .send()
        .await;

    // 3. Shared Human + Agent Live Browser API responds cleanly with honest availability
    let browser_status: serde_json::Value = client
        .get(format!("http://{addr}/api/browser/sessions"))
        .send()
        .await
        .expect("browser sessions")
        .json()
        .await
        .expect("browser json");
    assert!(browser_status["available"].is_boolean());
    assert!(browser_status["sessions"].is_array());

    // 4. 3-stage ApprovalMode API (ask -> workspace -> full_auto).
    //    full_auto is privileged: step-up re-auth first (token), then
    //    the mode route; the chat body can no longer set it.
    let am_init: serde_json::Value = client
        .get(format!("http://{addr}/api/approval-mode"))
        .send()
        .await
        .expect("get approval mode")
        .json()
        .await
        .expect("approval json");
    assert_eq!(am_init["mode"], "ask");
    let am_set: serde_json::Value = client
        .post(format!("http://{addr}/api/approval-mode"))
        .json(&serde_json::json!({ "mode": "full_auto" }))
        .send()
        .await
        .expect("set approval mode")
        .json()
        .await
        .expect("set approval json");
    assert_eq!(am_set["mode"], "full_auto");

    // 5. Native Pure-Rust Plugins catalog (14 built-ins, GitHub defaults to Local Git fallback)
    let plugs: serde_json::Value = client
        .get(format!("http://{addr}/api/plugins/native"))
        .send()
        .await
        .expect("native plugins")
        .json()
        .await
        .expect("native plugins json");
    let plist = plugs["plugins"].as_array().expect("plugins array");
    assert!(plist.len() >= 14, "expected >= 14 native plugins");
    let gh = plist
        .iter()
        .find(|p| p["id"] == "github")
        .expect("github native plugin");
    assert_eq!(gh["status_label"], "Local Git (offline)");

    // 6. Canvas page/presentation artifact API for split-pane rendering
    let c_set: serde_json::Value = client
        .post(format!("http://{addr}/api/canvas"))
        .json(&serde_json::json!({
            "title": "Demo Slide",
            "kind": "presentation",
            "html": "<html><body><h1>Hello Split Pane</h1></body></html>"
        }))
        .send()
        .await
        .expect("canvas upsert")
        .json()
        .await
        .expect("canvas json");
    assert_eq!(c_set["ok"], true);
    let c_list: serde_json::Value = client
        .get(format!("http://{addr}/api/canvas"))
        .send()
        .await
        .expect("canvas list")
        .json()
        .await
        .expect("canvas list json");
    assert!(
        c_list["artifacts"]
            .as_array()
            .expect("artifacts")
            .iter()
            .any(|a| a["title"] == "Demo Slide")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a2a_and_websocket_security_auth_and_origin_enforcement() {
    let dir = temp_dir("sec-a2a-ws");
    let provider: Arc<dyn primecortex_provider::Provider> =
        Arc::new(FakeProvider::text_only("a2a-sec-ok"));
    let tools = Arc::new(builtin_registry());
    let store = Arc::new(SessionStore::in_memory().expect("mem store"));
    let runner = Arc::new(
        AgentTurnRunner::new(provider, tools, AgentConfig::default()).with_store(store.clone()),
    );
    let state = Arc::new(
        WebState::new(
            store,
            runner,
            "fake",
            "fake-model",
            Some("super-secret-bench-token".to_owned()),
            dir.to_string_lossy().into_owned(),
        )
        .with_data_dir(dir.clone()),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(state)).await;
    });
    let client = reqwest::Client::new();

    // 1. /.well-known/agent.json stays public discovery (read-only metadata)
    let card_status = client
        .get(format!("http://{addr}/.well-known/agent.json"))
        .send()
        .await
        .expect("card")
        .status();
    assert_eq!(card_status, reqwest::StatusCode::OK);

    // 2. POST /a2a MUST reject unauthenticated and wrong-token calls with 401
    let a2a_body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tasks/send",
        "params": { "message": { "role": "user", "parts": [{ "type": "text", "text": "hi" }] } }
    });
    let unauth = client
        .post(format!("http://{addr}/a2a"))
        .json(&a2a_body)
        .send()
        .await
        .expect("a2a unauth")
        .status();
    assert_eq!(unauth, reqwest::StatusCode::UNAUTHORIZED);

    let wrong = client
        .post(format!("http://{addr}/a2a"))
        .header("Authorization", "Bearer wrong-token")
        .json(&a2a_body)
        .send()
        .await
        .expect("a2a wrong")
        .status();
    assert_eq!(wrong, reqwest::StatusCode::UNAUTHORIZED);

    let ok_a2a = client
        .post(format!("http://{addr}/a2a"))
        .header("Authorization", "Bearer super-secret-bench-token")
        .json(&a2a_body)
        .send()
        .await
        .expect("a2a ok")
        .status();
    assert_eq!(ok_a2a, reqwest::StatusCode::OK);

    // 3. WebSocket PTY & Browser endpoints reject missing token with 401
    for ws_path in [
        "/api/terminal/ws/nonexistent",
        "/api/browser/ws/nonexistent",
    ] {
        let ws_no_tok = client
            .get(format!("http://{addr}{ws_path}"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .send()
            .await
            .expect("ws unauth")
            .status();
        assert_eq!(
            ws_no_tok,
            reqwest::StatusCode::UNAUTHORIZED,
            "{ws_path} must require token"
        );

        // 4. Even authenticated, cross-origin WebSocket upgrades MUST
        //    be blocked with 403 (CSWSH). The legacy ?token= query
        //    credential is gone: a valid single-use ws-ticket is
        //    minted behind the gate and the evil Origin still fails.
        let scope = if ws_path.starts_with("/api/terminal/") {
            "terminal"
        } else {
            "browser"
        };
        let ticket_resp: serde_json::Value = client
            .post(format!("http://{addr}/api/ws-ticket"))
            .bearer_auth("super-secret-bench-token")
            .json(&serde_json::json!({ "scope": scope }))
            .send()
            .await
            .expect("ws ticket")
            .json()
            .await
            .expect("ws ticket json");
        let ticket = ticket_resp["ticket"].as_str().expect("ticket");
        let ws_evil_origin = client
            .get(format!("http://{addr}{ws_path}?ticket={ticket}"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .header("Origin", "https://evil.example")
            .send()
            .await
            .expect("ws evil origin")
            .status();
        assert_eq!(
            ws_evil_origin,
            reqwest::StatusCode::FORBIDDEN,
            "{ws_path} must block cross-origin CSWSH"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
