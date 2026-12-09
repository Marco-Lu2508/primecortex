use super::super::web_html::{html_to_text, inline_text};
use super::super::web_http::{
    SEARCH_URL_ENV, guard_url, is_blocked_host, is_global_ip, parse_http_url,
};
use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Mutex;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serializes the one test that touches the process env.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "web-test".into(),
    }
}

/// HTML fixture: exercises title, script/style removal, block tags,
/// entities (named + numeric) and inline markup.
const HTML_FIXTURE: &str = "<html><head><title>Fixture &amp; Page</title>\
<style>body{color:red}</style></head><body><h1>Heading One</h1>\
<p>Hello <b>world</b> &lt;tag&gt; &#65;&#x42;</p>\
<script>var secret = \"should-not-appear\";</script>\
<p>Second paragraph.</p></body></html>";

/// Raw HTTP response for a fixture path.
fn fixture_response(request: &str) -> String {
    if request.contains("/redir ") || request.contains("/redir?") {
        "HTTP/1.1 302 Found\r\nLocation: /page\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_owned()
    } else if request.contains("/big ") {
        let body = "x".repeat(10_000);
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    } else if request.contains("/image ") {
        // 8 arbitrary non-text bytes stand in for a binary body.
        let mut response =
            b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 8\r\nConnection: close\r\n\r\n"
                .to_vec();
        response.extend_from_slice(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n']);
        String::from_utf8_lossy(&response).into_owned()
    } else if request.contains("/plain ") {
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello plain"
            .to_owned()
    } else if request.contains("/search?") || request.contains("format=json") {
        let body = r#"{"results":[
{"title":"Result <b>One</b>","url":"https://example.invalid/one","content":"Snippet <i>one</i> here"},
{"title":"Two","url":"https://example.invalid/two","content":"Snippet two"},
{"title":"No URL entry","content":"must be skipped"}]}"#;
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{HTML_FIXTURE}",
            HTML_FIXTURE.len()
        )
    }
}

/// Spawn a one-purpose HTTP fixture server on loopback; returns the
/// base URL (`http://127.0.0.1:<port>`).
async fn spawn_fixture_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture server");
    let addr = listener.local_addr().expect("fixture addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match tokio::time::timeout(Duration::from_millis(300), socket.read(&mut buf))
                        .await
                    {
                        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                        Ok(Ok(n)) => {
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let response = fixture_response(&head);
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn fetch_html_extracts_text_without_scripts() {
    let base = spawn_fixture_server().await;
    let tool = WebFetchTool;
    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/page"),
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect("html fetch must succeed");
    assert_eq!(out.content["status"], serde_json::json!(200));
    assert_eq!(out.content["extracted_as"], serde_json::json!("html_text"));
    let content = out.content["content"].as_str().expect("content");
    assert!(content.contains("Fixture & Page"), "title, got: {content}");
    assert!(content.contains("Heading One"), "got: {content}");
    assert!(
        content.contains("Hello world <tag> AB"),
        "entities+inline, got: {content}"
    );
    assert!(content.contains("Second paragraph."), "got: {content}");
    assert!(
        !content.contains("should-not-appear"),
        "script leaked: {content}"
    );
    assert!(!content.contains("color:red"), "style leaked: {content}");
    assert!(!out.content["truncated"].as_bool().expect("truncated"));
}

#[tokio::test]
async fn fetch_follows_redirect_and_passes_plain_text() {
    let base = spawn_fixture_server().await;
    let tool = WebFetchTool;
    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/redir"),
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect("redirect fetch must succeed");
    let content = out.content["content"].as_str().expect("content");
    assert!(
        content.contains("Heading One"),
        "redirect target, got: {content}"
    );
    assert!(
        out.content["url"].as_str().expect("url").ends_with("/page"),
        "final url must be the redirect target, got: {}",
        out.content["url"]
    );

    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/plain"),
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect("plain fetch must succeed");
    assert_eq!(out.content["content"], serde_json::json!("hello plain"));
    assert_eq!(out.content["extracted_as"], serde_json::json!("text"));
}

#[tokio::test]
async fn fetch_rejects_binary_and_oversized_bodies() {
    let base = spawn_fixture_server().await;
    let tool = WebFetchTool;

    let err = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/image"),
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect_err("binary body must be refused");
    assert!(format!("{err}").contains("non-textual"), "got: {err}");

    let err = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/big"),
                "max_bytes": 1024,
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect_err("oversized body must be refused");
    assert!(format!("{err}").contains("size cap"), "got: {err}");
}

#[tokio::test]
async fn ssrf_denies_loopback_by_default_and_allows_with_flag() {
    let base = spawn_fixture_server().await;
    let tool = WebFetchTool;

    let err = tool
        .run(&ctx(), serde_json::json!({"url": format!("{base}/page")}))
        .await
        .expect_err("loopback fetch without flag must be denied");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );

    // The name-based guard fires before any network access, so this
    // never resolves or connects.
    let err = tool
        .run(
            &ctx(),
            serde_json::json!({"url": "http://localhost:9/page"}),
        )
        .await
        .expect_err("localhost fetch without flag must be denied");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );

    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/page"),
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect("loopback fetch with flag must succeed");
    assert_eq!(out.content["status"], serde_json::json!(200));
}

#[tokio::test]
async fn search_queries_endpoint_and_caps_results() {
    let base = spawn_fixture_server().await;
    let tool = WebSearchTool;

    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "query": "prime cortex",
                "endpoint": base,
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect("search must succeed");
    assert_eq!(out.content["query"], serde_json::json!("prime cortex"));
    let results = out.content["results"].as_array().expect("results");
    // The fixture's third entry has no URL and must be skipped.
    assert_eq!(results.len(), 2, "got: {results:?}");
    assert_eq!(results[0]["title"], serde_json::json!("Result One"));
    assert_eq!(
        results[0]["url"],
        serde_json::json!("https://example.invalid/one")
    );
    assert_eq!(results[0]["snippet"], serde_json::json!("Snippet one here"));

    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "query": "prime cortex",
                "endpoint": base,
                "limit": 1,
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect("search with limit must succeed");
    assert_eq!(out.content["results"].as_array().expect("results").len(), 1);

    // The SSRF guard applies to the search endpoint too.
    let err = tool
        .run(&ctx(), serde_json::json!({"query": "x", "endpoint": base}))
        .await
        .expect_err("loopback search endpoint without flag must be denied");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point: \
              no concurrent test may touch the env meanwhile"
)]
async fn search_without_endpoint_is_honest_unsupported() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SEARCH_URL_ENV).ok();
    // SAFETY: guarded by ENV_LOCK so no other test reads the env
    // concurrently; the variable is restored before the lock drops.
    unsafe { std::env::remove_var(SEARCH_URL_ENV) };
    let tool = WebSearchTool;
    let err = tool
        .run(&ctx(), serde_json::json!({"query": "anything"}))
        .await
        .expect_err("unconfigured search must be Unsupported, not fabricated");
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SEARCH_URL_ENV, value) };
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    let message = format!("{err}");
    assert!(
        message.contains(SEARCH_URL_ENV),
        "must name the env var to set, got: {message}"
    );
}

#[tokio::test]
async fn browser_fetch_is_always_unsupported() {
    let tool = BrowserFetchTool;
    assert_eq!(tool.definition().name, "browser.fetch");
    let err = tool
        .run(
            &ctx(),
            serde_json::json!({"url": "https://example.invalid/"}),
        )
        .await
        .expect_err("browser.fetch must never fake a result");
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
}

#[test]
fn html_stripper_handles_blocks_entities_and_comments() {
    let text = html_to_text(
        "<!-- hidden comment --><div><p>One&nbsp;two</p><ul><li>a</li><li>b</li></ul></div>\
         <p>unclosed <b>bold</p> tail &#169; &unknown;",
    );
    assert!(text.contains("One two"), "got: {text:?}");
    assert!(
        text.contains("a\nb"),
        "list items on own lines, got: {text:?}"
    );
    assert!(text.contains("unclosed bold"), "got: {text:?}");
    assert!(text.contains('©'), "numeric entity, got: {text:?}");
    assert!(
        text.contains("&unknown;"),
        "unknown entity stays literal, got: {text:?}"
    );
    assert!(!text.contains("hidden comment"), "got: {text:?}");
    assert_eq!(inline_text("<b> spaced </b>  out"), "spaced out");
}

#[test]
fn ssrf_host_and_ip_classification() {
    for blocked in [
        "localhost",
        "LOCALHOST.",
        "api.localhost",
        "printer.local",
        "svc.internal",
        "127.0.0.1",
        "127.5.0.9",
        "10.0.0.5",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "198.18.0.1",
        "240.0.0.1",
        "224.0.0.1",
        "[::1]",
        "[::ffff:127.0.0.1]",
        "[fd00::1]",
        "[fe80::1]",
        "[2001:db8::1]",
    ] {
        // `IpAddr::parse` rejects the bracketed form; strip brackets.
        let host = blocked.trim_start_matches('[').trim_end_matches(']');
        assert!(is_blocked_host(host), "{blocked} must be blocked");
    }
    for allowed in [
        "example.com",
        "93.184.216.34",
        "8.8.8.8",
        "172.32.0.1",
        "100.128.0.1",
        "198.20.0.1",
        "[2606:4700:4700::1111]",
    ] {
        let host = allowed.trim_start_matches('[').trim_end_matches(']');
        assert!(!is_blocked_host(host), "{allowed} must be allowed");
    }
    assert!(is_global_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    assert!(!is_global_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 0, 1))));
    assert!(!is_global_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    assert!(is_global_ip(IpAddr::V6(
        "2606:4700:4700::1111".parse().expect("v6")
    )));
    // NAT64 well-known prefix embedding a private IPv4 stays blocked.
    assert!(is_blocked_host("64:ff9b::a9fe:a9fe"));
}

#[test]
fn redirect_target_guard_rechecks_each_hop() {
    // A public URL redirecting to loopback must be refused at the hop.
    let target = parse_http_url("http://127.0.0.1:2379/v2/keys/").expect("url");
    let err = guard_url(&target, false).expect_err("redirect to loopback must be refused");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    guard_url(&target, true).expect("flag lifts the guard (tests)");
    let public = parse_http_url("https://example.com/path").expect("url");
    guard_url(&public, false).expect("public host passes");

    let err = parse_http_url("ftp://example.com/file").expect_err("non-http scheme");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
    let err = parse_http_url("http:///").expect_err("missing host");
    assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
}

#[test]
fn search_result_extraction_caps_and_cleans() {
    let parsed = serde_json::json!({"results": [
        {"title": "<b>A</b>", "url": "https://a.invalid/", "content": "one"},
        {"title": "B", "url": "https://b.invalid/", "content": "two"},
        {"title": "C", "url": "https://c.invalid/", "content": "three"},
    ]});
    let results = extract_results(&parsed, 2);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["title"], serde_json::json!("A"));
    assert!(extract_results(&serde_json::json!({}), 5).is_empty());
    assert!(extract_results(&serde_json::json!({"results": "nope"}), 5).is_empty());
}
