//! W6 T59 browser step-efficiency tests (fake CDP only): `browser.cua`
//! carries a bounded `digest`, `browser.snapshot` / `browser.open`
//! `state` carry same-origin `[frame …]` blocks at parity with their
//! `digest`, the full open hint tells the model to act on a complete
//! digest directly, and `browser.run` documents `wait_for`
//! `change`/`stable_ms` plus per-action allowed-key errors.
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout};
use super::shape_tests::{ShapeEnv, iframe_cfg, open_shared};
use super::*;
use crate::builtins::browser_cua::BrowserCuaTool;

const FRAME_BLOCK: &str = "[frame /inner]\nFrame Note From Cellar\n[/frame]";

#[tokio::test]
async fn cua_click_result_carries_page_digest() {
    let _guard = fake_shared_lock().lock().await;
    let digest_json = serde_json::json!({
        "title": "Fake title", "url": "https://example.com/start",
        "text": "Hello digest page",
        "links": [{"text": "Next", "href": "https://example.com/next"}],
        "forms": [], "frames": [],
    })
    .to_string();
    let cfg = FakeCfg {
        digest_json,
        resolve_label: "Continue".to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, _state) = plant_run_fake("t59-cua", cfg).await;
    // A benign click through browser.run first would clear the
    // consent/AX state; the failing coordinate is never used here.
    // Drive browser.cua with a text click the fake resolves.
    let out = run_tool_timeout(BrowserCuaTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "get_state"}]}),
    ))
    .await
    .expect("cua output");
    let digest = out
        .content
        .get("digest")
        .unwrap_or_else(|| panic!("browser.cua must carry digest: {}", out.content));
    assert_eq!(digest["text"], "Hello digest page", "{}", out.content);
    assert_eq!(digest["links"][0]["href"], "https://example.com/next");
    assert!(
        out.content.get("state").is_some(),
        "state unchanged: {}",
        out.content
    );
    assert!(
        out.content.get("handoff_required").is_none(),
        "{}",
        out.content
    );
    assert!(out.content.get("error").is_none(), "{}", out.content);
    let _ = close_browser_session("t59-cua").await;
}

#[test]
fn full_open_hint_acts_on_complete_digest_directly() {
    for needle in [
        "If `digest` already answers the request, act on it directly",
        "without polling or snapshotting",
        "`browser.wait {change:true}` only if expected content is missing",
        "one `browser.run` call",
        "`browser.find`",
        "`browser.cua` with AX refs only for canvas or non-DOM UIs",
    ] {
        assert!(
            FULL_OPEN_HINT.contains(needle),
            "FULL_OPEN_HINT must contain {needle:?}: {FULL_OPEN_HINT}"
        );
    }
}

#[tokio::test]
async fn snapshot_includes_same_origin_frame_text_and_frames_field() {
    let _guard = fake_shared_lock().lock().await;
    let mut cfg = iframe_cfg();
    cfg.structured_text = "Main page text".to_owned();
    let (ctx, _state) = plant_run_fake("t59-snapshot", cfg).await;
    let out = run_tool_timeout(BrowserSnapshotTool.run(&ctx, serde_json::json!({})))
        .await
        .expect("snapshot output");
    let text = out.content["text"].as_str().unwrap_or_default();
    assert!(
        text.contains(FRAME_BLOCK),
        "snapshot text must inline the same-origin frame: {text:?} in {}",
        out.content
    );
    let frames = out
        .content
        .get("frames")
        .unwrap_or_else(|| panic!("snapshot must carry frames field: {}", out.content));
    assert_eq!(
        frames[0]["text"], "Frame Note From Cellar",
        "{}",
        out.content
    );
    assert_eq!(frames[0]["same_origin"], true);
    let _ = close_browser_session("t59-snapshot").await;
}

#[tokio::test]
async fn open_full_state_includes_frame_block_from_digest() {
    let _guard = fake_shared_lock().lock().await;
    let _env = ShapeEnv::set("full");
    let (content, _state) = open_shared(iframe_cfg(), "t59-open-full").await;
    let digest_text = content["digest"]["text"].as_str().unwrap_or_default();
    assert!(
        digest_text.contains(FRAME_BLOCK),
        "digest keeps the frame block: {digest_text:?} in {content}"
    );
    let state = content["state"].as_str().unwrap_or_default();
    assert!(
        state.contains(FRAME_BLOCK),
        "full open state must agree with digest on frames: {state:?} in {content}"
    );
    for needle in [
        "act on it directly without polling or snapshotting",
        "`browser.wait {change:true}` only if expected content is missing",
    ] {
        let hint = content["hint"].as_str().unwrap_or_default();
        assert!(
            hint.contains(needle),
            "hint must contain {needle:?}: {hint}"
        );
    }
    let _ = close_browser_session("shared").await;
}

#[test]
fn run_schema_documents_wait_for_change_and_stable_ms_with_examples() {
    let def = BrowserRunTool.definition();
    let actions_desc = def
        .parameters
        .pointer("/properties/actions/description")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    for needle in [
        "change",
        "stable_ms",
        "ignore_selector",
        "timeout_ms",
        r#"{"type":"click","text":"Accept"}"#,
        r#"{"type":"wait_for","change":true}"#,
        r#"{"type":"extract","kind":"frames"}"#,
    ] {
        assert!(
            actions_desc.contains(needle),
            "actions.description must contain {needle:?}: {actions_desc}"
        );
    }
}

#[tokio::test]
async fn run_unknown_key_on_click_names_click_keys_only() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("t59-clickkeys", FakeCfg::default()).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "click", "text": "Accept", "bogus_key": 1}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], false, "{}", out.content);
    let err_text = out.content["actions"][0]["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        err_text.contains("bogus_key"),
        "names the bad key: {err_text}"
    );
    for needle in [
        "type", "text", "role", "name", "label", "selector", "target",
    ] {
        assert!(
            err_text.contains(needle),
            "click error must name allowed key {needle:?}: {err_text}"
        );
    }
    for unrelated in [
        "network_idle",
        "stable_ms",
        "ignore_selector",
        "url_contains",
    ] {
        assert!(
            !err_text.contains(unrelated),
            "click error must omit unrelated wait_for key {unrelated:?}: {err_text}"
        );
    }
    let _ = close_browser_session("t59-clickkeys").await;
}
