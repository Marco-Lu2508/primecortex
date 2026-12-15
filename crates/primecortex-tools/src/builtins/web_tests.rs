use super::super::web_html::{html_to_text, inline_text};
use super::super::web_http::{
    AllowedEndpoint, DnsResolver, SEARCH_URL_ENV, fetch_capped_for_endpoint, fetch_with_resolver,
    guard_url, is_blocked_host, is_global_ip, parse_http_url, validate_resolved,
};
use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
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
    let tool = WebFetchTool::for_test_allow_private();
    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/page"),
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
    let tool = WebFetchTool::for_test_allow_private();
    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/redir"),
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
    let tool = WebFetchTool::for_test_allow_private();

    let err = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/image"),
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
            }),
        )
        .await
        .expect_err("oversized body must be refused");
    assert!(format!("{err}").contains("size cap"), "got: {err}");
}

#[tokio::test]
async fn ssrf_denies_loopback_by_default_and_model_arg_cannot_lift_it() {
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

    // The model-controlled escape hatch is gone: even an explicit
    // `allow_private_localhost: true` argument (no longer in the
    // schema) is ignored by the production tool at runtime.
    let err = tool
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/page"),
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect_err("loopback fetch with model-supplied flag must still be denied");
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

    // Only the internal test constructor (never reachable from tool
    // arguments) widens the guard for loopback fixtures.
    let out = WebFetchTool::for_test_allow_private()
        .run(
            &ctx(),
            serde_json::json!({
                "url": format!("{base}/page"),
            }),
        )
        .await
        .expect("loopback fetch via test constructor must succeed");
    assert_eq!(out.content["status"], serde_json::json!(200));
}

#[test]
fn web_tool_schemas_offer_no_ssrf_escape_hatches() {
    // The model-facing schemas must not advertise the widened-guard
    // or endpoint-override knobs at all.
    let fetch_def = WebFetchTool.definition();
    let fetch_props = fetch_def.parameters["properties"]
        .as_object()
        .expect("web.fetch properties");
    assert!(
        !fetch_props.contains_key("allow_private_localhost"),
        "web.fetch schema must not offer allow_private_localhost: {fetch_props:?}"
    );
    let search_def = WebSearchTool.definition();
    let search_props = search_def.parameters["properties"]
        .as_object()
        .expect("web.search properties");
    assert!(
        !search_props.contains_key("allow_private_localhost"),
        "web.search schema must not offer allow_private_localhost: {search_props:?}"
    );
    assert!(
        !search_props.contains_key("endpoint"),
        "web.search schema must not offer an endpoint override: {search_props:?}"
    );
}

#[tokio::test]
async fn search_queries_endpoint_and_caps_results() {
    let base = spawn_fixture_server().await;
    // Internal test constructor pins the loopback endpoint; tool
    // arguments carry neither `endpoint` nor a guard-widening flag.
    let tool = WebSearchTool::for_test_endpoint(base.clone());

    let out = tool
        .run(
            &ctx(),
            serde_json::json!({
                "query": "prime cortex",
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
                "limit": 1,
            }),
        )
        .await
        .expect("search with limit must succeed");
    assert_eq!(out.content["results"].as_array().expect("results").len(), 1);
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point: \
              no concurrent test may touch the env meanwhile"
)]
async fn search_endpoint_argument_is_ignored_and_env_only() {
    let base = spawn_fixture_server().await;
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SEARCH_URL_ENV).ok();
    // SAFETY: guarded by ENV_LOCK so no other test reads the env
    // concurrently; the variable is restored before the lock drops.
    unsafe { std::env::remove_var(SEARCH_URL_ENV) };
    // Production tool: a model-supplied `endpoint` (and guard flag)
    // must not reach the loopback fixture — with no env endpoint the
    // honest outcome is Unsupported, never a fetch to the argument.
    let err = WebSearchTool
        .run(
            &ctx(),
            serde_json::json!({
                "query": "x",
                "endpoint": base,
                "allow_private_localhost": true,
            }),
        )
        .await
        .expect_err("endpoint argument must be ignored (env unset -> Unsupported)");
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SEARCH_URL_ENV, value) };
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(
        format!("{err}").contains(SEARCH_URL_ENV),
        "must name the env var, got: {err}"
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
        "0.0.0.1",
        "0.255.255.255",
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

// ---------------------------------------------------------------------------
// DNS-pinning tests: a fake resolver feeds fixture answers; no public DNS.
// The fixture HTTP server listens on loopback, so `allow_private` is used
// for the happy-path pin test (the pin still goes through the resolver
// seam), while the refusal tests run with the flag off.
// ---------------------------------------------------------------------------

/// Fake [`DnsResolver`]: name -> addresses, ports taken from the query.
struct FakeResolver {
    map: HashMap<String, Vec<IpAddr>>,
}

impl FakeResolver {
    fn new(entries: &[(&str, &[IpAddr])]) -> Self {
        Self {
            map: entries
                .iter()
                .map(|(name, ips)| ((*name).to_owned(), ips.to_vec()))
                .collect(),
        }
    }
}

impl DnsResolver for FakeResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<SocketAddr>>> + Send + 'a>>
    {
        let answer: Result<Vec<SocketAddr>> = match self.map.get(host) {
            Some(ips) => Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()),
            None => Err(PrimeCortexError::Tool(format!(
                "web: DNS lookup for `{host}` failed: fake resolver has no such name"
            ))),
        };
        Box::pin(std::future::ready(answer))
    }
}

/// Fake resolver that answers with the fixture server's real loopback
/// address for one specific name (rebinding simulation).
struct RebindingResolver {
    name: String,
    addr: SocketAddr,
}

impl DnsResolver for RebindingResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<SocketAddr>>> + Send + 'a>>
    {
        let answer = if host == self.name {
            Ok(vec![SocketAddr::new(self.addr.ip(), port)])
        } else {
            Err(PrimeCortexError::Tool(format!(
                "web: DNS lookup for `{host}` failed: fake resolver has no such name"
            )))
        };
        Box::pin(std::future::ready(answer))
    }
}

fn loopback_port(base: &str) -> u16 {
    base.rsplit(':').next().expect("port").parse().expect("u16")
}

#[tokio::test]
async fn rebinding_name_refused_and_flag_allows() {
    let base = spawn_fixture_server().await;
    let port = loopback_port(&base);
    let resolver: Arc<dyn DnsResolver> = Arc::new(RebindingResolver {
        name: "rebind.example.test".to_owned(),
        addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
    });
    let url = format!("http://rebind.example.test:{port}/page");

    // Without the flag: the ephemeral fixture port is refused by the
    // port policy before any DNS/connect (still `PermissionDenied`,
    // just at an earlier, cheaper layer).
    let err = fetch_with_resolver(
        &url,
        Duration::from_secs(5),
        1_048_576,
        5,
        false,
        Arc::clone(&resolver),
    )
    .await
    .expect_err("rebinding to loopback must be refused before connecting");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
    // The DNS layer itself also refuses the loopback answer (covered
    // end-to-end by `mixed_dns_answer_with_one_private_ip_is_refused`
    // and unit-level here), so even on a standard port the pinning
    // check would stop this name.
    let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let dns_err = validate_resolved("rebind.example.test", &[loopback])
        .expect_err("loopback answer must be refused by DNS validation");
    assert!(
        matches!(dns_err, PrimeCortexError::PermissionDenied(_)),
        "got: {dns_err:?}"
    );
    assert!(
        format!("{dns_err}").contains("non-public"),
        "must explain the refusal: {dns_err}"
    );

    // With the flag the same name pins to the fixture server and works.
    let ok = fetch_with_resolver(&url, Duration::from_secs(5), 1_048_576, 5, true, resolver)
        .await
        .expect("allow_private must still pin via the resolver seam and succeed");
    assert_eq!(ok.status, 200);
}

#[tokio::test]
async fn mixed_dns_answer_with_one_private_ip_is_refused() {
    let base = spawn_fixture_server().await;
    let port = loopback_port(&base);
    // One public-looking answer + one private: the private poisons all.
    let resolver: Arc<dyn DnsResolver> = Arc::new(FakeResolver::new(&[(
        "mixed.example.test",
        &[
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        ],
    )]));
    let url = format!("http://mixed.example.test:{port}/page");
    let err = fetch_with_resolver(&url, Duration::from_secs(5), 1_048_576, 5, false, resolver)
        .await
        .expect_err("mixed answer with a loopback address must be refused");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
}

#[test]
fn validate_resolved_rejects_empty_and_private_answers() {
    assert!(validate_resolved("x.example.test", &[]).is_err());
    let public = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 443);
    validate_resolved("x.example.test", &[public]).expect("all-public answer passes");
    let mixed = [
        public,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9)), 443),
    ];
    let err = validate_resolved("x.example.test", &mixed).expect_err("private member refused");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
}

#[tokio::test]
async fn pinned_fetch_uses_fake_resolver_for_public_name() {
    // Happy path through the seam: name -> fixture loopback, flag on
    // (loopback is the fixture), pinning still resolves via the fake.
    let base = spawn_fixture_server().await;
    let port = loopback_port(&base);
    let resolver: Arc<dyn DnsResolver> = Arc::new(FakeResolver::new(&[(
        "fixture.example.test",
        &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
    )]));
    let out = fetch_with_resolver(
        &format!("http://fixture.example.test:{port}/plain"),
        Duration::from_secs(5),
        1_048_576,
        5,
        true,
        resolver,
    )
    .await
    .expect("pinned fetch via fake resolver must succeed");
    assert_eq!(out.body, b"hello plain");
}

#[test]
fn port_policy_refuses_non_standard_ports_without_flag() {
    // Public host, standard ports: fine.
    guard_url(&parse_http_url("https://example.com/").expect("url"), false).expect("443 ok");
    guard_url(&parse_http_url("http://example.com/").expect("url"), false).expect("80 ok");
    // Public host, unusual port: refused without the flag.
    let err = guard_url(
        &parse_http_url("http://example.com:2379/v2/keys/").expect("url"),
        false,
    )
    .expect_err("non-standard port must be refused");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    assert!(format!("{err}").contains("port"), "got: {err}");
    // The flag (local tests) lifts the port policy too.
    guard_url(
        &parse_http_url("http://example.com:2379/v2/keys/").expect("url"),
        true,
    )
    .expect("flag lifts port policy");
}

#[test]
fn allowed_endpoint_matches_exact_host_and_port_only() {
    let endpoint =
        AllowedEndpoint::from_url(&parse_http_url("http://localhost:8080").expect("url"))
            .expect("endpoint");
    assert!(endpoint.allows(&parse_http_url("http://localhost:8080/search?q=x").expect("url")));
    assert!(endpoint.allows(&parse_http_url("http://LOCALHOST.:8080/").expect("url")));
    // Different port, different host spelling that merely resolves
    // the same way, and a look-alike host are all refused.
    assert!(!endpoint.allows(&parse_http_url("http://localhost:9999/").expect("url")));
    assert!(!endpoint.allows(&parse_http_url("http://127.0.0.1:8080/").expect("url")));
    assert!(!endpoint.allows(&parse_http_url("http://localhost.evil.test:8080/").expect("url")));
    assert!(!endpoint.allows(&parse_http_url("https://localhost/").expect("url")));
}

#[tokio::test]
async fn operator_endpoint_fetch_allows_private_port_exactly() {
    let base = spawn_fixture_server().await;
    let url = format!("{base}/plain");
    let allowed = AllowedEndpoint::from_url(&parse_http_url(&url).expect("url")).expect("endpoint");
    // Exact operator endpoint: private host + ephemeral port allowed.
    let ok = fetch_capped_for_endpoint(
        &url,
        Duration::from_secs(5),
        1_048_576,
        5,
        false,
        Some(allowed.clone()),
    )
    .await
    .expect("exact operator endpoint must be fetched");
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body, b"hello plain");
    // Same URL without the allowance: refused by the guard.
    let err = fetch_capped_for_endpoint(&url, Duration::from_secs(5), 1_048_576, 5, false, None)
        .await
        .expect_err("private fixture port must be refused without allowance");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
    // Allowance for a different port does not leak onto this URL.
    let wrong_port = AllowedEndpoint::from_url(
        &parse_http_url(&base.replace(
            &loopback_port(&base).to_string(),
            &(loopback_port(&base) + 1).to_string(),
        ))
        .expect("url"),
    )
    .expect("endpoint");
    let err = fetch_capped_for_endpoint(
        &url,
        Duration::from_secs(5),
        1_048_576,
        5,
        false,
        Some(wrong_port),
    )
    .await
    .expect_err("wrong-port allowance must not apply");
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
async fn production_search_uses_env_endpoint_on_private_port() {
    let base = spawn_fixture_server().await;
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SEARCH_URL_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var(SEARCH_URL_ENV, &base) };
    let out = WebSearchTool
        .run(&ctx(), serde_json::json!({"query": "fixture"}))
        .await
        .expect("env-configured loopback SearXNG endpoint must be reachable");
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SEARCH_URL_ENV, value) };
    } else {
        // SAFETY: still under ENV_LOCK.
        unsafe { std::env::remove_var(SEARCH_URL_ENV) };
    }
    assert!(!out.is_error, "got: {out:?}");
    let results = out.content["results"].as_array().expect("results");
    assert!(!results.is_empty(), "got: {out:?}");
}
