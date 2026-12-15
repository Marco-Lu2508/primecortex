use super::transport::rewrite_request_line;
use super::*;
use crate::builtins::browser_allowlist::{
    AllowPrivateFetch, PrivateOriginAllowlist, allow_private_fetch_flag,
};
use crate::builtins::web_http::DnsResolver;
use primecortex_types::PrimeCortexError;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::pin::Pin;

/// Fake resolver: static host -> IPs map, requested port applied.
struct FakeResolver {
    map: HashMap<String, Vec<IpAddr>>,
}

impl FakeResolver {
    fn new(pairs: &[(&str, &[IpAddr])]) -> Self {
        Self {
            map: pairs
                .iter()
                .map(|(h, ips)| ((*h).to_owned(), (*ips).to_vec()))
                .collect(),
        }
    }
}

impl DnsResolver for FakeResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Vec<SocketAddr>>> + Send + 'a>> {
        let ips = self.map.get(host).cloned().unwrap_or_default();
        Box::pin(async move { Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()) })
    }
}

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
}

fn empty_allowlist() -> PrivateOriginAllowlist {
    PrivateOriginAllowlist::default()
}

fn no_flag() -> AllowPrivateFetch {
    allow_private_fetch_flag(false)
}

fn yes_flag() -> AllowPrivateFetch {
    allow_private_fetch_flag(true)
}

#[test]
fn connect_decision_allows_public_80_and_443() {
    assert_eq!(
        decide("CONNECT", "example.com:443", &no_flag(), &empty_allowlist()),
        Ok(Decision::Connect {
            host: "example.com".to_owned(),
            port: 443,
            scheme: "https".to_owned(),
        })
    );
    assert_eq!(
        decide("CONNECT", "example.com:80", &no_flag(), &empty_allowlist()),
        Ok(Decision::Connect {
            host: "example.com".to_owned(),
            port: 80,
            scheme: "http".to_owned(),
        })
    );
}

#[test]
fn connect_decision_blocks_metadata_and_loopback_literals() {
    // Cloud metadata endpoint (link-local) and loopback literals are
    // refused by the guard before any DNS or dialling happens.
    assert_eq!(
        decide(
            "CONNECT",
            "169.254.169.254:80",
            &no_flag(),
            &empty_allowlist()
        ),
        Err(403)
    );
    assert_eq!(
        decide("CONNECT", "127.0.0.1:443", &no_flag(), &empty_allowlist()),
        Err(403)
    );
    assert_eq!(
        decide("CONNECT", "127.0.0.1:18080", &no_flag(), &empty_allowlist()),
        Err(403)
    );
}

#[test]
fn connect_decision_blocks_nonstandard_ports() {
    assert_eq!(
        decide(
            "CONNECT",
            "example.com:8443",
            &no_flag(),
            &empty_allowlist()
        ),
        Err(403)
    );
    assert_eq!(
        decide("CONNECT", "example.com:22", &no_flag(), &empty_allowlist()),
        Err(403)
    );
    assert_eq!(
        decide("CONNECT", "example.com:0", &no_flag(), &empty_allowlist()),
        Err(403)
    );
}

#[test]
fn connect_decision_allow_private_allows_loopback_fixture() {
    assert_eq!(
        decide(
            "CONNECT",
            "127.0.0.1:18080",
            &yes_flag(),
            &empty_allowlist()
        ),
        Ok(Decision::Connect {
            host: "127.0.0.1".to_owned(),
            port: 18080,
            scheme: "http".to_owned(),
        })
    );
}

#[test]
fn connect_decision_allowlist_allows_exact_origin_only() {
    let list = PrivateOriginAllowlist::from_origin("http://127.0.0.1:18080")
        .expect("loopback origin parses");
    assert_eq!(
        decide("CONNECT", "127.0.0.1:18080", &no_flag(), &list),
        Ok(Decision::Connect {
            host: "127.0.0.1".to_owned(),
            port: 18080,
            scheme: "http".to_owned(),
        })
    );
    // Other port, and the localhost spelling of the same service:
    // both stay refused — the match is exact.
    assert_eq!(
        decide("CONNECT", "127.0.0.1:18081", &no_flag(), &list),
        Err(403)
    );
    assert_eq!(
        decide("GET", "http://localhost:18080/x", &no_flag(), &list),
        Err(403)
    );
}

#[test]
fn absolute_decision_maps_ws_and_wss_onto_http_policies() {
    assert_eq!(
        decide(
            "GET",
            "ws://example.com/chat",
            &no_flag(),
            &empty_allowlist()
        ),
        Ok(Decision::Forward {
            host: "example.com".to_owned(),
            port: 80,
            origin_form: "/chat".to_owned(),
            scheme: "http".to_owned(),
        })
    );
    assert_eq!(
        decide(
            "GET",
            "wss://example.com/chat",
            &no_flag(),
            &empty_allowlist()
        ),
        Ok(Decision::Forward {
            host: "example.com".to_owned(),
            port: 443,
            origin_form: "/chat".to_owned(),
            scheme: "https".to_owned(),
        })
    );
    assert_eq!(
        decide(
            "GET",
            "http://example.com/a?b=1",
            &no_flag(),
            &empty_allowlist()
        ),
        Ok(Decision::Forward {
            host: "example.com".to_owned(),
            port: 80,
            origin_form: "/a?b=1".to_owned(),
            scheme: "http".to_owned(),
        })
    );
}

#[test]
fn absolute_decision_rejects_origin_form_and_private_literals() {
    // Origin-form without CONNECT is not a forward-proxy request.
    assert_eq!(
        decide("GET", "/path", &no_flag(), &empty_allowlist()),
        Err(400)
    );
    // Private/loopback absolute targets are policy refusals.
    assert_eq!(
        decide(
            "GET",
            "http://127.0.0.1:8080/x",
            &no_flag(),
            &empty_allowlist()
        ),
        Err(403)
    );
    assert_eq!(
        decide("GET", "http://10.0.0.5/x", &no_flag(), &empty_allowlist()),
        Err(403)
    );
}

#[tokio::test]
async fn hostname_resolving_to_private_ip_is_blocked() {
    // The rebinding case URL-level checks cannot see: a public
    // looking name whose DNS answer is loopback. The syntactic
    // decision passes; resolve+validate must refuse it whole.
    let fake = FakeResolver::new(&[("rebind.example", &[loopback()][..])]);
    assert!(
        decide(
            "CONNECT",
            "rebind.example:443",
            &no_flag(),
            &empty_allowlist()
        )
        .is_ok()
    );
    let err = resolve_and_validate(
        "rebind.example",
        443,
        "https",
        &no_flag(),
        &empty_allowlist(),
        &fake,
    )
    .await
    .expect_err("loopback answer must be refused");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn mixed_public_and_private_answer_is_blocked_whole() {
    let fake = FakeResolver::new(&[(
        "mixed.example",
        &[IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), loopback()][..],
    )]);
    let err = resolve_and_validate(
        "mixed.example",
        443,
        "https",
        &no_flag(),
        &empty_allowlist(),
        &fake,
    )
    .await
    .expect_err("one private address poisons the whole answer");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
}

#[tokio::test]
async fn public_hostname_resolves_and_allow_private_skips_validation() {
    let public =
        FakeResolver::new(&[("example.com", &[IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))][..])]);
    let addrs = resolve_and_validate(
        "example.com",
        443,
        "https",
        &no_flag(),
        &empty_allowlist(),
        &public,
    )
    .await
    .expect("public answer passes");
    assert_eq!(
        addrs,
        vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 443)]
    );

    let private = FakeResolver::new(&[("rebind.example", &[loopback()][..])]);
    let addrs = resolve_and_validate(
        "rebind.example",
        443,
        "https",
        &yes_flag(),
        &empty_allowlist(),
        &private,
    )
    .await
    .expect("allow_private seam skips validation");
    assert_eq!(addrs, vec![SocketAddr::new(loopback(), 443)]);
}

#[tokio::test]
async fn allowlisted_localhost_requires_loopback_answers() {
    let list = PrivateOriginAllowlist::from_origin("http://localhost:3000")
        .expect("localhost origin parses");
    let ok = FakeResolver::new(&[("localhost", &[loopback()][..])]);
    let addrs = resolve_and_validate("localhost", 3000, "http", &no_flag(), &list, &ok)
        .await
        .expect("loopback answer passes for a localhost entry");
    assert_eq!(addrs, vec![SocketAddr::new(loopback(), 3000)]);

    let sneaky = FakeResolver::new(&[("localhost", &[IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))][..])]);
    let err = resolve_and_validate("localhost", 3000, "http", &no_flag(), &list, &sneaky)
        .await
        .expect_err("non-loopback answer must be refused even when allowlisted");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
}

#[test]
fn rewrite_request_line_replaces_only_the_target() {
    let raw = b"GET http://example.com/a?b=1 HTTP/1.1\r\nHost: example.com\r\nX-Test: yes\r\n\r\n";
    let out = rewrite_request_line(raw, "/a?b=1");
    let text = String::from_utf8(out).expect("utf8");
    assert!(text.starts_with("GET /a?b=1 HTTP/1.1\r\n"), "got: {text:?}");
    assert!(text.contains("Host: example.com\r\n"));
    assert!(text.contains("X-Test: yes\r\n"));
    assert!(text.ends_with("\r\n\r\n"));
    assert!(!text.contains("http://example.com/a?b=1 HTTP"));
}

#[test]
fn forward_head_forces_one_request_per_upstream_connection() {
    let raw = b"GET http://example.com/a HTTP/1.1\r\nHost: example.com\r\nProxy-Connection: keep-alive\r\nconnection: keep-alive\r\nKeep-Alive: timeout=5\r\nX-Test: yes\r\n\r\n";
    let out = forward_head(raw, "/a");
    let text = String::from_utf8(out).expect("utf8");
    assert!(text.starts_with("GET /a HTTP/1.1\r\n"), "got: {text:?}");
    assert!(text.contains("Host: example.com\r\n"), "got: {text:?}");
    assert!(text.contains("X-Test: yes\r\n"), "got: {text:?}");
    let lower = text.to_ascii_lowercase();
    assert!(!lower.contains("proxy-connection"), "got: {text:?}");
    assert!(!lower.contains("keep-alive"), "got: {text:?}");
    assert_eq!(lower.matches("connection:").count(), 1, "got: {text:?}");
    assert!(text.ends_with("Connection: close\r\n\r\n"), "got: {text:?}");
}

#[test]
fn forward_head_preserves_websocket_upgrade() {
    let raw = b"GET ws://example.com/socket HTTP/1.1\r\nHost: example.com\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: abc\r\nSec-WebSocket-Version: 13\r\n\r\n";
    let out = forward_head(raw, "/socket");
    let text = String::from_utf8(out).expect("utf8");
    assert!(
        text.starts_with("GET /socket HTTP/1.1\r\n"),
        "got: {text:?}"
    );
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("upgrade: websocket"), "got: {text:?}");
    assert!(lower.contains("connection: upgrade"), "got: {text:?}");
    assert!(!lower.contains("connection: close"), "got: {text:?}");
}

#[test]
fn connect_decision_matches_https_allowlist_on_nonstandard_port() {
    let allowlist =
        PrivateOriginAllowlist::from_origin("https://localhost:8443").expect("allowlist");
    assert_eq!(
        decide("CONNECT", "localhost:8443", &no_flag(), &allowlist),
        Ok(Decision::Connect {
            host: "localhost".to_owned(),
            port: 8443,
            scheme: "https".to_owned(),
        })
    );
    let http_allowlist =
        PrivateOriginAllowlist::from_origin("http://localhost:8443").expect("allowlist");
    assert_eq!(
        decide("CONNECT", "localhost:8443", &no_flag(), &http_allowlist),
        Ok(Decision::Connect {
            host: "localhost".to_owned(),
            port: 8443,
            scheme: "http".to_owned(),
        })
    );
}

#[tokio::test]
async fn read_head_aborts_promptly_on_cancel() {
    use super::transport::read_head;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_util::sync::CancellationToken;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            // Hold the peer open without sending a head.
            let _ = tokio::time::sleep(Duration::from_secs(30)).await;
            drop(stream);
        }
    });
    let mut stream = TcpStream::connect(addr).await.expect("connect");
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), read_head(&mut stream, &cancel))
        .await
        .expect("cancelled read_head must return promptly, not hang");
    assert_eq!(result.err(), Some(400));
}
