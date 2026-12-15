// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Wave-6.6 HTTP tests: remote-control pairing (one-time code,
//! single-use credential), live-transcript SSE (replay + live
//! fan-out), steer into the next turn, revoke, token gate — all
//! against loopback (127.0.0.1, ephemeral ports) with the fake
//! provider. This is the *local* variant: no cloud, no discovery.

use primecortex_cli::web::{AgentTurnRunner, WebState, router};
use primecortex_core::{AgentConfig, SessionStore};
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::builtin_registry;
use std::sync::Arc;

fn temp_cwd(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pc-web66-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize()
        .expect("canonical")
        .to_string_lossy()
        .into_owned()
}

fn test_state(
    provider: Arc<dyn primecortex_provider::Provider>,
    token: Option<String>,
    cwd: &str,
) -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let tools = Arc::new(builtin_registry());
    let hub = Arc::new(primecortex_cli::web::RemoteHub::new());
    let runner = Arc::new(
        AgentTurnRunner::new(Arc::clone(&provider), tools.clone(), AgentConfig::default())
            .with_store(store.clone())
            .with_remote(hub.clone()),
    );
    let state = WebState::new(store, runner, "fake", "fake-model", token, cwd.to_owned())
        .with_remote_hub(hub)
        .with_delegation_runtime(provider, tools, AgentConfig::default());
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

/// Pair a fresh device through the real HTTP flow; returns
/// (device_id, credential).
async fn pair_device(client: &reqwest::Client, base: &str, label: &str) -> (String, String) {
    let start: serde_json::Value = client
        .post(format!("{base}/api/remote/pair/start"))
        .json(&serde_json::json!({"label": label}))
        .send()
        .await
        .expect("pair start")
        .error_for_status()
        .expect("pair start ok")
        .json()
        .await
        .expect("pair start json");
    let code = start["pairing_code"].as_str().expect("code").to_owned();
    assert_eq!(code.len(), 10, "one-time code is 10 CSPRNG chars: {code}");
    let done: serde_json::Value = client
        .post(format!("{base}/api/remote/pair/complete"))
        .json(&serde_json::json!({"code": code, "label": label}))
        .send()
        .await
        .expect("pair complete")
        .error_for_status()
        .expect("pair complete ok")
        .json()
        .await
        .expect("pair complete json");
    let device_id = done["device_id"].as_str().expect("device id").to_owned();
    let credential = done["credential"].as_str().expect("credential").to_owned();
    assert!(
        credential.starts_with("pcdev-"),
        "credential shape: {credential}"
    );
    (device_id, credential)
}

#[tokio::test]
async fn pairing_code_is_single_use_and_wrong_code_refused() {
    let cwd = temp_cwd("pair");
    let state = test_state(Arc::new(FakeProvider::text_only("ready")), None, &cwd);
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    // Complete without start -> 410 Gone (honest, no pairing pending).
    let early = client
        .post(format!("{base}/api/remote/pair/complete"))
        .json(&serde_json::json!({"code": "123456"}))
        .send()
        .await
        .expect("early complete");
    assert_eq!(early.status().as_u16(), 410);

    let start: serde_json::Value = client
        .post(format!("{base}/api/remote/pair/start"))
        .json(&serde_json::json!({"label": "phone"}))
        .send()
        .await
        .expect("start")
        .json()
        .await
        .expect("start json");
    let code = start["pairing_code"].as_str().expect("code").to_owned();

    // Wrong code -> 401, pairing still pending.
    let wrong_code = if code == "000000" { "111111" } else { "000000" };
    let wrong = client
        .post(format!("{base}/api/remote/pair/complete"))
        .json(&serde_json::json!({"code": wrong_code}))
        .send()
        .await
        .expect("wrong code");
    assert_eq!(wrong.status().as_u16(), 401);

    // Correct code -> credential shown once.
    let done: serde_json::Value = client
        .post(format!("{base}/api/remote/pair/complete"))
        .json(&serde_json::json!({"code": code, "label": "phone"}))
        .send()
        .await
        .expect("complete")
        .error_for_status()
        .expect("complete ok")
        .json()
        .await
        .expect("done json");
    let credential = done["credential"].as_str().expect("credential").to_owned();
    let device_id = done["device_id"].as_str().expect("id").to_owned();

    // Single-use: the same code again -> 410 (no longer pending).
    let reuse = client
        .post(format!("{base}/api/remote/pair/complete"))
        .json(&serde_json::json!({"code": code}))
        .send()
        .await
        .expect("reuse");
    assert_eq!(reuse.status().as_u16(), 410);

    // Device list hides the credential.
    let list: serde_json::Value = client
        .get(format!("{base}/api/remote/devices"))
        .send()
        .await
        .expect("list devices")
        .json()
        .await
        .expect("list json");
    let entry = list["devices"]
        .as_array()
        .expect("devices array")
        .iter()
        .find(|d| d["id"] == device_id)
        .expect("paired device listed");
    assert_eq!(entry["label"], serde_json::json!("phone"));
    assert!(
        entry["credential"]
            .as_str()
            .unwrap_or_default()
            .contains("hidden"),
        "credential must be hidden in listings: {entry}"
    );
    assert!(
        !entry.to_string().contains(&credential),
        "credential must never leak in listings: {entry}"
    );

    handle.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_transcript_replay_then_live_events_and_steer() {
    let cwd = temp_cwd("live");
    let state = test_state(Arc::new(FakeProvider::text_only("live hello")), None, &cwd);
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    let created: serde_json::Value = client
        .post(format!("{base}/api/sessions"))
        .header("Authorization", "Bearer global-secret")
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["session"]["id"].as_str().expect("id").to_owned();

    // First turn (primary tab) so history exists for replay.
    let first = client
        .post(format!("{base}/api/sessions/{id}/chat"))
        .json(&serde_json::json!({"text": "first question"}))
        .send()
        .await
        .expect("first chat");
    assert!(first.status().is_success());
    let first_body = first.text().await.expect("first body");
    assert!(
        first_body.contains("live hello"),
        "first body:\n{first_body}"
    );

    // Remote stream: replay must contain the stored history.
    let mut stream_resp = client
        .get(format!("{base}/api/sessions/{id}/remote-stream"))
        .send()
        .await
        .expect("remote stream");
    assert!(stream_resp.status().is_success());
    let ct = stream_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(ct.contains("text/event-stream"), "content-type {ct}");
    let mut replay = String::new();
    // Read until replay frames arrived (bounded).
    for _ in 0..20 {
        match tokio::time::timeout(std::time::Duration::from_millis(200), stream_resp.chunk()).await
        {
            Ok(Ok(Some(chunk))) => {
                replay.push_str(std::str::from_utf8(&chunk).expect("utf8"));
                if replay.contains("first question") && replay.contains("live hello") {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(replay.contains("first question"), "replay user:\n{replay}");
    assert!(replay.contains("live hello"), "replay assistant:\n{replay}");

    // Steer from a paired device with its credential header.
    let (_device_id, credential) = pair_device(&client, &base, "tablet").await;
    let steer = client
        .post(format!("{base}/api/sessions/{id}/steer"))
        .header("X-PrimeCortex-Device", &credential)
        .json(&serde_json::json!({"text": "focus on the tests please"}))
        .send()
        .await
        .expect("steer");
    assert!(
        steer.status().is_success(),
        "steer status {}",
        steer.status()
    );

    // The steer fans out live on the remote stream.
    let mut live = String::new();
    for _ in 0..20 {
        match tokio::time::timeout(std::time::Duration::from_millis(300), stream_resp.chunk()).await
        {
            Ok(Ok(Some(chunk))) => {
                live.push_str(std::str::from_utf8(&chunk).expect("utf8"));
                if live.contains("remote_steer") {
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(live.contains("remote_steer"), "live steer frame:\n{live}");
    assert!(
        live.contains("focus on the tests"),
        "live steer text:\n{live}"
    );
    // The raw credential must never appear as the steer label.
    assert!(!live.contains(&credential), "credential leaked:\n{live}");

    // Next chat turn consumes the steer as a system note (visible in
    // the persisted history the runner sent to the model is proven
    // by the steer already queued — assert via a second remote
    // stream replay containing the steer marker after the turn).
    let second = client
        .post(format!("{base}/api/sessions/{id}/chat"))
        .json(&serde_json::json!({"text": "second question"}))
        .send()
        .await
        .expect("second chat");
    let second_body = second.text().await.expect("second body");
    assert!(second_body.contains("live hello"), "second:\n{second_body}");

    let shown: serde_json::Value = client
        .get(format!("{base}/api/sessions/{id}"))
        .send()
        .await
        .expect("show")
        .json()
        .await
        .expect("show json");
    let joined = shown["messages"].to_string();
    assert!(
        joined.contains("[steer from"),
        "steer must land in history as a system note: {joined}"
    );
    assert!(joined.contains("focus on the tests please"), "{joined}");

    handle.abort();
}

#[tokio::test]
async fn revoke_kills_credential_and_token_gate_still_applies() {
    let cwd = temp_cwd("revoke");
    let state = test_state(
        Arc::new(FakeProvider::text_only("ready")),
        Some("global-secret".to_owned()),
        &cwd,
    );
    let (base, handle) = serve(state).await;
    let client = reqwest::Client::new();

    // Without token or credential: 401 even for pairing endpoints.
    let unauth = client
        .post(format!("{base}/api/remote/pair/start"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("unauth start");
    assert_eq!(unauth.status().as_u16(), 401);

    let start: serde_json::Value = client
        .post(format!("{base}/api/remote/pair/start"))
        .header("Authorization", "Bearer global-secret")
        .json(&serde_json::json!({"label": "laptop"}))
        .send()
        .await
        .expect("start")
        .error_for_status()
        .expect("start ok")
        .json()
        .await
        .expect("start json");
    let code = start["pairing_code"].as_str().expect("code").to_owned();
    let done: serde_json::Value = client
        .post(format!("{base}/api/remote/pair/complete"))
        .header("Authorization", "Bearer global-secret")
        .json(&serde_json::json!({"code": code, "label": "laptop"}))
        .send()
        .await
        .expect("complete")
        .error_for_status()
        .expect("complete ok")
        .json()
        .await
        .expect("done json");
    let device_id = done["device_id"].as_str().expect("id").to_owned();
    let credential = done["credential"].as_str().expect("credential").to_owned();

    let created: serde_json::Value = client
        .post(format!("{base}/api/sessions"))
        .header("Authorization", "Bearer global-secret")
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("create json");
    let id = created["session"]["id"].as_str().expect("id").to_owned();

    // Paired credential alone passes the gate (no global token).
    let via_device = client
        .post(format!("{base}/api/sessions/{id}/steer"))
        .header("X-PrimeCortex-Device", &credential)
        .json(&serde_json::json!({"text": "hello from device"}))
        .send()
        .await
        .expect("steer via device");
    assert!(
        via_device.status().is_success(),
        "status {}",
        via_device.status()
    );

    // Revoke (via global token), then the credential must die.
    let revoked = client
        .delete(format!("{base}/api/remote/devices/{device_id}"))
        .header("Authorization", "Bearer global-secret")
        .send()
        .await
        .expect("revoke");
    assert!(revoked.status().is_success());
    let after = client
        .post(format!("{base}/api/sessions/{id}/steer"))
        .header("X-PrimeCortex-Device", &credential)
        .json(&serde_json::json!({"text": "should fail"}))
        .send()
        .await
        .expect("steer after revoke");
    assert_eq!(
        after.status().as_u16(),
        401,
        "revoked credential must be refused"
    );
    // Unknown device revoke: honest 404.
    let unknown = client
        .delete(format!("{base}/api/remote/devices/dev-nope"))
        .header("Authorization", "Bearer global-secret")
        .send()
        .await
        .expect("revoke unknown");
    assert_eq!(unknown.status().as_u16(), 404);
    // Bad device credential on remote-stream (no global token): 401.
    let bad_stream = client
        .get(format!("{base}/api/sessions/{id}/remote-stream"))
        .header("X-PrimeCortex-Device", "pcdev-bogus")
        .send()
        .await
        .expect("bad credential stream");
    assert_eq!(bad_stream.status().as_u16(), 401);

    handle.abort();
}
