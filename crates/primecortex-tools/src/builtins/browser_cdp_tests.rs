use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "browser-test".into(),
    }
}

#[test]
fn page_ws_url_picks_first_page_target() {
    let list = serde_json::json!([
        {"type": "background_page", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/bg"},
        {"type": "page", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/abc"},
        {"type": "page", "webSocketDebuggerUrl": "ws://127.0.0.1:9222/devtools/page/second"},
    ]);
    assert_eq!(
        page_ws_url(&list).as_deref(),
        Some("ws://127.0.0.1:9222/devtools/page/abc")
    );
    // No page entry / malformed payloads -> None (never guesses).
    assert_eq!(page_ws_url(&serde_json::json!([])), None);
    assert_eq!(page_ws_url(&serde_json::json!({"not": "array"})), None);
    assert_eq!(
        page_ws_url(&serde_json::json!([{"type": "page", "webSocketDebuggerUrl": "  "}])),
        None
    );
    assert_eq!(page_ws_url(&serde_json::json!([{"type": "page"}])), None);
}

#[test]
fn extract_rendered_text_handles_object_and_string_shapes() {
    let obj = serde_json::json!({"title": "Hello", "text": "rendered body"});
    let (title, text) = extract_rendered_text(&obj).expect("object shape");
    assert_eq!(title.as_deref(), Some("Hello"));
    assert_eq!(text, "rendered body");

    let bare = extract_rendered_text(&serde_json::json!("just text")).expect("string shape");
    assert_eq!(bare, (None, "just text".to_owned()));

    // Missing text field must not fabricate an empty success.
    assert!(extract_rendered_text(&serde_json::json!({"title": "x"})).is_none());
    assert!(extract_rendered_text(&serde_json::Value::Null).is_none());
    assert!(extract_rendered_text(&serde_json::json!({"text": 42})).is_none());
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn browser_fetch_without_chromium_is_honest_unsupported() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(CHROMIUM_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(CHROMIUM_ENV) };
    let tool = BrowserFetchTool;
    let err = tool
        .run(
            &ctx(),
            serde_json::json!({"url": "https://example.invalid/"}),
        )
        .await
        .expect_err("unconfigured browser.fetch must be Unsupported, never faked");
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(CHROMIUM_ENV, value) };
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(
        format!("{err}").contains(CHROMIUM_ENV),
        "must name the env var to set, got: {err}"
    );
    assert_eq!(tool.definition().name, "browser.fetch");
    assert!(!tool.definition().requires_approval);
}

/// Real-Chromium end-to-end (JS rendering): serves a page whose text is
/// produced by script, renders it with the binary named by
/// `PRIMECORTEX_CHROMIUM`, and asserts the script-generated text appears.
///
/// Ignored by default: CI/dev machines without Chromium must stay green.
/// Run explicitly with:
///   PRIMECORTEX_CHROMIUM=/usr/bin/chromium cargo test -p primecortex-tools browser_fetch_renders_js -- --ignored
#[tokio::test]
#[ignore = "needs a real Chromium binary via PRIMECORTEX_CHROMIUM env var"]
async fn browser_fetch_renders_js_text_end_to_end() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // Local fixture server: body text exists only after JS runs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let body = "<html><head><title>JS Fixture</title></head><body>\
                            <script>document.body.textContent = 'rendered-by-javascript';</script>\
                            </body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(resp.as_bytes()).await;
            });
        }
    });
    let url = format!("http://{addr}/page");
    let tool = BrowserFetchTool;
    let out = tool
        .run(
            &ctx(),
            serde_json::json!({"url": url, "allow_private_localhost": true, "timeout_seconds": 30}),
        )
        .await
        .expect("chromium render must succeed when PRIMECORTEX_CHROMIUM is set");
    assert_eq!(out.content["engine"], serde_json::json!("chromium-cdp"));
    let content = out.content["content"].as_str().expect("content");
    assert!(
        content.contains("rendered-by-javascript"),
        "JS-rendered text expected, got: {content:?}"
    );
}
