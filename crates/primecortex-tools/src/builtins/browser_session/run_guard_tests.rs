//! Guard-parity red/green tests (W5 T31): every guarded action
//! reachable through `browser.run` is blocked exactly as through
//! the single tools.
//!
//! - RED (blocked): irreversible click label — run vs
//!   `browser.cua` coordinate click (both: `needs_confirmation`,
//!   zero mouse presses); irreversible submit label through run;
//!   private-origin open URL — run vs `browser.open` (both refuse
//!   with the SSRF guard message, zero navigations).
//! - GREEN (allowed): the same click with a benign label executes
//!   through run (mouse pressed); an accept-consent banner is
//!   reported but never auto-clicked through run or
//!   `browser.snapshot` (report policy).
use super::digest::{
    DIGEST_MAX_FRAME_TEXT_CHARS, DIGEST_MAX_LINKS, DIGEST_MAX_TEXT_CHARS, cap_digest,
};
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout, start_run_fake};
use super::*;
use crate::builtins::browser_cua::BrowserCuaTool;

#[tokio::test]
async fn parity_irreversible_click_blocks_in_run_and_cua() {
    let _guard = fake_shared_lock().lock().await;
    // RED through browser.run: label "Delete item" gates, nothing pressed.
    let cfg = FakeCfg {
        resolve_label: "Delete item".to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("parity-run-delete", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "click", "text": "Delete item"},
            {"type": "extract", "kind": "text"}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], false, "{}", out.content);
    assert_eq!(out.content["needs_confirmation"], true, "{}", out.content);
    assert_eq!(out.content["needs_confirmation_label"], "Delete item");
    assert_eq!(out.content["actions"][0]["status"], "needs_confirmation");
    assert_eq!(out.content["actions"][1]["status"], "not_executed");
    assert_eq!(
        state.lock().expect("state").pressed,
        0,
        "gated run click must not press"
    );
    let _ = close_browser_session("parity-run-delete").await;

    // RED through the single tool: browser.cua coordinate click on
    // the same label (TOOLS-5 point-label gating).
    let cfg = FakeCfg {
        point_label: "Delete item".to_owned(),
        ..FakeCfg::default()
    };
    let (addr, state) = start_run_fake(cfg).await;
    plant_fake_shared_session(&format!("ws://{addr}/devtools/page/fake"))
        .await
        .expect("plant shared");
    let cua_ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "parity-cua-delete".into(),
    };
    let out = run_tool_timeout(BrowserCuaTool.run(
        &cua_ctx,
        serde_json::json!({"actions": [{"type": "click", "target": [100, 100]}]}),
    ))
    .await
    .expect("cua output");
    assert_eq!(out.content["needs_confirmation"], true, "{}", out.content);
    assert_eq!(
        state.lock().expect("state").pressed,
        0,
        "gated cua click must not press"
    );
    let _ = web_browser_close("shared");
}

#[tokio::test]
async fn parity_benign_click_executes_in_run() {
    let _guard = fake_shared_lock().lock().await;
    // GREEN: a benign label executes through run exactly as a
    // benign cua click does (mouse actually pressed).
    let cfg = FakeCfg {
        resolve_label: "Continue".to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("parity-run-benign", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "click", "text": "Continue"}]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    assert!(
        state.lock().expect("state").pressed >= 1,
        "benign run click must press"
    );
    let _ = close_browser_session("parity-run-benign").await;
}

#[tokio::test]
async fn parity_irreversible_submit_blocks_in_run() {
    let _guard = fake_shared_lock().lock().await;
    let cfg = FakeCfg {
        submit_label: "Submit payment".to_owned(),
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("parity-run-submit", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "submit", "text": "Submit payment"},
            {"type": "extract", "kind": "text"}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["needs_confirmation"], true, "{}", out.content);
    assert_eq!(out.content["actions"][0]["status"], "needs_confirmation");
    assert_eq!(out.content["actions"][1]["status"], "not_executed");
    assert_eq!(
        state.lock().expect("state").pressed,
        0,
        "gated submit must not press"
    );
    let _ = close_browser_session("parity-run-submit").await;
}

#[tokio::test]
async fn parity_private_origin_open_blocks_in_run_and_open() {
    let _guard = fake_shared_lock().lock().await;
    let private_url = "http://127.0.0.1:9/private-page";
    // Single tool: browser.open refuses with the SSRF guard error.
    let open_ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "parity-open-private".into(),
    };
    let err = BrowserOpenTool
        .run(&open_ctx, serde_json::json!({"url": private_url}))
        .await
        .expect_err("browser.open must refuse a private origin");
    let single_msg = err.to_string();
    assert!(
        single_msg.contains("127.0.0.1"),
        "guard message names host: {single_msg}"
    );

    // browser.run: same guard, same message, no navigation issued.
    let (ctx, state) = plant_run_fake("parity-run-private", FakeCfg::default()).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "open", "url": private_url},
            {"type": "extract", "kind": "text"}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["blocked"], true, "{}", out.content);
    assert_eq!(out.content["actions"][0]["status"], "blocked");
    assert_eq!(out.content["actions"][1]["status"], "not_executed");
    let run_msg = out.content["error"].as_str().unwrap_or_default();
    assert!(
        run_msg.contains("127.0.0.1"),
        "run guard message: {run_msg}"
    );
    assert_eq!(
        state.lock().expect("state").navigations.len(),
        0,
        "blocked run open must not navigate"
    );
    let _ = close_browser_session("parity-run-private").await;
}

#[tokio::test]
async fn parity_consent_accept_is_reported_never_clicked_in_run_and_snapshot() {
    let _guard = fake_shared_lock().lock().await;
    // SAFETY: env mutation is serialized by fake_shared_lock (all
    // planted-session tests hold it) and restored below; "report"
    // is the default policy anyway.
    let prev = std::env::var("PRIMECORTEX_BROWSER_CONSENT").ok();
    unsafe { std::env::set_var("PRIMECORTEX_BROWSER_CONSENT", "report") };
    let consent_json = r#"[{"x":100.0,"y":40.0,"label":"Accept all"}]"#.to_owned();

    let cfg = FakeCfg {
        consent_json: consent_json.clone(),
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("parity-run-consent", cfg).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "open", "url": "https://example.com/start"},
            {"type": "extract", "kind": "text"}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    assert_eq!(
        out.content["consent_banner"]["detected"], true,
        "{}",
        out.content
    );
    assert_eq!(
        out.content["consent_banner"]["buttons"][0]["kind"],
        "accept"
    );
    assert!(
        out.content["consent_banner"].get("action").is_none(),
        "report policy clicks nothing"
    );
    assert_eq!(
        state.lock().expect("state").pressed,
        0,
        "accept must never be auto-clicked in run"
    );
    let _ = close_browser_session("parity-run-consent").await;

    // Single-tool parity: browser.snapshot reports the same banner
    // and also clicks nothing under report.
    let cfg = FakeCfg {
        consent_json,
        ..FakeCfg::default()
    };
    let (ctx, state) = plant_run_fake("parity-snap-consent", cfg).await;
    let out = run_tool_timeout(BrowserSnapshotTool.run(&ctx, serde_json::json!({})))
        .await
        .expect("snapshot output");
    assert_eq!(
        out.content["consent_banner"]["detected"], true,
        "{}",
        out.content
    );
    assert_eq!(
        out.content["consent_banner"]["buttons"][0]["kind"],
        "accept"
    );
    assert_eq!(
        state.lock().expect("state").pressed,
        0,
        "accept must never be auto-clicked in snapshot"
    );
    let _ = close_browser_session("parity-snap-consent").await;

    match prev {
        Some(v) => unsafe { std::env::set_var("PRIMECORTEX_BROWSER_CONSENT", v) },
        None => unsafe { std::env::remove_var("PRIMECORTEX_BROWSER_CONSENT") },
    }
}

#[test]
fn digest_caps_enforce_budgets_and_redact() {
    let long_text = "x".repeat(5_000);
    let mut links = Vec::new();
    for _ in 0..100 {
        links.push(serde_json::json!({"text": "Same", "href": "https://example.com/a"}));
    }
    links.push(serde_json::json!({"text": "Other\u{1b}[31m", "href": "https://example.com/b"}));
    let frames: Vec<serde_json::Value> = (0..10)
        .map(|_| serde_json::json!({"src": "https://example.com/f", "same_origin": true, "text": "y".repeat(900)}))
        .collect();
    let capped = cap_digest(serde_json::json!({
        "title": "T", "url": "https://example.com",
        "text": long_text, "links": links,
        "forms": [{"action": "https://example.com/go", "method": "post",
                    "fields": (0..30).map(|i| serde_json::json!({"name": format!("f{i}"), "label": "L", "type": "text"})).collect::<Vec<_>>()}],
        "frames": frames,
    }));
    assert_eq!(
        capped["text"].as_str().expect("text").chars().count(),
        DIGEST_MAX_TEXT_CHARS
    );
    assert_eq!(
        capped["links"].as_array().expect("links").len(),
        2,
        "deduped to the 2 distinct links"
    );
    assert!(capped["links"].as_array().expect("links").len() <= DIGEST_MAX_LINKS);
    let joined = capped["links"].to_string();
    assert!(
        !joined.contains('\u{1b}'),
        "control chars redacted: {joined}"
    );
    assert_eq!(
        capped["forms"][0]["fields"]
            .as_array()
            .expect("fields")
            .len(),
        20
    );
    assert_eq!(capped["frames"].as_array().expect("frames").len(), 4);
    assert_eq!(
        capped["frames"][0]["text"]
            .as_str()
            .expect("frame text")
            .chars()
            .count(),
        DIGEST_MAX_FRAME_TEXT_CHARS
    );
    assert_eq!(capped["untrusted_page_content"], true);
}

#[tokio::test]
async fn browser_open_shared_carries_digest_within_size_budget() {
    let _guard = fake_shared_lock().lock().await;
    // AX state large enough that the digest (small fixture) stays
    // within current-size + 25%: 80 nodes with long names.
    let mut nodes = Vec::new();
    for i in 0..80 {
        nodes.push(serde_json::json!({
            "role": {"value": "button"},
            "name": {"value": format!("A rather long interactive element label number {i} for the fixture page")},
            "backendDOMNodeId": 100 + i,
        }));
    }
    let cfg = FakeCfg {
        ax_nodes_json: serde_json::to_string(&nodes).expect("nodes json"),
        digest_json: r#"{"title":"Fake title","url":"https://example.com/start","text":"Hello digest page","links":[{"text":"Next","href":"https://example.com/next"}],"forms":[{"action":"https://example.com/go","method":"get","fields":[{"name":"q","label":"Query","type":"search"}]}],"frames":[{"src":"https://example.com/frame","same_origin":true,"text":"frame text"}]}"#.to_owned(),
        ..FakeCfg::default()
    };
    let (addr, _state) = start_run_fake(cfg).await;
    let eph_dir = std::env::temp_dir().join("pcx5-digest-open-ephemeral");
    let _ = std::fs::remove_dir_all(&eph_dir);
    plant_fake_session(
        "shared",
        &format!("ws://{addr}/devtools/page/fake"),
        Some(eph_dir),
    )
    .await
    .expect("plant ephemeral shared");
    let ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "digest-open-test".into(),
    };
    let out = run_tool_timeout(BrowserOpenTool.run(&ctx, serde_json::json!({})))
        .await
        .expect("open output");
    assert!(!out.is_error, "{out:?}");
    let digest = &out.content["digest"];
    assert!(digest.is_object(), "open carries digest: {}", out.content);
    assert_eq!(digest["links"][0]["text"], "Next");
    assert_eq!(digest["forms"][0]["fields"][0]["name"], "q");
    assert_eq!(digest["frames"][0]["text"], "frame text");
    // Size budget: new payload ≤ old payload (same state/url/title,
    // pre-T31 hint) + 25%.
    let old_hint = "Use `browser.cua` with numeric element indices from `state` to click, type, scroll, press keys, and navigate like a human.";
    let baseline = serde_json::json!({
        "session": "shared",
        "url": out.content["url"].clone(),
        "title": out.content["title"].clone(),
        "reused_shared": true,
        "state": out.content["state"].clone(),
        "hint": old_hint,
    });
    let baseline_len = baseline.to_string().len();
    let new_len = out.content.to_string().len();
    assert!(
        new_len as f64 <= baseline_len as f64 * 1.25,
        "open result {new_len} must stay ≤ current {baseline_len} + 25%"
    );
    let _ = close_browser_session("shared").await;
}
