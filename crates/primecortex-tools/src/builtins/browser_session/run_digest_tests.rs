//! Digest budget tests (W5 T31): the Rust-side digest caps and
//! the `browser.open` shared-path digest size budget, exercised
//! through the fake-CDP harness in `run_fake`.
use super::digest::{
    DIGEST_MAX_FRAME_TEXT_CHARS, DIGEST_MAX_LINKS, DIGEST_MAX_TEXT_CHARS, cap_digest,
};
use super::run_fake::{FakeCfg, run_tool_timeout, start_run_fake};
use super::*;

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
