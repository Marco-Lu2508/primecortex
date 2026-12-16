//! T36 tolerant browser argument keys: malformed keys with
//! trailing `:` parse as their proper names through
//! `WaitCondition`, `browser.wait` and `browser.run` `wait_for`.
//! Since W5 T38 genuinely unknown keys are ignored with a
//! warning on read-only actions/tools and still rejected on
//! mutating ones.
use super::default_session::normalize_browser_key;
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout};
use super::wait::WaitCondition;
use super::*;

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
async fn genuinely_unknown_keys_warn_on_read_only_and_stay_strict_on_mutating() {
    // Read-only condition parsing ignores the unknown key.
    let cond = WaitCondition::from_value(&serde_json::json!({"text": "x", "bogus_key": 1}))
        .expect("unknown wait key must be ignored (read-only leniency)");
    assert_eq!(cond.text.as_deref(), Some("x"), "{cond:?}");

    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("t36-unknown", FakeCfg::default()).await;
    // A mutating click carrying the unknown key still halts.
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "click", "text": "Continue", "bogus_key": 1}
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

    // browser.wait (read-only) runs and carries the warning.
    let wait_out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"text": "Hello", "bogus_key": 1, "timeout_ms": 2000}),
    ))
    .await
    .expect("wait output");
    assert_eq!(wait_out.content["satisfied"], true, "{}", wait_out.content);
    let joined = wait_out.content["warnings"].to_string();
    assert!(
        joined.contains("bogus_key") && joined.contains("allowed keys"),
        "wait warning must name the key and allowed keys: {joined}"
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
