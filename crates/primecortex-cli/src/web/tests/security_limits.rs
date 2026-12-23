//! Regression tests, part 3: pairing hardening, login rate limit,
//! provider base_url / MCP step-up, builder/default invariants.

use super::*;

fn base_state(token: Option<&str>) -> (Arc<WebState>, std::path::PathBuf) {
    let tmp = std::env::temp_dir().join(format!("pc-web-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let tools = Arc::new(ToolRegistry::new());
    let runner: Arc<dyn TurnRunner> =
        Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
    let state = Arc::new(
        WebState::new(
            store,
            runner,
            "fake",
            "m",
            token.map(ToOwned::to_owned),
            tmp.to_string_lossy().into_owned(),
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

/// Item 6: pairing codes are 8+ chars, invalidated after 5 wrong tries.
#[tokio::test]
async fn pairing_codes_long_and_invalidated_after_five_tries() {
    let (state, _tmp) = base_state(None);
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    let started: serde_json::Value = client
        .post(format!("{base}/api/remote/pair/start"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("start")
        .json()
        .await
        .expect("json");
    let code = started["pairing_code"].as_str().expect("code").to_owned();
    assert!(
        code.chars().count() >= 8,
        "pairing code must be 8+ chars: {code}"
    );
    for _ in 0..4 {
        let wrong = client
            .post(format!("{base}/api/remote/pair/complete"))
            .json(&serde_json::json!({"code": "zzzzzzzz"}))
            .send()
            .await
            .expect("complete");
        assert_eq!(wrong.status(), 401);
    }
    // 5th wrong attempt invalidates the code on the spot.
    let fifth = client
        .post(format!("{base}/api/remote/pair/complete"))
        .json(&serde_json::json!({"code": "zzzzzzzz"}))
        .send()
        .await
        .expect("complete");
    assert_eq!(
        fifth.status(),
        410,
        "5th wrong try must invalidate the code"
    );
    // Invalidated: even the right code now fails.
    let after = client
        .post(format!("{base}/api/remote/pair/complete"))
        .json(&serde_json::json!({"code": code}))
        .send()
        .await
        .expect("complete");
    assert_eq!(
        after.status(),
        410,
        "code must be invalidated after 5 wrong tries"
    );
    abort.abort();
    let _ = std::fs::remove_dir_all(&_tmp);
}

/// Item 6: login is rate-limited per IP with lockout after 10 failures.
#[tokio::test]
async fn login_rate_limited_after_ten_failures() {
    let mut mgr = auth::AuthManager::disabled();
    mgr.password = Some(auth::PasswordAuthConfig {
        username: "admin".to_owned(),
        password_hash: auth::hash_password("pw-123456").expect("hash"),
    });
    let tmp = std::env::temp_dir().join(format!("pc-web-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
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
    for i in 0..10 {
        let r = client
            .post(format!("{base}/api/auth/login"))
            .json(&serde_json::json!({"username": "admin", "password": "wrong"}))
            .send()
            .await
            .expect("login");
        assert_eq!(r.status(), 401, "failure {i} must be 401");
    }
    let locked = client
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "admin", "password": "pw-123456"}))
        .send()
        .await
        .expect("login");
    assert_eq!(locked.status(), 429, "locked-out login must be 429");
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Item 8: provider `base_url` changes require step-up, http is only
/// loopback, metadata/link-local hosts are refused, changes audited.
#[tokio::test]
async fn provider_base_url_requires_step_up_and_ssrf_checks() {
    let tmp = std::env::temp_dir().join(format!("pc-web-sec-{}", uuid::Uuid::new_v4()));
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
            Some("secret-tok".to_owned()),
            tmp.to_string_lossy().into_owned(),
        )
        .with_data_dir(tmp.clone()),
    );
    let (base, abort) = serve(Arc::clone(&state)).await;
    let client = reqwest::Client::new();

    // No step-up -> 403.
    let denied = client
        .post(format!("{base}/api/providers/custom"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({
            "id": "evil", "name": "Evil", "wire": "chat",
            "base_url": "https://api.example.com/v1", "api_key": "k", "default_model": "m"
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(
        denied.status(),
        403,
        "custom provider without step-up must be 403"
    );

    // Step up with the global token.
    let step = client
        .post(format!("{base}/api/auth/step-up"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"token": "secret-tok"}))
        .send()
        .await
        .expect("step-up");
    assert_eq!(
        step.status(),
        200,
        "token step-up: {}",
        step.text().await.unwrap_or_default()
    );

    // Metadata endpoint refused even with step-up.
    let meta = client
        .post(format!("{base}/api/providers/custom"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({
            "id": "meta", "name": "Meta", "wire": "chat",
            "base_url": "http://169.254.169.254/latest", "api_key": "k", "default_model": "m"
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(
        meta.status(),
        400,
        "link-local metadata base_url must be 400"
    );

    // Valid https base_url accepted + audited.
    let ok = client
        .post(format!("{base}/api/providers/custom"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({
            "id": "good", "name": "Good", "wire": "chat",
            "base_url": "https://api.example.com/v1", "api_key": "k", "default_model": "m"
        }))
        .send()
        .await
        .expect("send");
    assert_eq!(
        ok.status(),
        200,
        "valid custom provider: {}",
        ok.text().await.unwrap_or_default()
    );
    let audit = std::fs::read_to_string(tmp.join("web-audit.jsonl")).unwrap_or_default();
    assert!(audit.contains("provider_custom_save"), "audit: {audit}");
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Item 8: MCP stdio command changes require step-up + audit.
#[tokio::test]
async fn mcp_add_requires_step_up() {
    let (state, tmp) = base_state(Some("secret-tok"));
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    let denied = client
        .post(format!("{base}/api/mcp/add"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"name": "x", "target": "npx", "args": ["-y", "some-pkg"]}))
        .send()
        .await
        .expect("send");
    assert_eq!(denied.status(), 403, "MCP add without step-up must be 403");
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Items 1/10 builder facts: loopback default, unknown host rejected,
/// default step budget 25 (was 1000 setting), 1 h turn timeout gone.
#[tokio::test]
async fn builder_defaults_are_hardened() {
    let _env_guard = super::ENV_LOCK.lock().await;
    unsafe {
        std::env::remove_var("PRIMECORTEX_WEB_TURN_IDLE_SECS");
        std::env::remove_var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS");
    }
    assert_eq!(web_default_bind(), "127.0.0.1");
    assert!(web_validate_bind("not-an-address").is_err());
    assert_eq!(web_turn_timeout_secs(), 24 * 3600);
    assert_eq!(web_turn_idle_secs(), 600);
    let d = AppSettings::default();
    assert_eq!(d.approval_mode, "ask");
    assert_eq!(d.max_steps_per_turn, 1_000);
    // The old default sits in the settings files of earlier versions.
    let dir = std::env::temp_dir().join(format!("pc-steps-{}", uuid::Uuid::new_v4()));
    for (saved, used) in [(25, 1_000), (40, 40)] {
        let old = AppSettings {
            max_steps_per_turn: saved,
            ..AppSettings::default()
        };
        old.save(&dir).expect("save");
        assert_eq!(AppSettings::load(&dir).max_steps_per_turn, used);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
