//! W5 T41 browser result shapes: `full` (default, today's payload),
//! `lean` (digest only, no AX state, no hint) and `outline`
//! (Hermes-style AX outline instead of the digest), selected by
//! `PRIMECORTEX_BROWSER_RESULT_SHAPE`, plus the `+hint` short-hint
//! modifier that fires only on empty pages. Same-origin frame text
//! is inlined into `digest.text` in `full`/`lean`.
use super::run_fake::{FakeCfg, FakeState, run_tool_timeout, start_run_fake};
use super::*;
use crate::builtins::browser_cua::BrowserCuaTool;

const SHAPE_ENV: &str = "PRIMECORTEX_BROWSER_RESULT_SHAPE";

/// Sets the shape env var for one test and restores it on drop.
/// Tests hold `fake_shared_lock`, serialising env mutation against
/// the other browser tests.
pub(crate) struct ShapeEnv(Option<String>);

impl ShapeEnv {
    pub(crate) fn set(v: &str) -> Self {
        let prev = std::env::var(SHAPE_ENV).ok();
        // SAFETY: serialized by fake_shared_lock in every caller.
        unsafe { std::env::set_var(SHAPE_ENV, v) };
        Self(prev)
    }
}

impl Drop for ShapeEnv {
    fn drop(&mut self) {
        match &self.0 {
            Some(v) => unsafe { std::env::set_var(SHAPE_ENV, v) },
            None => unsafe { std::env::remove_var(SHAPE_ENV) },
        }
    }
}

pub(crate) fn keys_of(v: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = v
        .as_object()
        .map_or_else(Vec::new, |m| m.keys().cloned().collect());
    keys.sort();
    keys
}

pub(crate) fn sorted(parts: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = parts.iter().map(|s| (*s).to_owned()).collect();
    out.sort();
    out
}

fn ax_node(role: &str, name: &str, backend: i64) -> serde_json::Value {
    serde_json::json!({
        "role": {"value": role},
        "name": {"value": name},
        "backendDOMNodeId": backend,
    })
}

/// Slow-notice-like page: the answer heading is already present.
pub(crate) fn slow_cfg() -> FakeCfg {
    let nodes = vec![
        ax_node("heading", "Slow Post Arrives At Dawn", 11),
        ax_node("link", "Next page", 12),
        ax_node("staticText", "The notice is already here.", 13),
    ];
    FakeCfg {
        title: "Slow notice".to_owned(),
        ax_nodes_json: serde_json::to_string(&nodes).expect("nodes json"),
        digest_json: serde_json::json!({
            "title": "Slow notice", "url": "https://example.com/start",
            "text": "## Slow Post Arrives At Dawn\n\nThe notice is already here.",
            "links": [{"text": "Next page", "href": "https://example.com/next"}],
            "forms": [], "frames": [],
        })
        .to_string(),
        page_text: "Slow Post Arrives At Dawn The notice is already here.".to_owned(),
        ..FakeCfg::default()
    }
}

/// Iframe page: same-origin frame text lives in `frames[0]`.
pub(crate) fn iframe_cfg() -> FakeCfg {
    let nodes = vec![
        ax_node("heading", "Main heading", 21),
        ax_node("staticText", "Main page text", 22),
    ];
    FakeCfg {
        title: "Iframe note".to_owned(),
        ax_nodes_json: serde_json::to_string(&nodes).expect("nodes json"),
        digest_json: serde_json::json!({
            "title": "Iframe note", "url": "https://example.com/start",
            "text": "Main page text",
            "links": [], "forms": [],
            "frames": [{"src": "https://example.com/inner", "same_origin": true,
                         "text": "Frame Note From Cellar"}],
        })
        .to_string(),
        page_text: "Main page text".to_owned(),
        ..FakeCfg::default()
    }
}

/// Form page: one search field with a digest field name.
pub(crate) fn form_cfg() -> FakeCfg {
    let nodes = vec![
        ax_node("textbox", "Query", 31),
        ax_node("button", "Search", 32),
    ];
    FakeCfg {
        title: "Search".to_owned(),
        ax_nodes_json: serde_json::to_string(&nodes).expect("nodes json"),
        digest_json: serde_json::json!({
            "title": "Search", "url": "https://example.com/start",
            "text": "Search the depot",
            "links": [],
            "forms": [{"action": "https://example.com/go", "method": "get",
                       "fields": [{"name": "q", "label": "Query", "type": "search"}]}],
            "frames": [],
        })
        .to_string(),
        page_text: "Search the depot".to_owned(),
        ..FakeCfg::default()
    }
}

/// Plant the ephemeral `shared` session and run `browser.open`.
pub(crate) async fn open_shared(
    cfg: FakeCfg,
    tag: &str,
) -> (
    serde_json::Value,
    std::sync::Arc<std::sync::Mutex<FakeState>>,
) {
    let _ = tag;
    let (addr, state) = start_run_fake(cfg).await;
    let eph_dir = std::env::temp_dir().join(format!("pcx5-shape-{tag}-ephemeral"));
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
        session_id: "shape-test".into(),
    };
    let out = run_tool_timeout(BrowserOpenTool.run(&ctx, serde_json::json!({})))
        .await
        .expect("open output");
    assert!(!out.is_error, "{out:?}");
    (out.content, state)
}

#[tokio::test]
async fn lean_open_iframe_exact_keys_and_frame_text_inline() {
    let _guard = fake_shared_lock().lock().await;
    let _env = ShapeEnv::set("lean");
    let (content, _state) = open_shared(iframe_cfg(), "lean-iframe").await;
    assert_eq!(
        keys_of(&content),
        sorted(&[
            "captcha_detected",
            "digest",
            "reused_shared",
            "session",
            "title",
            "untrusted_page_content",
            "url",
        ]),
        "{content}"
    );
    assert_eq!(content["untrusted_page_content"], true);
    assert_eq!(content["captcha_detected"], false);
    let text = content["digest"]["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("[frame /inner]\nFrame Note From Cellar\n[/frame]"),
        "same-origin frame text inline in digest.text: {text:?}"
    );
    assert_eq!(
        content["digest"]["frames"][0]["text"], "Frame Note From Cellar",
        "{content}"
    );
    let _ = close_browser_session("shared").await;
}

#[tokio::test]
async fn lean_open_slow_notice_has_no_state_or_hint() {
    let _guard = fake_shared_lock().lock().await;
    let _env = ShapeEnv::set("lean");
    let (content, _state) = open_shared(slow_cfg(), "lean-slow").await;
    assert_eq!(
        keys_of(&content),
        sorted(&[
            "captcha_detected",
            "digest",
            "reused_shared",
            "session",
            "title",
            "untrusted_page_content",
            "url",
        ]),
        "{content}"
    );
    let text = content["digest"]["text"].as_str().unwrap_or_default();
    assert!(text.contains("## Slow Post Arrives At Dawn"), "{text}");
    let _ = close_browser_session("shared").await;
}

pub(crate) fn outline_ref_id(outline: &str, needle: &str) -> u64 {
    let line = outline
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("outline line containing {needle:?}: {outline}"));
    let inner = line
        .split("[#")
        .nth(1)
        .unwrap_or_else(|| panic!("ref id in line {line:?}"));
    inner
        .split(']')
        .next()
        .unwrap_or_default()
        .parse::<u64>()
        .expect("numeric ref id")
}

#[tokio::test]
async fn outline_open_slow_notice_lines_and_cua_ref_resolves() {
    let _guard = fake_shared_lock().lock().await;
    let _env = ShapeEnv::set("outline");
    let (content, state) = open_shared(slow_cfg(), "outline-slow").await;
    assert_eq!(
        keys_of(&content),
        sorted(&[
            "captcha_detected",
            "outline",
            "reused_shared",
            "session",
            "title",
            "untrusted_page_content",
            "url",
        ]),
        "{content}"
    );
    let outline = content["outline"].as_str().unwrap_or_default();
    assert!(
        outline.contains("heading \"Slow Post Arrives At Dawn\" [level=2]"),
        "{outline}"
    );
    assert!(
        outline.contains("link \"Next page\" [href=\"https://example.com/next\"]"),
        "{outline}"
    );
    assert_eq!(content["untrusted_page_content"], true);
    // The [#id] ref resolves against the stored AX snapshot (cua).
    let heading_id = outline_ref_id(outline, "Slow Post Arrives At Dawn");
    {
        let arc = lookup_web_browser("shared").expect("shared session");
        let sess = arc.lock().await;
        let node = sess
            .last_ax_snapshot
            .as_ref()
            .and_then(|s| {
                s.by_id
                    .get(&u32::try_from(heading_id).expect("id fits u32"))
            })
            .expect("outline ref resolves in last AX snapshot");
        assert_eq!(node.name, "Slow Post Arrives At Dawn");
    }
    // ...and drives a cua click on the fake page.
    let ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "shape-test".into(),
    };
    let out = run_tool_timeout(BrowserCuaTool.run(
        &ctx,
        serde_json::json!({"actions": [{"type": "click", "target": heading_id}]}),
    ))
    .await
    .expect("cua output");
    let pressed = state.lock().expect("state").pressed;
    assert!(
        pressed >= 1,
        "cua click by outline ref must press the mouse: {pressed} in {}",
        out.content
    );
    let _ = close_browser_session("shared").await;
}
