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
    // Strict global CSP (W2 item 6): no inline scripts, no Google
    // Fonts origins anywhere in the policy.
    assert!(csp.contains("script-src 'self';"), "csp: {csp}");
    let script_src = csp
        .split("script-src")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .expect("script-src directive");
    assert!(
        !script_src.contains("unsafe-inline"),
        "script-src must not allow inline scripts: {csp}"
    );
    assert!(!csp.contains("fonts.googleapis.com"), "csp: {csp}");
    assert!(!csp.contains("fonts.gstatic.com"), "csp: {csp}");
    assert!(
        csp.contains("style-src 'self' 'unsafe-inline'"),
        "csp: {csp}"
    );
    assert!(csp.contains("img-src 'self' data: blob:"), "csp: {csp}");
    assert!(csp.contains("font-src 'self' data:;"), "csp: {csp}");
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

/// W2 item 6: the global CSP is exactly the strict form (host
/// pinned in connect-src, no inline script, no Google origins).
#[test]
fn global_csp_exact_form() {
    assert_eq!(
        global_csp("127.0.0.1:8765"),
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
         style-src-elem 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
         media-src 'self' data: blob:; font-src 'self' data:; \
         connect-src 'self' ws://127.0.0.1:8765 wss://127.0.0.1:8765; \
         frame-ancestors 'none'; base-uri 'self'; form-action 'self'"
    );
    assert!(ARTIFACT_CSP.contains("script-src 'unsafe-inline'"));
    assert!(ARTIFACT_CSP.contains("connect-src 'none'"));
    assert!(ARTIFACT_CSP.contains("sandbox allow-scripts"));
    assert!(!ARTIFACT_CSP.contains("allow-same-origin"));
}

/// W2 item 6: canvas artifacts are served on their own route under
/// the artifact CSP (not the global one), unknown ids 404, and
/// the shell carries the global CSP.
#[tokio::test]
async fn canvas_artifact_route_serves_artifact_csp() {
    let (base, abort) = serve(fake_state(None)).await;
    let client = reqwest::Client::new();
    let art = primecortex_tools::upsert_canvas_artifact(
        "CSP Route Probe",
        "page",
        "<html><body><script>1</script>probe</body></html>",
    );
    let resp = client
        .get(format!("{base}/ui/canvas/{}", art.id))
        .send()
        .await
        .expect("canvas");
    assert_eq!(resp.status(), 200);
    let csp = resp
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .expect("artifact csp")
        .to_owned();
    assert_eq!(csp, ARTIFACT_CSP, "handler CSP must survive the middleware");
    let body = resp.text().await.expect("body");
    assert!(body.contains("probe"), "artifact html served: {body}");

    let missing = client
        .get(format!("{base}/ui/canvas/no-such-artifact"))
        .send()
        .await
        .expect("missing");
    assert_eq!(missing.status(), 404);
    abort.abort();
}

/// W2 item 6: self-hosted fonts are served with the woff2 content
/// type and a long cache; fonts.css + OFL license are served too;
/// the shell HTML references no Google Fonts origin.
#[tokio::test]
async fn self_hosted_fonts_served_with_long_cache() {
    let (base, abort) = serve(fake_state(None)).await;
    let client = reqwest::Client::new();

    let font = client
        .get(format!("{base}/ui/fonts/inter-latin.woff2"))
        .send()
        .await
        .expect("font");
    assert_eq!(font.status(), 200);
    assert_eq!(
        font.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("font/woff2")
    );
    assert_eq!(
        font.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("public, max-age=31536000, immutable")
    );
    let bytes = font.bytes().await.expect("font bytes");
    assert!(bytes.starts_with(b"wOF2"), "woff2 magic");

    let css = client
        .get(format!("{base}/ui/css/fonts.css"))
        .send()
        .await
        .expect("fonts.css");
    assert_eq!(css.status(), 200);
    let css_text = css.text().await.expect("css");
    assert!(css_text.contains("/ui/fonts/inter-latin.woff2"));
    assert!(css_text.contains("/ui/fonts/jetbrains-mono-latin.woff2"));
    assert!(css_text.contains("/ui/fonts/newsreader-latin.woff2"));

    let ofl = client
        .get(format!("{base}/ui/fonts/OFL.txt"))
        .send()
        .await
        .expect("ofl");
    assert_eq!(ofl.status(), 200);
    let ofl_text = ofl.text().await.expect("ofl");
    assert!(ofl_text.contains("SIL Open Font License"));

    let shell = client.get(format!("{base}/")).send().await.expect("shell");
    let html = shell.text().await.expect("html");
    assert!(!html.contains("fonts.googleapis.com"));
    assert!(!html.contains("fonts.gstatic.com"));
    assert!(html.contains(r#"href="/ui/css/fonts.css""#));
    abort.abort();
}
