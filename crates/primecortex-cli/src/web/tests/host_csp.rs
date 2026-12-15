//! H3/H5 regression tests: the host of `PRIMECORTEX_PUBLIC_URL`
//! joins the Host allowlist, the 421 body names the rejected host
//! and the allowing env var, and `connect-src` is pinned to the
//! validated request Host instead of any-host WebSocket schemes.

use super::*;

fn fake_state(token: Option<&str>) -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    Arc::new(WebState::new(
        store,
        runner,
        "fake",
        "m",
        token.map(ToOwned::to_owned),
        "/tmp",
    ))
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

/// H3(a): with `PRIMECORTEX_PUBLIC_URL` set, its host is allowed.
#[tokio::test]
async fn public_url_host_joins_allowlist() {
    let _env_guard = super::ENV_LOCK.lock().await;
    unsafe { std::env::set_var("PRIMECORTEX_PUBLIC_URL", "http://primecortex-hub:8765") };
    let (base, abort) = serve(fake_state(None)).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/sessions"))
        .header("Host", "primecortex-hub:8765")
        .send()
        .await
        .expect("send");
    unsafe { std::env::remove_var("PRIMECORTEX_PUBLIC_URL") };
    assert_eq!(resp.status(), 200, "public-url host must be allowed");
    abort.abort();
}

/// H3(c): the 421 body names the rejected host and the env var.
#[tokio::test]
async fn host_421_body_names_host_and_env_var() {
    let (base, abort) = serve(fake_state(None)).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/sessions"))
        .header("Host", "evil.example.com")
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 421);
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("evil.example.com"),
        "body must name host:\n{body}"
    );
    assert!(
        body.contains("PRIMECORTEX_WEB_ALLOWED_HOSTS"),
        "body must name the env var:\n{body}"
    );
    abort.abort();
}

/// H5: `connect-src` pins WebSocket schemes to the validated
/// request Host authority; no bare any-host `ws:`/`wss:` tokens.
#[tokio::test]
async fn connect_src_pinned_to_validated_host() {
    let (base, abort) = serve(fake_state(None)).await;
    let authority = base.strip_prefix("http://").expect("base").to_owned();
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health");
    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .expect("csp")
        .to_owned();
    assert!(
        csp.contains(&format!("ws://{authority}")),
        "ws pinned to host:\n{csp}"
    );
    assert!(
        csp.contains(&format!("wss://{authority}")),
        "wss pinned to host:\n{csp}"
    );
    // No bare any-host scheme tokens: `ws:`/`wss:` as a whole token
    // (followed by space or `;`), as opposed to `ws://<host>`.
    assert!(
        !csp.contains(" ws: ") && !csp.contains(" wss: "),
        "bare ws:\n{csp}"
    );
    assert!(
        !csp.contains("ws:;") && !csp.contains("wss:;"),
        "bare ws:\n{csp}"
    );
    assert!(!csp.contains("ws: wss:"), "bare ws pair:\n{csp}");
    abort.abort();
}
