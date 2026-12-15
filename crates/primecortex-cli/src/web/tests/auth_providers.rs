//! Cookie-auth login flow and provider allowed-models tests.

use super::*;

#[tokio::test]
async fn cookie_auth_login_protected_route_and_logout_flow() {
    let tmp = std::env::temp_dir().join(format!("pc-web-auth-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
    let tools = Arc::new(ToolRegistry::new());
    let runner: Arc<dyn TurnRunner> =
        Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
    let pw_hash = auth::hash_password("super-secret-42").expect("hash");
    let mut mgr = auth::AuthManager::disabled();
    mgr.password = Some(auth::PasswordAuthConfig {
        username: "admin".to_owned(),
        password_hash: pw_hash,
    });
    let state = Arc::new(
        WebState::new(
            store,
            runner,
            "fake",
            "m1",
            Some("tok-999".to_owned()),
            tmp.to_string_lossy().into_owned(),
        )
        .with_auth(Arc::new(mgr)),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base = format!("http://{addr}");
    let srv = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let client = reqwest::Client::new();
    // 1. Unauthenticated access to gated endpoint -> 401
    let unauth = client
        .get(format!("{base}/api/sessions"))
        .send()
        .await
        .expect("unauth");
    assert_eq!(unauth.status(), 401);

    // 2. Public /api/auth/me reports auth_required=true, authenticated=false, methods
    let me0: serde_json::Value = client
        .get(format!("{base}/api/auth/me"))
        .send()
        .await
        .expect("me0")
        .json()
        .await
        .expect("me0 json");
    assert_eq!(me0["auth_required"], true);
    assert_eq!(me0["authenticated"], false);
    assert_eq!(me0["methods"]["token"], true);
    assert_eq!(me0["methods"]["password"], true);

    // 3. Login with password -> Set-Cookie: pc_session=...; HttpOnly
    let login_resp = client
        .post(format!("{base}/api/auth/login"))
        .json(&serde_json::json!({"username": "admin", "password": "super-secret-42"}))
        .send()
        .await
        .expect("login");
    assert_eq!(login_resp.status(), 200);
    let set_cookie = login_resp
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("Set-Cookie header")
        .to_owned();
    assert!(set_cookie.contains("pc_session="));
    assert!(set_cookie.contains("HttpOnly"));
    let cookie_pair = set_cookie
        .split(';')
        .next()
        .expect("cookie pair")
        .to_owned();

    // 4. Protected route succeeds with HttpOnly session cookie
    let authed = client
        .get(format!("{base}/api/sessions"))
        .header(reqwest::header::COOKIE, &cookie_pair)
        .send()
        .await
        .expect("authed");
    assert_eq!(authed.status(), 200);

    // 5. Logout revokes session -> subsequent request returns 401
    let logout = client
        .post(format!("{base}/api/auth/logout"))
        .header(reqwest::header::ORIGIN, &base)
        .header(reqwest::header::COOKIE, &cookie_pair)
        .send()
        .await
        .expect("logout");
    assert_eq!(logout.status(), 200);

    let after_logout = client
        .get(format!("{base}/api/sessions"))
        .header(reqwest::header::COOKIE, &cookie_pair)
        .send()
        .await
        .expect("after logout");
    assert_eq!(after_logout.status(), 401);

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn provider_allowed_models_are_exclusive_and_filter_non_chat_models() {
    let tmp = std::env::temp_dir().join(format!("pc-web-models-{}", uuid::Uuid::new_v4()));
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
            "openai",
            "gpt-5.2",
            None,
            tmp.to_string_lossy().into_owned(),
        )
        .with_data_dir(tmp.clone()),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let base = format!("http://{addr}");
    let srv = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router(state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let client = reqwest::Client::new();
    // Set explicit allowed_models on `openai` (including an embedding model to test chat filtering)
    let upd = client
        .post(format!("{base}/api/providers/openai/models"))
        .json(&serde_json::json!({
            "allowed_models": ["My-Exact-Deploy", "text-embedding-3-large"],
            "only_discovered": true
        }))
        .send()
        .await
        .expect("update models");
    assert_eq!(upd.status(), 200);

    let provs: serde_json::Value = client
        .get(format!("{base}/api/providers"))
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    let openai = provs["providers"]
        .as_array()
        .expect("arr")
        .iter()
        .find(|p| p["id"] == "openai")
        .expect("openai entry");
    assert_eq!(openai["models_source"], "custom");
    assert_eq!(openai["only_discovered"], true);
    let models: Vec<&str> = openai["models"]
        .as_array()
        .expect("models")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(models.contains(&"My-Exact-Deploy"));
    // Must NOT glue unconfigured models.dev/catalog junk like gpt-3.5-turbo onto allowed_models
    assert!(!models.contains(&"gpt-3.5-turbo"));
    // Chat-filtered list must exclude text-embedding-3-large
    let chat_ids: Vec<&str> = openai["chat_models_info"]
        .as_array()
        .expect("chat_models_info")
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(chat_ids.contains(&"My-Exact-Deploy"));
    assert!(!chat_ids.contains(&"text-embedding-3-large"));

    srv.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}
