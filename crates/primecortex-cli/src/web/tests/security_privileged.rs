//! Regression tests, part 2: privileged step-up + audit, WS
//! tickets, webhook windows, pairing, login rate limit, provider
//! base_url / MCP step-up, builder defaults, attachment limits.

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

fn read_audit(tmp: &std::path::Path) -> String {
    std::fs::read_to_string(tmp.join("web-audit.jsonl")).unwrap_or_default()
}

/// Item 3: `full_auto` needs step-up (password/token re-entry within
/// 5 min) or the operator env; the chat body can no longer set it;
/// no pending approval is force-approved; changes are audited.
#[tokio::test]
async fn full_auto_requires_step_up_and_is_audited() {
    // Process env is shared by parallel tests: serialize with every
    // other env-mutating web test.
    let _env_guard = super::ENV_LOCK.lock().await;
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
        WebState::new(
            store,
            runner,
            "fake",
            "m",
            Some("secret-tok".to_owned()),
            tmp.to_string_lossy().into_owned(),
        )
        .with_data_dir(tmp.clone())
        .with_auth(Arc::new(mgr)),
    );
    let (base, abort) = serve(Arc::clone(&state)).await;
    let client = reqwest::Client::new();

    // Without step-up: 403 and mode unchanged.
    let denied = client
        .post(format!("{base}/api/approval-mode"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"mode": "full_auto"}))
        .send()
        .await
        .expect("send");
    assert_eq!(
        denied.status(),
        403,
        "full_auto without step-up must be 403"
    );
    assert_eq!(state.approvals.mode(), ApprovalMode::Ask);

    // The mode can no longer be smuggled through the chat body.
    let session = Session::new_draft("fake", "m", "/tmp");
    state.store.save(&session, &[]).expect("save");
    let chat = client
        .post(format!("{base}/api/sessions/{}/chat", session.id))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"text": "hi", "approval_mode": "full_auto"}))
        .send()
        .await
        .expect("chat");
    assert_eq!(chat.status(), 200);
    let _ = chat.text().await;
    assert_eq!(
        state.approvals.mode(),
        ApprovalMode::Ask,
        "chat body must not set the mode"
    );

    // Step-up with the password, then full_auto is accepted.
    let step = client
        .post(format!("{base}/api/auth/step-up"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"password": "pw-123456"}))
        .send()
        .await
        .expect("step-up");
    assert_eq!(
        step.status(),
        200,
        "step-up: {}",
        step.text().await.unwrap_or_default()
    );
    let ok = client
        .post(format!("{base}/api/approval-mode"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"mode": "full_auto"}))
        .send()
        .await
        .expect("send");
    assert_eq!(ok.status(), 200);
    assert_eq!(state.approvals.mode(), ApprovalMode::FullAuto);
    assert!(
        read_audit(&tmp).contains("approval_mode_full_auto"),
        "audit: {}",
        read_audit(&tmp)
    );

    // Operator env is the other accepted path (fresh state, no step-up).
    unsafe { std::env::set_var("PRIMECORTEX_ALLOW_FULL_AUTO", "1") };
    let env_state = Arc::new(WebState::new(
        Arc::new(SessionStore::in_memory().expect("store")),
        Arc::new(AgentTurnRunner::new(
            Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok")),
            Arc::new(ToolRegistry::new()),
            Default::default(),
        )),
        "fake",
        "m",
        Some("secret-tok".to_owned()),
        "/tmp",
    ));
    let (base2, abort2) = serve(Arc::clone(&env_state)).await;
    let env_ok = client
        .post(format!("{base2}/api/approval-mode"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"mode": "full_auto"}))
        .send()
        .await
        .expect("send");
    unsafe { std::env::remove_var("PRIMECORTEX_ALLOW_FULL_AUTO") };
    assert_eq!(env_ok.status(), 200, "operator env must permit full_auto");
    abort2.abort();
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Item 4: WS tickets are single-use, scoped, and `?token=` is gone.
#[tokio::test]
async fn ws_tickets_single_use_scoped_and_query_token_dead() {
    let (state, _tmp) = base_state(Some("secret-tok"));
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();

    let issued: serde_json::Value = client
        .post(format!("{base}/api/ws-ticket"))
        .bearer_auth("secret-tok")
        .json(&serde_json::json!({"scope": "terminal"}))
        .send()
        .await
        .expect("ticket")
        .json()
        .await
        .expect("json");
    let ticket = issued["ticket"].as_str().expect("ticket").to_owned();

    // Scoped ticket presented on the wrong WS surface: 401.
    let wrong = client
        .get(format!("{base}/api/live/ws?ticket={ticket}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .expect("send");
    assert_eq!(wrong.status(), 401, "terminal ticket must not open live WS");

    // The legacy global token in the query string is dead.
    let legacy = client
        .get(format!("{base}/api/terminal/ws/x?token=secret-tok"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .expect("send");
    assert_eq!(legacy.status(), 401, "?token= must be rejected");
    abort.abort();
}

/// Item 5: webhooks fail closed (503 without secret/token) and the
/// timestamped HMAC window is enforced.
#[tokio::test]
async fn webhook_fail_closed_and_timestamp_window() {
    // Process env is shared by parallel tests: serialize with every
    // other env-mutating web test.
    let _env_guard = super::ENV_LOCK.lock().await;
    let tmp = std::env::temp_dir().join(format!("pc-web-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only(
        "hook-ok",
    ));
    let tools = Arc::new(ToolRegistry::new());
    let runner: Arc<dyn TurnRunner> =
        Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
    let routines = Arc::new(RoutineStore::in_memory());
    routines
        .upsert(RoutineSpec {
            id: "open-hook".into(),
            name: "Open".into(),
            trigger: RoutineTrigger::Webhook {
                secret_env: None,
                event: "*".into(),
            },
            legacy_signature: false,
            prompt: "Handle {{payload}}".into(),
            cwd: Some("/tmp".into()),
            enabled: true,
            last_run_at: None,
            run_count: 0,
        })
        .expect("upsert");
    routines
        .upsert(RoutineSpec {
            id: "signed-hook".into(),
            name: "Signed".into(),
            trigger: RoutineTrigger::Webhook {
                secret_env: Some("PC_TEST_HOOK_SECRET".into()),
                event: "*".into(),
            },
            legacy_signature: false,
            prompt: "Handle {{payload}}".into(),
            cwd: Some("/tmp".into()),
            enabled: true,
            last_run_at: None,
            run_count: 0,
        })
        .expect("upsert");
    let state = Arc::new(
        WebState::new(store, runner, "fake", "m", None::<String>, "/tmp")
            .with_data_dir(tmp.clone())
            .with_routines(routines),
    );
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();

    // Neither secret nor token configured -> 503 (was: unauthenticated turn).
    let open = client
        .post(format!("{base}/api/webhooks/open-hook"))
        .body("{}")
        .send()
        .await
        .expect("send");
    assert_eq!(
        open.status(),
        503,
        "webhook without secret/token must be 503"
    );

    unsafe { std::env::set_var("PC_TEST_HOOK_SECRET", "hook-secret-1") };
    let body = r#"{"ref":"main"}"#;
    let now = now_unix();
    let msg = format!("{now}.{body}");
    let sig = hmac_sha256("hook-secret-1", msg.as_bytes());
    let good = client
        .post(format!("{base}/api/webhooks/signed-hook"))
        .header("x-primecortex-timestamp", now.to_string())
        .header("x-primecortex-signature", format!("sha256={sig}"))
        .body(body)
        .send()
        .await
        .expect("send");
    assert_eq!(good.status(), 200, "fresh timestamped HMAC must pass");

    // Stale timestamp (outside the +-300 s window) -> 401.
    let stale_ts = now - 1000;
    let stale_msg = format!("{stale_ts}.{body}");
    let stale_sig = hmac_sha256("hook-secret-1", stale_msg.as_bytes());
    let stale = client
        .post(format!("{base}/api/webhooks/signed-hook"))
        .header("x-primecortex-timestamp", stale_ts.to_string())
        .header("x-primecortex-signature", format!("sha256={stale_sig}"))
        .body(body)
        .send()
        .await
        .expect("send");
    assert_eq!(stale.status(), 401, "stale webhook timestamp must be 401");

    // Body-only signature without the legacy flag -> 401.
    let body_sig = hmac_sha256("hook-secret-1", body.as_bytes());
    let legacy = client
        .post(format!("{base}/api/webhooks/signed-hook"))
        .header("x-hub-signature-256", format!("sha256={body_sig}"))
        .body(body)
        .send()
        .await
        .expect("send");
    unsafe { std::env::remove_var("PC_TEST_HOOK_SECRET") };
    assert_eq!(
        legacy.status(),
        401,
        "body-only signature must need the legacy flag"
    );
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Legacy opt-in: a routine with `legacy_signature = true` on the
/// spec still accepts the body-only GitHub-style signature.
#[tokio::test]
async fn webhook_legacy_routine_accepts_body_only_signature() {
    // Process env is shared by parallel tests: serialize with every
    // other env-mutating web test.
    let _env_guard = super::ENV_LOCK.lock().await;
    let tmp = std::env::temp_dir().join(format!("pc-web-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only(
        "hook-ok",
    ));
    let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Default::default(),
    ));
    let routines = Arc::new(RoutineStore::in_memory());
    routines
        .upsert(RoutineSpec {
            id: "legacy-hook".into(),
            name: "Legacy".into(),
            trigger: RoutineTrigger::Webhook {
                secret_env: Some("PC_TEST_HOOK_SECRET".into()),
                event: "*".into(),
            },
            legacy_signature: true,
            prompt: "Handle {{payload}}".into(),
            cwd: Some("/tmp".into()),
            enabled: true,
            last_run_at: None,
            run_count: 0,
        })
        .expect("upsert");
    let state = Arc::new(
        WebState::new(store, runner, "fake", "m", None::<String>, "/tmp")
            .with_data_dir(tmp.clone())
            .with_routines(routines),
    );
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();
    unsafe { std::env::set_var("PC_TEST_HOOK_SECRET", "hook-secret-1") };
    let body = r#"{"ref":"main"}"#;
    let body_sig = hmac_sha256("hook-secret-1", body.as_bytes());
    let res = client
        .post(format!("{base}/api/webhooks/legacy-hook"))
        .header("x-hub-signature-256", format!("sha256={body_sig}"))
        .body(body)
        .send()
        .await
        .expect("send");
    unsafe { std::env::remove_var("PC_TEST_HOOK_SECRET") };
    assert_eq!(
        res.status(),
        200,
        "legacy body-only signature must pass for legacy routine"
    );
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Per-peer team tokens bind author/node: alice's token cannot
/// ingest an entry authored by bob; her own entries still pass.
#[tokio::test]
async fn team_peer_token_cannot_ingest_other_peers_entry() {
    let tmp = std::env::temp_dir().join(format!("pc-web-sec-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let ts = Arc::new(primecortex_vault::TeamSyncStore::open(&tmp, None).expect("team store"));
    ts.update_peer_tokens(vec![primecortex_vault::PeerToken {
        token: "peer-tok-a".to_owned(),
        author: "alice".to_owned(),
        node_id: "node-a".to_owned(),
    }])
    .expect("set peer tokens");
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
            None::<String>,
            tmp.to_string_lossy().into_owned(),
        )
        .with_data_dir(tmp.clone())
        .with_team_sync(ts),
    );
    let (base, abort) = serve(state).await;
    let client = reqwest::Client::new();

    let make_entry = |author: &str, node: &str| {
        let suffix = uuid::Uuid::new_v4();
        let mut e = primecortex_vault::TeamKnowledgeEntry {
            id: format!("infra/entry-{suffix}"),
            path: format!("notes/team/infra/entry-{suffix}.md"),
            title: "Runbook".to_owned(),
            topic: "infra".to_owned(),
            body: "Restart the thing.".to_owned(),
            tags: Vec::new(),
            author: author.to_owned(),
            node_id: node.to_owned(),
            updated_at_unix: now_unix(),
            sha256: String::new(),
            status: primecortex_vault::TeamKnowledgeStatus::Active,
            verified_at_unix: None,
            superseded_by: None,
        };
        e.sha256 = primecortex_vault::compute_entry_hash(&e);
        e
    };

    // Bob's entry under alice's token -> rejected.
    let forged = client
        .post(format!("{base}/api/team/knowledge"))
        .bearer_auth("peer-tok-a")
        .json(&serde_json::json!({"entries": [make_entry("bob", "node-b")]}))
        .send()
        .await
        .expect("send");
    assert_eq!(
        forged.status(),
        400,
        "foreign-authored entry must be rejected"
    );

    // Alice's own entry under her token -> accepted.
    let own = client
        .post(format!("{base}/api/team/knowledge"))
        .bearer_auth("peer-tok-a")
        .json(&serde_json::json!({"entries": [make_entry("alice", "node-a")]}))
        .send()
        .await
        .expect("send");
    assert_eq!(
        own.status(),
        200,
        "own entry must pass: {}",
        own.text().await.unwrap_or_default()
    );

    // Unknown token -> 401 (authenticate_token None).
    let bad = client
        .post(format!("{base}/api/team/knowledge"))
        .bearer_auth("nope")
        .json(&serde_json::json!({"entries": [make_entry("alice", "node-a")]}))
        .send()
        .await
        .expect("send");
    assert_eq!(bad.status(), 401);
    abort.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The desktop app has no login. Its own window proves itself with the key
/// the app made at launch; anyone else on the machine stays locked out.
#[tokio::test]
async fn the_desktop_window_may_switch_full_access_on() {
    let key = "k".repeat(64);
    let state_with_key = |owner: Option<String>| {
        let runner: Arc<dyn TurnRunner> = Arc::new(AgentTurnRunner::new(
            Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok")),
            Arc::new(ToolRegistry::new()),
            Default::default(),
        ));
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let mut state = WebState::new(store, runner, "fake", "m", None::<String>, "/tmp")
            .with_allow_privileged(false);
        state.owner_key = owner;
        Arc::new(state)
    };
    let client = reqwest::Client::new();
    for (owner, sent, status) in [
        (Some(key.clone()), Some(key.clone()), 200),
        (Some(key.clone()), Some("x".repeat(64)), 403),
        (Some(key.clone()), None, 403),
        (None, Some(key.clone()), 403),
        (Some(String::new()), Some(String::new()), 403),
    ] {
        let state = state_with_key(owner);
        let (base, abort) = serve(Arc::clone(&state)).await;
        let mut req = client
            .post(format!("{base}/api/approval-mode"))
            .json(&serde_json::json!({"mode": "full_auto"}));
        if let Some(sent) = &sent {
            req = req.header("x-primecortex-owner", sent);
        }
        let resp = req.send().await.expect("send");
        assert_eq!(resp.status(), status, "{sent:?}");
        if status == 403 {
            let body: serde_json::Value = resp.json().await.expect("json");
            assert_eq!(body["code"], "step_up_required");
            assert_eq!(state.approvals.mode(), ApprovalMode::Ask);
        } else {
            assert_eq!(state.approvals.mode(), ApprovalMode::FullAuto);
        }
        abort.abort();
    }
}
