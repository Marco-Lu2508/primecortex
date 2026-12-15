//! Regression tests for the T8A web-server security fixes:
//! fail-closed auth gate coverage, Host/Origin checks, privileged
//! `full_auto` step-up, WS tickets, webhook signature windows,
//! rate limits, cookie/session/OIDC hardening, provider/MCP
//! step-up, and security headers. Every case here failed (or the
//! vulnerable behaviour was observable) against the pre-fix code.

use super::*;

fn fake_state(token: Option<&str>) -> Arc<WebState> {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let tools = Arc::new(ToolRegistry::new());
    let runner: Arc<dyn TurnRunner> =
        Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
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

/// Item 9: every response carries the security headers.
#[tokio::test]
async fn security_headers_present_on_responses() {
    let (base, abort) = serve(fake_state(None)).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(resp.status(), 200);
    let h = resp.headers();
    let csp = h
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .expect("csp");
    assert!(csp.contains("default-src 'self'"), "csp: {csp}");
    assert!(
        csp.contains("script-src 'self' 'unsafe-inline'"),
        "csp: {csp}"
    );
    assert!(
        csp.contains("style-src 'self' 'unsafe-inline'"),
        "csp: {csp}"
    );
    assert!(csp.contains("img-src 'self' data: blob:"), "csp: {csp}");
    assert!(
        csp.contains("font-src 'self' data: https://fonts.gstatic.com"),
        "csp: {csp}"
    );
    assert!(csp.contains("style-src-elem"), "csp: {csp}");
    assert_eq!(
        h.get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        h.get("referrer-policy").and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        h.get("x-frame-options").and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    abort.abort();
}

/// Item 2: a forged Host header (DNS rebinding shape) gets 421.
#[tokio::test]
async fn forged_host_header_rejected_with_421() {
    let (base, abort) = serve(fake_state(None)).await;
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{base}/api/sessions"))
        .header("Host", "evil.example.com")
        .send()
        .await
        .expect("send");
    assert_eq!(resp.status(), 421, "forged Host must be 421");
    abort.abort();
}

/// Item 2: cross-site mutating request (cookie-bearing Origin) gets 403;
/// same-origin and Bearer requests still pass.
#[tokio::test]
async fn cross_origin_mutation_rejected_bearer_allowed() {
    let (base, abort) = serve(fake_state(Some("tok-x"))).await;
    let host = base.strip_prefix("http://").expect("base").to_owned();
    let client = reqwest::Client::new();
    let cross = client
        .post(format!("{base}/api/sessions"))
        .header("Origin", "https://evil.example.com")
        .bearer_auth("tok-x")
        .send()
        .await
        .expect("send");
    assert_eq!(cross.status(), 403, "cross-origin mutation must be 403");
    let same = client
        .post(format!("{base}/api/sessions"))
        .header("Origin", format!("http://{host}"))
        .bearer_auth("tok-x")
        .send()
        .await
        .expect("send");
    assert_eq!(same.status(), 200, "same-origin mutation must pass");
    let bearer_only = client
        .post(format!("{base}/api/sessions"))
        .bearer_auth("tok-x")
        .send()
        .await
        .expect("send");
    assert_eq!(bearer_only.status(), 200, "Bearer without Origin must pass");
    abort.abort();
}

/// Item 2 (WS): a cookie-authenticated WS upgrade without Origin is rejected.
#[tokio::test]
async fn ws_without_origin_rejected_when_cookie_authenticated() {
    let mut mgr = auth::AuthManager::disabled();
    mgr.password = Some(auth::PasswordAuthConfig {
        username: "admin".to_owned(),
        password_hash: auth::hash_password("pw-123456").expect("hash"),
    });
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    let state = Arc::new(
        WebState::new(store, runner, "fake", "m", None::<String>, "/tmp").with_auth(Arc::new(mgr)),
    );
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    let login = client
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "admin", "password": "pw-123456"}))
        .send()
        .await
        .expect("login");
    assert_eq!(login.status(), 200);
    let cookie = login
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("cookie")
        .split(';')
        .next()
        .expect("pair")
        .to_owned();
    let ws = format!("{base}/api/terminal/ws/term-x");
    let resp = client
        .get(&ws)
        .header(reqwest::header::COOKIE, &cookie)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .expect("ws");
    assert_eq!(resp.status(), 403, "cookie WS without Origin must be 403");
    abort.abort();
}
