//! Audit/OTEL, teams, routines, plugins, and webhook endpoint tests.

use super::*;

#[tokio::test]
async fn audit_otel_teams_routines_plugins_and_webhook_endpoints() {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let mut s = Session::new_draft("fake", "m", "/tmp");
    s.title = Some("test-session".into());
    let msg = Message::user("hello");
    store.save(&s, &[msg]).expect("save");

    let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only(
        "webhook-ok",
    ));
    let tools = Arc::new(ToolRegistry::new());
    let runner = Arc::new(
        AgentTurnRunner::new(provider.clone(), tools.clone(), Default::default())
            .with_store(store.clone()),
    );
    let teams = Arc::new(TeamStore::in_memory());
    let routines = Arc::new(RoutineStore::in_memory());
    routines
        .upsert(RoutineSpec {
            id: "gh-hook".into(),
            name: "GitHub Hook".into(),
            trigger: RoutineTrigger::Webhook {
                secret_env: None,
                event: "push".into(),
            },
            prompt: "Handle {{payload}}".into(),
            cwd: Some("/tmp".into()),
            enabled: true,
            legacy_signature: false,
            last_run_at: None,
            run_count: 0,
        })
        .unwrap();

    let state = Arc::new(
        WebState::new(
            store,
            runner,
            "fake",
            "m",
            Some("hook-token".to_owned()),
            "/tmp",
        )
        .with_delegation_runtime(provider, tools, Default::default())
        .with_teams(teams)
        .with_routines(routines),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });

    let client = reqwest::Client::new();
    let base = format!("http://{addr}");

    let audit: serde_json::Value = client
        .get(format!("{base}/api/audit?days=90&limit=10"))
        .bearer_auth("hook-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(audit["rows"].is_array());

    let otel: serde_json::Value = client
        .get(format!("{base}/api/sessions/{}/otel", s.id))
        .bearer_auth("hook-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(otel["resourceSpans"][0]["scopeSpans"][0]["spans"].is_array());

    let plugins: serde_json::Value = client
        .get(format!("{base}/api/plugins"))
        .bearer_auth("hook-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!plugins["plugins"].as_array().unwrap().is_empty());

    let hook_res: serde_json::Value = client
        .post(format!("{base}/api/webhooks/gh-hook"))
        .bearer_auth("hook-token")
        .body(r#"{"ref":"main"}"#)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hook_res["text"], serde_json::json!("webhook-ok"));

    srv.abort();
}
