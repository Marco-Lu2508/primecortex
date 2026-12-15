use super::*;
use crate::builtins::browser_allowlist::{PrivateOriginAllowlist, allow_private_fetch_flag};
use crate::builtins::web_http::DnsResolver;
use primecortex_types::Result;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Resolver that knows no names (integration tests use literal IPs).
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

/// Loopback echo origin for CONNECT tunnel tests.
async fn echo_origin() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("echo bind");
    let addr = listener.local_addr().expect("echo addr");
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if stream.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    (addr, task)
}

/// Loopback HTTP origin that records the request head it received.
async fn http_capture_origin() -> (SocketAddr, Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("http capture bind");
    let addr = listener.local_addr().expect("http capture addr");
    let captured = Arc::new(Mutex::new(String::new()));
    let task = tokio::spawn({
        let captured = Arc::clone(&captured);
        async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            if let Ok(mut slot) = captured.lock() {
                *slot = String::from_utf8_lossy(&buf).into_owned();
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
        }
    });
    (addr, captured, task)
}

/// Read until CRLFCRLF (or EOF/timeout); returns what arrived.
async fn read_until_head_end(stream: &mut TcpStream) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// Read until `needle` appears (or EOF/timeout).
async fn read_until_contains(stream: &mut TcpStream, needle: &str) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 1024];
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if String::from_utf8_lossy(&buf).contains(needle) {
                break;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await;
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn connect_tunnel_echoes_bytes_with_allow_private() {
    let (origin_addr, _origin_task) = echo_origin().await;
    let (proxy_addr, _handle) = BrowserProxy::start_with_resolver(
        allow_private_fetch_flag(true),
        Arc::new(EmptyResolver),
        Arc::new(PrivateOriginAllowlist::default()),
    )
    .expect("proxy starts");
    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    client
        .write_all(
            format!("CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n").as_bytes(),
        )
        .await
        .expect("send CONNECT");
    let head = read_until_head_end(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 200"), "head: {head:?}");
    client
        .write_all(b"ping-123")
        .await
        .expect("send tunnel bytes");
    let mut echoed = [0u8; 8];
    tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
        .await
        .expect("echo arrives in time")
        .expect("echo read");
    assert_eq!(&echoed, b"ping-123");
}

#[tokio::test]
async fn connect_refused_without_allow_private() {
    let (origin_addr, _origin_task) = echo_origin().await;
    let (proxy_addr, _handle) = BrowserProxy::start_with_resolver(
        allow_private_fetch_flag(false),
        Arc::new(EmptyResolver),
        Arc::new(PrivateOriginAllowlist::default()),
    )
    .expect("proxy starts");
    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    client
        .write_all(
            format!("CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n").as_bytes(),
        )
        .await
        .expect("send CONNECT");
    let head = read_until_head_end(&mut client).await;
    assert!(head.starts_with("HTTP/1.1 403"), "head: {head:?}");
}

#[tokio::test]
async fn absolute_uri_get_forwarded_with_host_preserved() {
    let (origin_addr, captured, _origin_task) = http_capture_origin().await;
    let (proxy_addr, _handle) = BrowserProxy::start_with_resolver(
        allow_private_fetch_flag(true),
        Arc::new(EmptyResolver),
        Arc::new(PrivateOriginAllowlist::default()),
    )
    .expect("proxy starts");
    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    client
        .write_all(
            format!(
                "GET http://{origin_addr}/path?q=1 HTTP/1.1\r\nHost: {origin_addr}\r\nProxy-Connection: keep-alive\r\nX-Test: yes\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .expect("send absolute GET");
    let response = read_until_contains(&mut client, "ok").await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "response: {response:?}"
    );
    assert!(response.ends_with("ok"), "response: {response:?}");
    let seen = captured.lock().expect("captured lock").clone();
    assert!(
        seen.starts_with("GET /path?q=1 HTTP/1.1\r\n"),
        "origin-form expected, got: {seen:?}"
    );
    assert!(
        seen.contains(&format!("Host: {origin_addr}\r\n")),
        "Host preserved, got: {seen:?}"
    );
    assert!(
        seen.contains("X-Test: yes\r\n"),
        "headers preserved: {seen:?}"
    );
    // One request per upstream connection: a keep-alive client must not
    // be able to send a second (unchecked) request down this tunnel.
    assert!(
        seen.contains("Connection: close\r\n"),
        "upstream must be told to close: {seen:?}"
    );
    assert!(
        !seen.to_ascii_lowercase().contains("proxy-connection"),
        "hop-by-hop header leaked upstream: {seen:?}"
    );
}

/// Item 6: with `allow_private = false`, the exact allowlisted
/// loopback origin is forwarded, and the same host on any other
/// port is refused 403 at the proxy.
#[tokio::test]
async fn proxy_honours_exact_origin_allowlist() {
    let (origin_addr, _captured, _origin_task) = http_capture_origin().await;
    let allowlist = Arc::new(
        PrivateOriginAllowlist::from_origin(&format!("http://{origin_addr}"))
            .expect("origin allowlist parses"),
    );
    let (proxy_addr, _handle) = BrowserProxy::start_with_resolver(
        allow_private_fetch_flag(false),
        Arc::new(EmptyResolver),
        allowlist,
    )
    .expect("proxy starts");

    // Wrong port first: refused before any dialling (no listener
    // needed there), so the capture origin still serves below.
    let mut refused = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    refused
        .write_all(
            format!(
                "GET http://127.0.0.1:{}/path HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                origin_addr.port() + 1
            )
            .as_bytes(),
        )
        .await
        .expect("send wrong-port GET");
    let head = read_until_head_end(&mut refused).await;
    assert!(
        head.starts_with("HTTP/1.1 403"),
        "wrong port refused: {head:?}"
    );

    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    client
        .write_all(
            format!("GET http://{origin_addr}/path HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("send allowlisted GET");
    let response = read_until_contains(&mut client, "ok").await;
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "allowlisted origin forwarded: {response:?}"
    );
}
