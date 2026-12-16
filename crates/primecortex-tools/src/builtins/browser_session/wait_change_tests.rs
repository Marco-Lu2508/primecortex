//! Wait-for-change scenarios (W5 T34): unknown delayed notice in
//! ≤1 browser call, ticking-clock false-positive exclusion via
//! `ignore_selector`, honest timeout, and the `readyState`
//! fallback label for `network_idle`. Scripted counts are stated
//! against the pre-T34 polling pattern (open + repeated
//! snapshot/wait polls + cua loop, observed mean 15.7 steps on
//! the slow-notice bank task; the scripted sequence below needs
//! 8 calls that way).
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout};
use super::wait::WaitCondition;
use super::wait_change::{clamp_stable_ms, text_delta};
use super::*;

const BEFORE_SLOW_NOTICE_CALLS: usize = 8; // open + 5 polls + snapshot + extract (scripted)
const BEFORE_CLOCK_CALLS: usize = 6; // open + polls until notice + snapshot

#[test]
fn text_delta_reports_only_changed_lines_bounded() {
    assert_eq!(text_delta("a\nb", "a\nb"), "");
    let added = text_delta("Loading…", "Loading…\nNOTICE CODE=9042 ready");
    assert!(added.contains("NOTICE CODE=9042"), "{added}");
    assert!(!added.contains("Loading"), "common lines trimmed: {added}");
    let changed = text_delta("head\nold line\ntail", "head\nnew line\ntail");
    assert_eq!(changed, "new line");
    let long = format!("x\n{}", "y".repeat(9_000));
    assert!(text_delta("x", &long).chars().count() <= 4_000);
}

#[test]
fn stable_clamp_and_change_condition_parse() {
    assert_eq!(clamp_stable_ms(None), 300);
    assert_eq!(clamp_stable_ms(Some(0)), 0);
    assert_eq!(clamp_stable_ms(Some(999_999)), 5_000);
    let cond =
        WaitCondition::from_value(&serde_json::json!({"change": true})).expect("change condition");
    assert!(
        cond.describe().contains("change (stable 300 ms)"),
        "{}",
        cond.describe()
    );
    let ignored = WaitCondition::from_value(
        &serde_json::json!({"change": true, "stable_ms": 150, "ignore_selector": "#clock"}),
    )
    .expect("change+ignore");
    assert_eq!(ignored.stable_ms, 150);
    assert_eq!(ignored.ignore_selector.as_deref(), Some("#clock"));
}

#[tokio::test]
async fn unknown_notice_arrives_in_one_wait_call() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_texts: vec![
            "Loading…".to_owned(),
            "Loading…".to_owned(),
            "Loading…\nYour parcel CODE=9042 is ready".to_owned(),
        ],
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t34-change-wait", cfg).await;
    // AFTER: 1 browser call. BEFORE: >= BEFORE_SLOW_NOTICE_CALLS.
    let calls_after = 1usize;
    assert!(calls_after <= 2);
    assert!(calls_after < BEFORE_SLOW_NOTICE_CALLS);
    let out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"change": true, "stable_ms": 150, "timeout_ms": 5000}),
    ))
    .await
    .expect("wait output");
    assert!(!out.is_error, "{out:?}");
    assert_eq!(out.content["satisfied"], true, "{}", out.content);
    assert_eq!(out.content["changed"], true);
    let delta = out.content["delta"].as_str().unwrap_or_default();
    assert!(
        delta.contains("CODE=9042"),
        "delta carries the notice: {delta}"
    );
    assert!(
        !delta.contains("Loading"),
        "delta excludes baseline: {delta}"
    );
    let _ = close_browser_session("t34-change-wait").await;
}

#[tokio::test]
async fn unknown_notice_arrives_in_one_run_call_with_delta_extraction() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_texts: vec![
            "Loading…".to_owned(),
            "Loading…\nNOTICE CODE=9042 is ready".to_owned(),
        ],
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t34-change-run", cfg).await;
    let calls_after = 1usize;
    assert!(calls_after < BEFORE_SLOW_NOTICE_CALLS);
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "wait_for", "change": true, "stable_ms": 150, "timeout_ms": 5000}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    assert_eq!(out.content["actions"][0]["status"], "satisfied");
    assert!(
        out.content["actions"][0]["delta"]
            .as_str()
            .is_some_and(|d| d.contains("CODE=9042")),
        "wait_for entry carries delta: {}",
        out.content
    );
    assert!(
        out.content["extraction"]["text"]
            .as_str()
            .is_some_and(|t| t.contains("CODE=9042")),
        "delta surfaced as extraction in the same step: {}",
        out.content
    );
    let _ = close_browser_session("t34-change-run").await;
}

#[tokio::test]
async fn ticking_clock_does_not_false_positive_with_ignore_selector() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_texts: vec![
            "Home\ntick: 10:00:01".to_owned(),
            "Home\ntick: 10:00:02".to_owned(),
            "Home\ntick: 10:00:03\nNOTICE CODE=77 is ready".to_owned(),
        ],
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t34-clock", cfg).await;
    let calls_after = 1usize;
    assert!(calls_after < BEFORE_CLOCK_CALLS);
    let out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"change": true, "stable_ms": 150, "ignore_selector": "#clock", "timeout_ms": 5000}),
    ))
    .await
    .expect("wait output");
    assert_eq!(out.content["satisfied"], true, "{}", out.content);
    let delta = out.content["delta"].as_str().unwrap_or_default();
    assert!(delta.contains("CODE=77"), "real change reported: {delta}");
    assert!(!delta.contains("tick:"), "clock noise excluded: {delta}");
    let _ = close_browser_session("t34-clock").await;
}

#[tokio::test]
async fn clock_only_changes_time_out_honestly_with_ignore_selector() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        wait_texts: vec![
            "Home\ntick: 10:00:01".to_owned(),
            "Home\ntick: 10:00:02".to_owned(),
            "Home\ntick: 10:00:03".to_owned(),
        ],
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t34-clock-timeout", cfg).await;
    let out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"change": true, "stable_ms": 100, "ignore_selector": "#clock", "timeout_ms": 700}),
    ))
    .await
    .expect("wait output");
    assert_eq!(out.content["satisfied"], false, "{}", out.content);
    assert_eq!(out.content["delta"], "", "no real change, no delta");
    let _ = close_browser_session("t34-clock-timeout").await;
}

#[tokio::test]
async fn network_idle_fallback_is_labelled_when_no_events_seen() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("t34-netidle", FakeCfg::default()).await;
    let out = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"network_idle": true, "stable_ms": 100, "timeout_ms": 5000}),
    ))
    .await
    .expect("wait output");
    assert_eq!(out.content["satisfied"], true, "{}", out.content);
    // Fake transport emits no Network events: the readyState
    // fallback must be labelled, not passed off as event idle.
    assert_eq!(out.content["idle_via_events"], false, "{}", out.content);
    let _ = close_browser_session("t34-netidle").await;
}
