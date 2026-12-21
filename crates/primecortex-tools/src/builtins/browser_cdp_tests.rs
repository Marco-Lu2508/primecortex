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
    assert_eq!(
        page_ws_url(
            &serde_json::json!([{"type": "page", "webSocketDebuggerUrl": "ws://evil.example:9222/devtools/page/1"}])
        ),
        None
    );
    assert!(page_ws_url(&serde_json::json!([{"type": "page", "webSocketDebuggerUrl": "ws://[::1]:9222/devtools/page/1"}])).is_some());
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
    let tool = BrowserFetchTool::for_test_allow_private();
    let out = tool
        .run(
            &ctx(),
            serde_json::json!({"url": url, "timeout_seconds": 30}),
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

#[test]
fn browser_schema_has_no_allow_private_escape_hatch() {
    let def = BrowserFetchTool.definition();
    let props = def.parameters["properties"]
        .as_object()
        .expect("browser.fetch properties");
    assert!(
        !props.contains_key("allow_private_localhost"),
        "browser.fetch schema must not offer allow_private_localhost: {props:?}"
    );
    // The residual DNS risk must be named in the tool description.
    assert!(
        def.description.contains("RESIDUAL RISK"),
        "description must honestly name the DNS residual risk: {}",
        def.description
    );
    assert!(
        def.description.contains("Chromium resolves DNS itself"),
        "description must state Chromium resolves DNS itself: {}",
        def.description
    );
}

#[tokio::test]
async fn browser_fetch_refuses_private_start_urls_before_launch() {
    // Guard runs before the Chromium-config check, so these fail
    // with PermissionDenied (not Unsupported) even unconfigured —
    // proving refusal happens before any launch. A model-supplied
    // allow_private_localhost argument is ignored.
    let tool = BrowserFetchTool;
    for url in [
        "http://127.0.0.1:2379/v2/keys/",
        "http://127.0.0.1/page",
        "http://localhost/admin",
        "http://printer.local/",
        "http://svc.internal/",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::1]/",
    ] {
        let err = tool
            .run(
                &ctx(),
                serde_json::json!({
                    "url": url,
                    "allow_private_localhost": true,
                }),
            )
            .await
            .expect_err("private/loopback start URL must be refused before launch");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "{url} -> {err:?}"
        );
    }
}

#[test]
fn chromium_argv_pins_ephemeral_profile_and_dirs_are_unique() {
    // Held because the assertion reads PRIMECORTEX_CHROMIUM_NO_SANDBOX,
    // which the opt-in test mutates under the same lock.
    let _guard = ENV_LOCK.lock().expect("env lock");
    let profile = ephemeral_profile_dir();
    let argv = chromium_argv("/usr/bin/chromium", 9222, &profile, None);
    let expected = format!("--user-data-dir={}", profile.to_string_lossy());
    assert!(
        argv.iter().any(|a| a == &expected),
        "argv must carry the ephemeral profile: {argv:?}"
    );
    assert!(
        argv.iter().any(|a| a == "--remote-debugging-port=9222"),
        "argv must carry the debug port: {argv:?}"
    );
    // `--no-sandbox` only when running as root (effective uid 0) or
    // when the operator explicitly opted in via the env var.
    assert_eq!(
        argv.iter().any(|a| a == "--no-sandbox"),
        running_as_root() || chromium_no_sandbox_opted_in(),
        "no-sandbox flag must match root/opt-in status: {argv:?}"
    );
    // Per call: two calls never share a profile (no cookie persistence
    // across calls, no ambient operator profile).
    assert_ne!(
        ephemeral_profile_dir(),
        ephemeral_profile_dir(),
        "ephemeral profile dirs must be unique per call"
    );
}

#[test]
fn euid_is_root_from_status_reads_effective_uid() {
    assert!(euid_is_root_from_status(Some(
        "Name:\tx\nUid:\t0\t0\t0\t0\n"
    )));
    // Real uid root-ish but effective non-root -> not root.
    assert!(!euid_is_root_from_status(Some("Uid:\t0\t1000\t0\t0\n")));
    assert!(!euid_is_root_from_status(Some(
        "Uid:\t1000\t1000\t1000\t1000\n"
    )));
    assert!(!euid_is_root_from_status(Some("Name:\tx\n")));
    assert!(!euid_is_root_from_status(None));
    assert!(!euid_is_root_from_status(Some("Uid:\t\n")));
}

#[test]
#[allow(
    clippy::await_holding_lock,
    reason = "test holds the env lock for its whole body"
)]
fn chromium_env_is_scrubbed_and_home_is_ephemeral() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var("PRIMECORTEX_API_KEY").ok();
    // SAFETY: ENV_LOCK held; restored before it drops.
    unsafe { std::env::set_var("PRIMECORTEX_API_KEY", "fake-secret-for-test") };
    let profile = ephemeral_profile_dir();
    let env = chromium_env(&profile);
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var("PRIMECORTEX_API_KEY", value) };
    } else {
        // SAFETY: still under ENV_LOCK.
        unsafe { std::env::remove_var("PRIMECORTEX_API_KEY") };
    }
    assert!(
        !env.contains_key("PRIMECORTEX_API_KEY"),
        "Chromium env must not carry provider keys: {env:?}"
    );
    assert!(
        env.values().all(|v| !v.contains("fake-secret-for-test")),
        "secret value must not leak into any Chromium env var"
    );
    assert_eq!(
        env.get("HOME").map(String::as_str),
        Some(profile.to_string_lossy().as_ref()),
        "HOME must be pinned to the ephemeral profile"
    );
}

#[test]
fn chromium_no_sandbox_env_parsing_accepts_only_explicit_yes_values() {
    for yes in ["1", "true", "TRUE", "Yes", " yes ", "1 "] {
        assert!(
            chromium_no_sandbox_from_value(Some(yes)),
            "{yes:?} must opt into --no-sandbox"
        );
    }
    // Unset/empty/off-like/unknown values must never opt in: a stray
    // variable must not silently strip Chromium's sandbox.
    for no in [
        None,
        Some(""),
        Some("0"),
        Some("false"),
        Some("no"),
        Some("2"),
        Some("enabled"),
    ] {
        assert!(
            !chromium_no_sandbox_from_value(no),
            "{no:?} must not opt into --no-sandbox"
        );
    }
}

#[test]
fn chromium_argv_adds_no_sandbox_only_with_explicit_opt_in() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(CHROMIUM_NO_SANDBOX_ENV).ok();
    let profile = ephemeral_profile_dir();
    // SAFETY: ENV_LOCK held; restored before it drops.
    unsafe { std::env::set_var(CHROMIUM_NO_SANDBOX_ENV, "1") };
    let argv = chromium_argv("/usr/bin/chromium", 9222, &profile, None);
    assert!(
        argv.iter().any(|a| a == "--no-sandbox"),
        "explicit opt-in must add --no-sandbox: {argv:?}"
    );
    // SAFETY: still under ENV_LOCK.
    unsafe { std::env::remove_var(CHROMIUM_NO_SANDBOX_ENV) };
    let argv = chromium_argv("/usr/bin/chromium", 9222, &profile, None);
    assert_eq!(
        argv.iter().any(|a| a == "--no-sandbox"),
        running_as_root(),
        "without opt-in, --no-sandbox must follow root status only: {argv:?}"
    );
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(CHROMIUM_NO_SANDBOX_ENV, value) };
    }
}

#[test]
fn decode_base64_roundtrip_handles_padding() {
    // Moved from the deleted browser_dom tools (media.rs caller kept).
    assert_eq!(decode_base64("SGVsbG8=").expect("b64"), b"Hello");
    assert_eq!(decode_base64("AQID").expect("b64"), &[1, 2, 3]);
}

#[test]
fn chromium_argv_adds_proxy_and_disables_quic_only_when_proxied() {
    let profile = ephemeral_profile_dir();
    let proxy_addr: std::net::SocketAddr = "127.0.0.1:18080".parse().expect("proxy addr");
    let argv = chromium_argv("/usr/bin/chromium", 9222, &profile, Some(proxy_addr));
    assert!(
        argv.iter()
            .any(|a| a == "--proxy-server=http://127.0.0.1:18080"),
        "argv must carry the proxy server: {argv:?}"
    );
    assert!(
        argv.iter().any(|a| a == "--disable-quic"),
        "QUIC/UDP would bypass the TCP proxy: {argv:?}"
    );
    // Chromium bypasses proxies for loopback and link-local hosts
    // (127.0.0.1/8, [::1], 169.254/16, [fe80::]/10) unless the implicit
    // rules are removed; without this flag ws://127.0.0.1:<port> and the
    // metadata address would go direct, around the proxy.
    assert!(
        argv.iter().any(|a| a == "--proxy-bypass-list=<-loopback>"),
        "implicit loopback/link-local proxy bypass must be removed: {argv:?}"
    );
    // Flags sit before the trailing about:blank target.
    assert_eq!(argv.last().map(String::as_str), Some("about:blank"));
    for flag in [
        "--disable-background-networking",
        "--disable-component-update",
    ] {
        assert!(argv.iter().any(|a| a == flag), "missing {flag}: {argv:?}");
    }

    let plain = chromium_argv("/usr/bin/chromium", 9222, &profile, None);
    assert!(
        !plain.iter().any(|a| a.starts_with("--proxy-server")),
        "no proxy flag without a proxy: {plain:?}"
    );
    assert!(
        !plain.iter().any(|a| a == "--disable-quic"),
        "no quic flag without a proxy: {plain:?}"
    );
    assert!(
        !plain.iter().any(|a| a.starts_with("--proxy-bypass-list")),
        "no bypass-list flag without a proxy: {plain:?}"
    );
}
