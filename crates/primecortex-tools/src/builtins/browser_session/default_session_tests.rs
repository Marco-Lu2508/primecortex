//! T36 default-session, wait-digest and tolerant-key scenarios:
//! `browser.open` without `session` creates/reuses `"shared"`, so
//! every following tool called without `session` must land on that
//! same session (live traces on c5b003a failed with
//! `browser session "<agent-session-id>" not found`). A `change`
//! wait that times out must still show the current page (bounded
//! digest + no-change hint), and malformed keys such as `"change:"`
//! must parse while genuinely unknown keys are still rejected.
use super::run_fake::{FakeCfg, FakePage, plant_run_fake, run_tool_timeout, start_run_fake};
use super::*;

/// Plant a fake session under `key` through the run-fake server.
async fn plant_under(key: &str, cfg: FakeCfg) {
    let (addr, _state) = start_run_fake(cfg).await;
    let ws_url = format!("ws://{addr}/devtools/page/fake");
    plant_fake_session(key, &ws_url, None)
        .await
        .expect("plant fake session");
}

fn agent_ctx(session_id: &str) -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: session_id.to_owned(),
    }
}

#[tokio::test]
async fn opened_shared_session_is_the_default_for_snapshot_wait_eval_find() {
    let _guard = fake_shared_lock().lock().await;
    let _ = close_browser_session("shared").await;
    // What `browser.open {url}` (no session) creates on c5b003a:
    // the "shared" session, while the agent session id differs.
    let cfg = FakeCfg {
        site: vec![FakePage {
            url: "https://example.com/start".to_owned(),
            title: "Fake title".to_owned(),
            text: "Hello page".to_owned(),
            links: Vec::new(),
        }],
        ..FakeCfg::default()
    };
    plant_under("shared", cfg).await;
    let ctx = agent_ctx("t36-agent-opened");

    let snap = run_tool_timeout(BrowserSnapshotTool.run(&ctx, serde_json::json!({})))
        .await
        .expect("snapshot without session must use the opened shared session");
    assert_eq!(snap.content["session"], "shared", "{}", snap.content);
    assert!(
        snap.content["text"]
            .as_str()
            .is_some_and(|t| t.contains("Hello page")),
        "{}",
        snap.content
    );

    let wait = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"text": "Hello", "timeout_ms": 2000}),
    ))
    .await
    .expect("wait without session must use the opened shared session");
    assert_eq!(wait.content["session"], "shared", "{}", wait.content);
    assert_eq!(wait.content["satisfied"], true, "{}", wait.content);

    let eval = run_tool_timeout(
        BrowserEvalTool.run(&ctx, serde_json::json!({"expression": "document.title"})),
    )
    .await
    .expect("eval without session must use the opened shared session");
    assert_eq!(eval.content["session"], "shared", "{}", eval.content);
    assert_eq!(eval.content["value"], "Fake title", "{}", eval.content);

    let find = run_tool_timeout(BrowserFindTool.run(&ctx, serde_json::json!({"query": "Hello"})))
        .await
        .expect("find without session must use the opened shared session");
    assert_eq!(find.content["session"], "shared", "{}", find.content);
    assert_eq!(
        find.content["matches"].as_array().map(Vec::len),
        Some(1),
        "{}",
        find.content
    );
    let _ = close_browser_session("shared").await;
}

#[tokio::test]
async fn explicit_session_wins_then_becomes_the_default() {
    let _guard = fake_shared_lock().lock().await;
    let _ = close_browser_session("shared").await;
    let _ = close_browser_session("t36-explicit").await;
    plant_under(
        "shared",
        FakeCfg {
            page_text: "Shared page".to_owned(),
            ..FakeCfg::default()
        },
    )
    .await;
    plant_under(
        "t36-explicit",
        FakeCfg {
            page_text: "Explicit page".to_owned(),
            ..FakeCfg::default()
        },
    )
    .await;
    // Isolated launches register owner = agent session id.
    {
        let arc = lookup_web_browser("t36-explicit").expect("planted explicit");
        arc.lock().await.owner = "t36-agent-explicit".to_owned();
    }
    let ctx = agent_ctx("t36-agent-explicit");

    let first = run_tool_timeout(
        BrowserSnapshotTool.run(&ctx, serde_json::json!({"session": "t36-explicit"})),
    )
    .await
    .expect("explicit session snapshot");
    assert_eq!(
        first.content["session"], "t36-explicit",
        "{}",
        first.content
    );

    // No session now: the last-used explicit session wins over shared.
    let second = run_tool_timeout(BrowserSnapshotTool.run(&ctx, serde_json::json!({})))
        .await
        .expect("default snapshot must reuse the last-used explicit session");
    assert_eq!(
        second.content["session"], "t36-explicit",
        "last-used explicit session must beat shared: {}",
        second.content
    );
    assert!(
        second.content["text"]
            .as_str()
            .is_some_and(|t| t.contains("Explicit page")),
        "{}",
        second.content
    );

    // An explicit session still wins over the recorded default.
    let third =
        run_tool_timeout(BrowserSnapshotTool.run(&ctx, serde_json::json!({"session": "shared"})))
            .await
            .expect("explicit shared snapshot");
    assert_eq!(third.content["session"], "shared", "{}", third.content);

    let _ = close_browser_session("t36-explicit").await;
    let _ = close_browser_session("shared").await;
}

#[tokio::test]
async fn no_session_anywhere_errors_naming_the_open_default() {
    let _guard = fake_shared_lock().lock().await;
    let _ = close_browser_session("shared").await;
    let ctx = agent_ctx("t36-agent-none");
    let err = BrowserSnapshotTool
        .run(&ctx, serde_json::json!({}))
        .await
        .expect_err("no open session must refuse");
    let msg = err.to_string();
    assert!(
        msg.contains("\"shared\"") && msg.contains("browser.open"),
        "error must name the session browser.open would create: {msg}"
    );
}

#[tokio::test]
async fn change_timeout_wait_still_shows_the_current_page() {
    let _guard = fake_shared_lock().lock().await;
    // The notice is already on the page before the wait starts, so
    // `change` sees no delta; the result must still carry the page.
    let cfg = FakeCfg {
        wait_texts: vec!["Notice CODE=1234 already here".to_owned()],
        digest_json: r#"{"title":"Fake title","url":"https://example.com/start","text":"Notice CODE=1234 already here","links":[],"forms":[],"frames":[]}"#.to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t36-wait-digest", cfg).await;
    let out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"change": true, "stable_ms": 100, "timeout_ms": 600}),
    ))
    .await
    .expect("wait output");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.content["satisfied"], false, "{}", out.content);
    assert_eq!(out.content["changed"], false, "{}", out.content);
    assert!(
        out.content["digest"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("CODE=1234")),
        "timeout result must include the current bounded digest: {}",
        out.content
    );
    let hint = out.content["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("did not change") && hint.contains("already have been present"),
        "change timeout must carry the no-change hint: {hint:?}"
    );
    let _ = close_browser_session("t36-wait-digest").await;
}

#[tokio::test]
async fn run_wait_for_timeout_entry_carries_digest_and_hint() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_texts: vec!["Notice CODE=4321 already here".to_owned()],
        digest_json: r#"{"title":"Fake title","url":"https://example.com/start","text":"Notice CODE=4321 already here","links":[],"forms":[],"frames":[]}"#.to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t36-run-wait-digest", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "wait_for", "change": true, "stable_ms": 100, "timeout_ms": 600}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], false, "{}", out.content);
    let entry = &out.content["actions"][0];
    assert_eq!(entry["status"], "timeout", "{entry}");
    assert!(
        entry["digest"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("CODE=4321")),
        "wait_for entry must include the current bounded digest: {entry}"
    );
    let hint = entry["hint"].as_str().unwrap_or_default();
    assert!(
        hint.contains("did not change") && hint.contains("already have been present"),
        "wait_for timeout entry must carry the no-change hint: {hint:?}"
    );
    let _ = close_browser_session("t36-run-wait-digest").await;
}
