//! Regression test: the filtering proxy consults the session's
//! shared `AllowPrivateFetch` flag live (loaded per decision), so
//! flipping it after proxy start changes the next decision — the
//! same one-source-of-truth rule the CDP Fetch reader follows.
//! Against a start-time bool capture the flip-to-true round trip
//! stays refused (403). Loopback fakes only, no Chromium.
use super::*;
use crate::builtins::browser_allowlist::{PrivateOriginAllowlist, allow_private_fetch_flag};
use crate::builtins::web_http::DnsResolver;
use primecortex_types::Result;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Resolver that knows no names (tests use literal IPs).
struct EmptyResolver;

impl DnsResolver for EmptyResolver {
    fn resolve<'a>(
        &'a self,
        _host: &'a str,
        _port: u16,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Vec<SocketAddr>>> + Send + 'a>> {
        Box::pin(async move { Ok(Vec::new()) })
    }
}

/// One-shot loopback HTTP origin: answers the first forwarded
/// request with `200 ok`, then drains until EOF.
async fn http_origin_once() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("origin bind");
    let addr = listener.local_addr().expect("origin addr");
    tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await;
        let mut sink = [0u8; 1024];
        loop {
            match stream.read(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    addr
}

/// Send one absolute-URI GET through the proxy; return the
/// response head (status line included).
async fn get_via_proxy(proxy_addr: SocketAddr, target: &str) -> String {
    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    let host = target
        .split("://")
        .nth(1)
        .map(|rest| rest.split('/').next().unwrap_or(rest))
        .unwrap_or("");
    client
        .write_all(format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await
        .expect("send GET");
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            match client.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await;
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn proxy_consults_shared_flag_live_flip_after_start() {
    let origin_addr = http_origin_once().await;
    let target = format!("http://{origin_addr}/path");
    let flag = allow_private_fetch_flag(false);
    let (proxy_addr, _handle) = BrowserProxy::start_with_resolver(
        Arc::clone(&flag),
        Arc::new(EmptyResolver),
        Arc::new(PrivateOriginAllowlist::default()),
    )
    .expect("proxy starts");

    // Production default at start: loopback refused by the proxy.
    let head = get_via_proxy(proxy_addr, &target).await;
    assert!(
        head.starts_with("HTTP/1.1 403"),
        "flag false refuses: {head:?}"
    );

    // Flip AFTER start — the step a by-value capture ignored.
    flag.store(true, Ordering::Release);
    let head = get_via_proxy(proxy_addr, &target).await;
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "flag true after start forwards: {head:?}"
    );

    // Flip back: refused again.
    flag.store(false, Ordering::Release);
    let head = get_via_proxy(proxy_addr, &target).await;
    assert!(
        head.starts_with("HTTP/1.1 403"),
        "flag false again refuses: {head:?}"
    );
}
