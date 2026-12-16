//! W5 T41 shape tests (part 2): form-page outline refs, the
//! short-hint modifier, unknown-value fallback, run/wait shapes
//! and the digest frame-inlining cap. See `shape_tests`.
use super::digest::cap_digest;
use super::run_fake::{FakeCfg, plant_run_fake, run_tool_timeout};
use super::shape_tests::{ShapeEnv, form_cfg, iframe_cfg, keys_of, open_shared, slow_cfg, sorted};
use super::*;

#[tokio::test]
async fn outline_form_page_field_ref_fills_via_run() {
    let _guard = fake_shared_lock().lock().await;
    let _env = ShapeEnv::set("outline");
    let (ctx, _state) = plant_run_fake("t41-form", form_cfg()).await;
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "extract", "kind": "digest"}]}),
    ))
    .await
    .expect("run output");
    assert_eq!(
        keys_of(&out.content["extraction"]),
        sorted(&["kind", "outline", "untrusted_page_content"]),
        "{}",
        out.content
    );
    assert_eq!(out.content["extraction"]["kind"], "outline");
    let outline = out.content["extraction"]["outline"]
        .as_str()
        .unwrap_or_default();
    assert!(
        outline.contains("textbox \"Query\" [field name=\"q\" type=\"search\"]"),
        "{outline}"
    );
    // The field name from the outline drives a run fill.
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "fill", "name": "q", "value": "port"}]}),
    ))
    .await
    .expect("run output");
    assert_eq!(out.content["ok"], true, "{}", out.content);
    let _ = close_browser_session("t41-form").await;
}

#[tokio::test]
async fn short_hint_only_on_empty_pages() {
    let _guard = fake_shared_lock().lock().await;
    let empty = FakeCfg {
        title: "Empty".to_owned(),
        digest_json: r#"{"title":"Empty","url":"https://example.com/start","text":"   ","links":[],"forms":[],"frames":[]}"#
            .to_owned(),
        page_text: String::new(),
        structured_text: "   ".to_owned(),
        ..FakeCfg::default()
    };
    let _env = ShapeEnv::set("lean+hint");
    let (content, _s) = open_shared(empty, "hint-empty").await;
    let hint = content["hint"].as_str().unwrap_or_default();
    assert!(
        !hint.is_empty() && hint.chars().count() <= 120 && !hint.contains('\n'),
        "short hint on empty page: {hint:?} in {content}"
    );
    let _ = close_browser_session("shared").await;

    let (content, _s) = open_shared(slow_cfg(), "hint-full-page").await;
    assert!(
        content.get("hint").is_none(),
        "no hint on a normal page in lean+hint: {content}"
    );
    let _ = close_browser_session("shared").await;
}

#[tokio::test]
async fn unknown_shape_falls_back_to_full_with_warning() {
    let _guard = fake_shared_lock().lock().await;
    let _env = ShapeEnv::set("bogus-shape");
    let (content, _s) = open_shared(slow_cfg(), "unknown-shape").await;
    assert_eq!(
        keys_of(&content),
        sorted(&[
            "digest",
            "hint",
            "reused_shared",
            "session",
            "state",
            "title",
            "url",
            "warnings",
        ]),
        "{content}"
    );
    let warnings = content["warnings"]
        .as_array()
        .expect("warnings array")
        .iter()
        .filter_map(|w| w.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        warnings.contains("bogus-shape") && warnings.contains("full"),
        "warning names the bad value and the fallback: {warnings}"
    );
    let _ = close_browser_session("shared").await;
}

#[tokio::test]
async fn run_and_wait_shapes_exact_keys() {
    let _guard = fake_shared_lock().lock().await;
    let (ctx, _s) = plant_run_fake("t41-run-wait", iframe_cfg()).await;

    let _env = ShapeEnv::set("lean");
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "extract", "kind": "digest"}]}),
    ))
    .await
    .expect("run output");
    assert_eq!(
        keys_of(&out.content),
        sorted(&[
            "actions",
            "extraction",
            "ok",
            "session",
            "untrusted_page_content",
            "url",
        ]),
        "{}",
        out.content
    );
    let text = out.content["extraction"]["digest"]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        text.contains("[frame /inner]\nFrame Note From Cellar\n[/frame]"),
        "lean run extraction inlines the frame: {text:?}"
    );
    let wait = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"text": "Main page", "timeout_ms": 2000}),
    ))
    .await
    .expect("wait output");
    assert_eq!(
        keys_of(&wait.content),
        sorted(&[
            "condition",
            "digest",
            "satisfied",
            "session",
            "timeout_ms",
            "untrusted_page_content",
            "url",
            "waited_ms",
        ]),
        "{}",
        wait.content
    );

    let _env = ShapeEnv::set("outline");
    let out = run_tool_timeout(BrowserRunTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "extract", "kind": "digest"}]}),
    ))
    .await
    .expect("run output");
    let outline = out.content["extraction"]["outline"]
        .as_str()
        .unwrap_or_default();
    assert!(
        outline.contains("[frame /inner]\nFrame Note From Cellar\n[/frame]"),
        "outline inlines the same-origin frame: {outline}"
    );
    let wait = run_tool_timeout(BrowserWaitTool.run(
        &ctx,
        serde_json::json!({"text": "Main page", "timeout_ms": 2000}),
    ))
    .await
    .expect("wait output");
    assert_eq!(
        keys_of(&wait.content),
        sorted(&[
            "condition",
            "outline",
            "satisfied",
            "session",
            "timeout_ms",
            "untrusted_page_content",
            "url",
            "waited_ms",
        ]),
        "{}",
        wait.content
    );
    let _ = close_browser_session("t41-run-wait").await;
}

#[test]
fn cap_digest_inlines_same_origin_frame_only() {
    let capped = cap_digest(serde_json::json!({
        "title": "T", "url": "https://example.com",
        "text": "Main page text",
        "links": [], "forms": [],
        "frames": [
            {"src": "https://example.com/inner?x=1", "same_origin": true, "text": "Frame Note"},
            {"src": "https://other.example/embed", "same_origin": false, "text": ""},
        ],
    }));
    let text = capped["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("[frame /inner]\nFrame Note\n[/frame]"),
        "same-origin frame inline with src path: {text:?}"
    );
    assert!(
        !text.contains("other.example"),
        "cross-origin not inline: {text:?}"
    );
    assert_eq!(capped["frames"][0]["text"], "Frame Note");
}

#[test]
fn shape_parse_and_resolve_precedence() {
    use super::shape::frame_path_of;
    let parse = |raw: Option<&str>| ResolvedResultShape::parse_raw(raw, "test");
    assert_eq!(parse(None).shape, ResultShape::Full);
    assert_eq!(parse(Some("")).shape, ResultShape::Full);
    assert_eq!(parse(Some("full")).shape, ResultShape::Full);
    assert_eq!(parse(Some("LEAN")).shape, ResultShape::Lean);
    assert_eq!(parse(Some(" outline ")).shape, ResultShape::Outline);
    let lean_hint = parse(Some("lean+hint"));
    assert_eq!(lean_hint.shape, ResultShape::Lean);
    assert!(lean_hint.short_hint);
    assert!(lean_hint.warning.is_none());
    let full_hint = parse(Some("full+hint"));
    assert_eq!(full_hint.shape, ResultShape::Full);
    assert!(full_hint.short_hint);
    let unknown = parse(Some("wide"));
    assert_eq!(unknown.shape, ResultShape::Full);
    assert!(!unknown.short_hint);
    assert!(
        unknown
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("wide") && w.contains("accepted")),
        "{unknown:?}"
    );
    // Env wins over config; empty env falls through to config.
    assert_eq!(
        ResolvedResultShape::resolve(Some("lean"), Some("outline")).shape,
        ResultShape::Lean
    );
    assert_eq!(
        ResolvedResultShape::resolve(Some("  "), Some("outline")).shape,
        ResultShape::Outline
    );
    assert_eq!(
        ResolvedResultShape::resolve(None, None).shape,
        ResultShape::Full
    );
    assert_eq!(frame_path_of("https://example.com/inner?x=1"), "/inner");
    assert_eq!(frame_path_of("https://example.com"), "example.com");
    assert_eq!(frame_path_of("/local/path#frag"), "/local/path");
    assert!(SHORT_EMPTY_HINT.chars().count() <= 120);
    assert!(!SHORT_EMPTY_HINT.contains('\n'));
}

/// Evidence printer for the T41 report: run with
/// `cargo test print_shape_payloads -- --ignored --nocapture`.
#[tokio::test]
#[ignore = "evidence printer"]
async fn print_shape_payloads_for_report() {
    let _guard = fake_shared_lock().lock().await;
    for shape in ["full", "lean", "outline"] {
        for (page, cfg) in [("slow-notice", slow_cfg()), ("iframe", iframe_cfg())] {
            let _env = ShapeEnv::set(shape);
            let (content, _s) = open_shared(cfg, &format!("print-{shape}-{page}")).await;
            println!(
                "=== shape={shape} page={page} ===\n{}",
                serde_json::to_string_pretty(&content).expect("payload json")
            );
            let _ = close_browser_session("shared").await;
        }
    }
}
