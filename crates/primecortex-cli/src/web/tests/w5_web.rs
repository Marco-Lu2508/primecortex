//! W5-T24 WEB findings, part 1: paired-device scoping (WEB-1),
//! canvas gating (WEB-4), Origin authority match (WEB-7), browser
//! profile id validation (WEB-8), workspace walker symlink safety
//! (WEB-11).

use super::*;

fn base_state(token: Option<&str>, cwd: &str) -> (Arc<WebState>, std::path::PathBuf) {
    let tmp = std::env::temp_dir().join(format!("pc-w5-web-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    let state = Arc::new(
        WebState::new(
            store,
            runner,
            "fake",
            "m",
            token.map(ToOwned::to_owned),
            cwd.to_owned(),
        )
        .with_data_dir(tmp.clone()),
    );
    (state, tmp)
}

async fn serve(state: Arc<WebState>) -> (String, tokio::task::AbortHandle) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });
    (format!("http://{addr}"), srv.abort_handle())
}

/// WEB-1: a paired-device credential is scoped to the remote
/// stream/steer/devices surfaces; it must not open the terminal,
/// provider config, or approval endpoints.
#[tokio::test]
async fn device_credential_scoped_to_remote_surfaces() {
    let (state, _tmp) = base_state(Some("secret-tok"), "/tmp");
    let session = Session::new_draft("fake", "m", "/tmp");
    let sid = session.id;
    state.store.save(&session, &[]).expect("save session");
    let steerable = state
        .remote
        .pair("code", Some("phone".into()))
        .await
        .expect("pair steerable");
    let view_only = state
        .remote
        .pair("code", Some("viewer".into()))
        .await
        .expect("pair viewer");
    {
        let mut devices = state.remote.devices.lock().await;
        if let Some(dev) = devices.get_mut(&view_only.id) {
            dev.can_steer = false;
        }
    }
    let (base, abort) = serve(Arc::clone(&state)).await;
    let client = reqwest::Client::new();

    // Device credential on a non-remote surface: 401.
    let terminal = client
        .get(format!("{base}/api/terminal/sessions"))
        .header("x-primecortex-device", &steerable.credential)
        .send()
        .await
        .expect("terminal");
    assert_eq!(terminal.status(), 401, "device must not open terminal API");

    // Device credential on the device list: allowed.
    let devices = client
        .get(format!("{base}/api/remote/devices"))
        .header("x-primecortex-device", &steerable.credential)
        .send()
        .await
        .expect("devices");
    assert_eq!(devices.status(), 200, "device list is a remote surface");

    // can_steer=false device steering: 403.
    let steer_denied = client
        .post(format!("{base}/api/sessions/{sid}/steer"))
        .header("x-primecortex-device", &view_only.credential)
        .json(&serde_json::json!({"text": "steer from viewer"}))
        .send()
        .await
        .expect("steer denied");
    assert_eq!(steer_denied.status(), 403, "can_steer=false must not steer");

    // can_steer=true device steering: allowed.
    let steer_ok = client
        .post(format!("{base}/api/sessions/{sid}/steer"))
        .header("x-primecortex-device", &steerable.credential)
        .json(&serde_json::json!({"text": "steer from phone"}))
        .send()
        .await
        .expect("steer ok");
    assert_eq!(steer_ok.status(), 200, "can_steer=true device may steer");
    abort.abort();
}

/// WEB-4: `GET /ui/canvas/{id}` sits behind the same token gate as
/// `/api/canvas`; without a credential it is 401 even with a
/// guessable slug id.
#[tokio::test]
async fn canvas_artifact_requires_auth() {
    let (state, _tmp) = base_state(Some("secret-tok"), "/tmp");
    let art = primecortex_tools::upsert_canvas_artifact(
        &format!("W5 Canvas Probe {}", uuid::Uuid::new_v4().simple()),
        "page",
        "<html><body>w5-canvas-probe</body></html>",
    );
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();

    let unauth = client
        .get(format!("{base}/ui/canvas/{}", art.id))
        .send()
        .await
        .expect("unauth canvas");
    assert_eq!(unauth.status(), 401, "canvas read must be gated");

    let auth = client
        .get(format!("{base}/ui/canvas/{}", art.id))
        .bearer_auth("secret-tok")
        .send()
        .await
        .expect("auth canvas");
    assert_eq!(auth.status(), 200);
    let body = auth.text().await.expect("body");
    assert!(body.contains("w5-canvas-probe"), "artifact body: {body}");
    abort.abort();
}

/// WEB-7: Origin must match the request Host authority including
/// port; `http://localhost:<other-port>` is cross-origin here.
#[tokio::test]
async fn origin_port_must_match_host_authority() {
    let (state, _tmp) = base_state(None, "/tmp");
    let (base, abort) = serve(state).await;
    let authority = base.strip_prefix("http://").expect("base").to_owned();
    let client = reqwest::Client::new();

    let wrong_port = client
        .post(format!("{base}/api/sessions"))
        .header("Origin", "http://localhost:1")
        .send()
        .await
        .expect("wrong port origin");
    assert_eq!(
        wrong_port.status(),
        403,
        "Origin on another localhost port must be refused"
    );

    let same = client
        .post(format!("{base}/api/sessions"))
        .header("Origin", format!("http://{authority}"))
        .send()
        .await
        .expect("same origin");
    assert_eq!(same.status(), 200, "exact-authority Origin must pass");
    abort.abort();
}

/// WEB-8: a traversal browser session id must be refused before any
/// profile path is built from it.
#[tokio::test]
async fn browser_open_rejects_traversal_id() {
    let (state, _tmp) = base_state(None, "/tmp");
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    for bad_id in ["../../x", "a/b", "..", "with space"] {
        let resp = client
            .post(format!("{base}/api/browser/open"))
            .json(&serde_json::json!({"id": bad_id, "url": "https://example.com"}))
            .send()
            .await
            .expect("browser open");
        assert_eq!(resp.status(), 400, "id {bad_id:?} must be 400");
        let body = resp.text().await.expect("body");
        assert!(
            body.contains("invalid browser session id"),
            "id {bad_id:?} must fail id validation, got: {body}"
        );
    }
    abort.abort();
}

/// WEB-11: the workspace walker must not follow symlinked dirs
/// (cycle) or list files through symlinks.
#[cfg(unix)]
#[tokio::test]
async fn workspace_files_does_not_follow_symlinks() {
    let root = std::env::temp_dir().join(format!("pc-w5-ws-{}", uuid::Uuid::new_v4()));
    let ws = root.join("ws");
    let x = ws.join("x");
    std::fs::create_dir_all(&x).expect("mkdir x");
    std::fs::write(x.join("a.txt"), "alpha").expect("write a");
    std::fs::write(root.join("outside.txt"), "outside").expect("write outside");
    std::os::unix::fs::symlink(&x, x.join("loop")).expect("symlink loop");
    std::os::unix::fs::symlink(root.join("outside.txt"), x.join("out-link"))
        .expect("symlink out-link");

    let (state, _tmp) = base_state(None, &ws.to_string_lossy());
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/workspace/files"))
        .send()
        .await
        .expect("workspace files");
    assert_eq!(resp.status(), 200);
    let json: serde_json::Value = resp.json().await.expect("json");
    let files: Vec<&str> = json["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    abort.abort();
    let _ = std::fs::remove_dir_all(&root);
    assert!(files.contains(&"x/a.txt"), "real file listed: {files:?}");
    assert!(
        !files.iter().any(|f| f.contains("loop")),
        "symlink cycle must not be walked: {files:?}"
    );
    assert!(
        !files.iter().any(|f| f.contains("out-link")),
        "symlink to outside must not be listed: {files:?}"
    );
}
