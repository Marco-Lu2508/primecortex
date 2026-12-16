//! W5 T38 efficiency round 3: structured (markdown-ish) digest
//! text everywhere digests are produced, and lenient unknown
//! keys on read-only browser actions/tools (strict on mutating).
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout};
use super::*;

const STRUCTURED: &str = "# Depot notice\n\nLoading the notice...\n\n\
    ## Morning ferry at dawn\n\n- Sail at six\n- Bring tickets\n\n\
    > Harbour code 4821\n\n| Route | Time |\n| North | 06:00 |\n\n\
    [button: Continue]";
const FLAT: &str = "Depot notice Loading the notice... Morning ferry at dawn";

fn structured_cfg() -> FakeCfg {
    let digest = serde_json::json!({
        "title": "Depot", "url": "https://example.com/start",
        "text": STRUCTURED, "links": [], "forms": [], "frames": [],
    })
    .to_string();
    FakeCfg {
        page_text: FLAT.to_owned(),
        structured_text: STRUCTURED.to_owned(),
        digest_json: digest,
        ..FakeCfg::default()
    }
}

fn warnings_text(content: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    if let Some(w) = content.get("warnings") {
        parts.push(w.to_string());
    }
    if let Some(entry) = content.pointer("/actions/0/warnings") {
        parts.push(entry.to_string());
    }
    parts.join(" ")
}

fn assert_structured(text: &str, label: &str) {
    for needle in [
        "# Depot notice",
        "## Morning ferry at dawn",
        "- Sail at six",
        "> Harbour code 4821",
        "| North | 06:00 |",
        "[button: Continue]",
    ] {
        assert!(text.contains(needle), "{label} missing {needle:?}: {text}");
    }
}

#[tokio::test]
async fn structured_text_flows_through_extract_digest_wait_snapshot_and_find() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, state) = plant_run_fake("t38-structured", structured_cfg()).await;

    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "extract", "kind": "text"}]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    let text = out.content["extraction"]["text"]
        .as_str()
        .unwrap_or_default();
    assert_structured(text, "extract kind=text");

    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "extract", "kind": "digest"}]}),
    ))
    .await
    .expect("run output");
    let text = out.content["extraction"]["digest"]["text"]
        .as_str()
        .unwrap_or_default();
    assert_structured(text, "extract kind=digest");

    let wait = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"text": "Morning ferry", "timeout_ms": 2000}),
    ))
    .await
    .expect("wait output");
    assert_eq!(wait.content["satisfied"], true, "{}", wait.content);
    assert_structured(
        wait.content["digest"]["text"].as_str().unwrap_or_default(),
        "browser.wait digest",
    );

    let snap = run_tool_timeout(BrowserSnapshotTool.run(&ctx, serde_json::json!({})))
        .await
        .expect("snapshot output");
    assert_structured(
        snap.content["text"].as_str().unwrap_or_default(),
        "browser.snapshot text",
    );

    let find =
        run_tool_timeout(BrowserFindTool.run(&ctx, serde_json::json!({"query": "Morning ferry"})))
            .await
            .expect("find output");
    let snippet = find.content["matches"][0]["snippet"]
        .as_str()
        .unwrap_or_default();
    assert!(
        snippet.contains("## Morning ferry"),
        "find snippet must keep the heading marker: {snippet} in {}",
        find.content
    );

    let exprs = state.lock().expect("state").exprs.clone();
    let joined = exprs.join("\n");
    assert!(
        joined.contains("pcx_structured_text"),
        "structured extractor sent: {joined}"
    );
    assert!(
        joined.contains("[button:"),
        "button rendering in extractor JS"
    );
    assert!(joined.contains("pcx_digest"), "digest extraction ran");
    assert!(joined.contains("pcx_find_page"), "find extraction ran");
    let _ = close_browser_session("t38-structured").await;
}

#[tokio::test]
async fn lenient_extract_with_corrupted_keys_runs_with_warning() {
    let _guard = fake_shared_lock().lock().await;
    let digest = serde_json::json!({
        "title": "Depot", "url": "https://example.com/start", "text": "Digest body",
        "links": [], "forms": [],
        "frames": [{"src": "https://example.com/f", "same_origin": true, "text": "Frame Note From Cellar"}],
    })
    .to_string();
    // The exact corrupted keys from the live trace.
    for (key, action) in [
        (
            "t38-lenient-1",
            serde_json::json!({"type": "extract", "kindplanation": "x", "kindχολογία": "frames"}),
        ),
        (
            "t38-lenient-2",
            serde_json::json!({"type": "extract", "kindachment": "frames"}),
        ),
    ] {
        let cfg = FakeCfg {
            digest_json: digest.clone(),
            ..FakeCfg::default()
        };
        let (ctx, _state) = plant_run_fake(key, cfg).await;
        let out =
            run_tool_timeout(BrowserRunTool.run(&ctx, serde_json::json!({"actions": [action]})))
                .await
                .expect("run output");
        assert_eq!(out.content["ok"], true, "{}", out.content);
        let warnings = warnings_text(&out.content);
        assert!(
            warnings.contains("ignored unknown argument") && warnings.contains("allowed keys"),
            "lenient extract must warn with the allowed list: {warnings} in {}",
            out.content
        );
        // Corrupted `kind` keys are ignored, so the default digest runs.
        assert_eq!(
            out.content["extraction"]["kind"], "digest",
            "{}",
            out.content
        );
        assert_eq!(
            out.content["extraction"]["digest"]["frames"][0]["text"], "Frame Note From Cellar",
            "{}",
            out.content
        );
        let _ = close_browser_session(key).await;
    }
}

#[tokio::test]
async fn lenient_wait_find_snapshot_warn_and_mutating_click_stays_strict() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, _state) = plant_run_fake("t38-lenient-tools", FakeCfg::default()).await;

    // wait_for action carrying the live-trace garbage key.
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "wait_for", "kind diagnostics": false, "text": "Hello", "timeout_ms": 2000}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    assert_eq!(
        out.content["actions"][0]["status"], "satisfied",
        "{}",
        out.content
    );
    assert!(
        warnings_text(&out.content).contains("kind diagnostics"),
        "wait_for warning must name the key: {}",
        out.content
    );

    // browser.wait tool with the same garbage.
    let wait = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"kind diagnostics": false, "text": "Hello", "timeout_ms": 2000}),
    ))
    .await
    .expect("wait output");
    assert_eq!(wait.content["satisfied"], true, "{}", wait.content);
    assert!(
        warnings_text(&wait.content).contains("kind diagnostics"),
        "browser.wait warning must name the key: {}",
        wait.content
    );

    // browser.find and browser.snapshot are read-only too.
    let find = run_tool_timeout(BrowserFindTool.run(
        &ctx,
        serde_json::json!({"query": "Hello", "bogus_glitch": 1}),
    ))
    .await
    .expect("find output");
    assert!(
        warnings_text(&find.content).contains("bogus_glitch"),
        "browser.find warning must name the key: {}",
        find.content
    );
    let snap =
        run_tool_timeout(BrowserSnapshotTool.run(&ctx, serde_json::json!({"bogus_glitch": true})))
            .await
            .expect("snapshot output");
    assert!(
        warnings_text(&snap.content).contains("bogus_glitch"),
        "browser.snapshot warning must name the key: {}",
        snap.content
    );

    // The same garbage on a mutating click action is still an error.
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [
            {"type": "click", "text": "Continue", "kindplanation": "x"}
        ]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], false, "{}", out.content);
    let entry = &out.content["actions"][0];
    assert_eq!(entry["status"], "failed", "{entry}");
    let err_text = entry["error"].as_str().unwrap_or_default();
    assert!(
        err_text.contains("unknown argument") && err_text.contains("kindplanation"),
        "click must stay strict: {err_text}"
    );
    let _ = close_browser_session("t38-lenient-tools").await;
}
