//! T36 default-session, wait-digest and tolerant-key scenarios:
//! `browser.open` without `session` creates/reuses `"shared"`, so
//! every following tool called without `session` must land on that
//! same session (live traces on c5b003a failed with
//! `browser session "<agent-session-id>" not found`). A `change`
//! wait that times out must still show the current page (bounded
//! digest + no-change hint), and malformed keys such as `"change:"`
//! must parse while genuinely unknown keys are still rejected.
use super::run_fake::{FakeCfg, FakePage, plant_run_fake, run_tool_timeout, start_run_fake};
use super::wait::WaitCondition;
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
    let mut cfg = FakeCfg::default();
    cfg.site = vec![FakePage {
        url: "https://example.com/start".to_owned(),
        title: "Fake title".to_owned(),
        text: "Hello page".to_owned(),
        links: Vec::new(),
    }];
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

#[test]
fn malformed_colon_keys_parse_as_their_condition_names() {
    // The exact malformed object from the live trace.
    let cond = WaitCondition::from_value(&serde_json::json!({
        "change:": true, "text:": "Loading", "timeout_ms:": 30000, "type": "wait_for"
    }))
    .expect("colon-suffixed keys must parse as change/text/timeout_ms");
    assert!(cond.change, "change: parsed: {cond:?}");
    assert_eq!(cond.text.as_deref(), Some("Loading"), "{cond:?}");
}

#[tokio::test]
async fn malformed_keys_work_through_wait_tool_and_run_wait_for() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_texts: vec!["Loading…".to_owned(), "Loading…\nReady CODE=77".to_owned()],
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t36-malformed", cfg.clone()).await;
    let out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"change:": true, "stable_ms:": 100, "timeout_ms:": 5000}),
    ))
    .await
    .expect("wait with malformed keys must run");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.content["satisfied"], true, "{}", out.content);
    let _ = close_browser_session("t36-malformed").await;

    // Fresh fake state: the scripted wait-text sequence above is spent.
    let (ctx, _state) = plant_run_fake("t36-malformed-run", cfg).await;
    let run = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "wait_for", "change:": true, "text:": "Loading", "timeout_ms:": 5000, "stable_ms:": 100}
        ]}),
    ))
    .await
    .expect("run wait_for with malformed keys must run");
    assert_eq!(run.content["ok"], true, "{}", run.content);
    assert_eq!(
        run.content["actions"][0]["status"], "satisfied",
        "{}",
        run.content
    );
    let _ = close_browser_session("t36-malformed-run").await;
}

#[tokio::test]
async fn genuinely_unknown_keys_are_still_rejected_with_allowed_list() {
    let err = WaitCondition::from_value(&serde_json::json!({"text": "x", "bogus_key": 1}))
        .expect_err("unknown wait key must refuse");
    let msg = err.to_string();
    assert!(
        msg.contains("bogus_key") && msg.contains("selector") && msg.contains("allowed"),
        "rejection must name the unknown key and the allowed keys: {msg}"
    );

    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("t36-unknown", FakeCfg::default()).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "extract", "kind": "text", "bogus_key": 1}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], false, "{}", out.content);
    let entry = &out.content["actions"][0];
    assert_eq!(entry["status"], "failed", "{entry}");
    let err_text = entry["error"].as_str().unwrap_or_default();
    assert!(
        err_text.contains("bogus_key") && err_text.contains("allowed"),
        "run action rejection must list allowed keys: {err_text}"
    );

    let wait_err = BrowserWaitTool
        .run(&ctx, serde_json::json!({"text": "x", "bogus_key": 1}))
        .await
        .expect_err("unknown browser.wait key must refuse");
    assert!(
        wait_err.to_string().contains("bogus_key"),
        "wait tool rejection must name the key: {wait_err}"
    );
    let _ = close_browser_session("t36-unknown").await;
}

#[test]
fn browser_key_normalisation_trims_whitespace_and_trailing_colons() {
    assert_eq!(normalize_browser_key("change:"), "change");
    assert_eq!(normalize_browser_key(" timeout_ms: "), "timeout_ms");
    assert_eq!(normalize_browser_key("  text  "), "text");
    assert_eq!(normalize_browser_key("url_contains::"), "url_contains");
    assert_eq!(normalize_browser_key("change"), "change");
    // Only the key is normalised, never the value.
    let normalized = normalize_object_keys(&serde_json::json!({"text:": "a:b"}));
    assert_eq!(normalized["text"], "a:b");
}
