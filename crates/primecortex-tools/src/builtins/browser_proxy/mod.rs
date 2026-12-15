//! In-process filtering forward proxy for Chromium traffic.
//!
//! Chromium is launched with `--proxy-server=http://127.0.0.1:<port>`
//! (see `browser_cdp::chromium_argv`), so every TCP connection the
//! renderer makes — `http`/`https` page and subresource loads,
//! `ws://` upgrades (absolute-URI form) and `wss://`/HTTPS tunnels
//! (`CONNECT` form) — passes through this proxy first. For every
//! request the proxy runs the same SSRF policy as `web_http`
//! (`guard_url` host/port classification), then resolves the hostname
//! through the [`DnsResolver`] seam and refuses the request when
//! *any* resolved address is non-global (`validate_resolved`), and
//! only then connects to a validated IP. Chromium itself never
//! resolves a proxied hostname, so there is no check-vs-connect
//! rebinding window: the address that was validated is the address
//! dialled. TLS is never terminated — for `CONNECT` the proxy sees
//! only the authority and then copies bytes opaquely, so `wss://`
//! and HTTPS stay end-to-end encrypted between Chromium and origin.
//!
//! The CDP Fetch guard (`browser_guard::fetch_verdict`) stays as
//! defence-in-depth for traffic the proxy cannot see (non-proxied
//! schemes such as `data:`/`blob:`, and no-Chromium paths).
//!
//! Honest residuals: the proxy covers Chromium TCP traffic only;
//! QUIC/UDP would bypass a TCP proxy entirely, so proxied launches
//! pass `--disable-quic`. DNS is resolved by this process (system
//! resolver in production) and pinned by dialling validated IPs.
//! Direct-IP public hosts are still allowed by policy (a literal
//! public IP is validated exactly like a resolved one).

use primecortex_types::{PrimeCortexError, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

mod policy;
mod transport;

use crate::builtins::browser_allowlist::{AllowPrivateFetch, PrivateOriginAllowlist};
use crate::builtins::web_http::{DnsResolver, SystemResolver};
use policy::{Decision, decide, resolve_and_validate};
use transport::{connect_validated, forward_head, read_head};

/// Maximum request-head size (request line + headers) the proxy
/// reads before deciding; anything larger is refused with `400`.
const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Maximum concurrent proxy connections (TOOLS-14): beyond this,
/// new connections are shed immediately instead of spawning
/// unbounded per-connection tasks.
const MAX_PROXY_CONNECTIONS: usize = 64;
/// Loopback filtering forward proxy (see module docs). One instance
/// per browser session; construct with [`BrowserProxy::start`].
pub(crate) struct BrowserProxy;

/// Handle owning a started proxy's tasks. Dropping it cancels the
/// accept loop and every established tunnel (session drop aborts
/// the proxy with the session that owns it).
pub(crate) struct ProxyHandle {
    cancel: CancellationToken,
    accept_task: tokio::task::JoinHandle<()>,
}

impl Drop for ProxyHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.accept_task.abort();
    }
}

impl BrowserProxy {
    /// Start a proxy on `127.0.0.1:0` with the system resolver.
    /// `allow_private` is the session's shared SSRF flag
    /// ([`AllowPrivateFetch`]), loaded per decision so flips after
    /// start apply to the next request — the same source of truth
    /// the CDP Fetch reader consults. The exact-origin allowlist
    /// additionally lets listed private origins through (see
    /// `browser_allowlist`).
    pub(crate) fn start(
        allow_private: AllowPrivateFetch,
        allowlist: Arc<PrivateOriginAllowlist>,
    ) -> Result<(SocketAddr, ProxyHandle)> {
        Self::start_with_resolver(allow_private, Arc::new(SystemResolver), allowlist)
    }

    /// Start with an injected resolver (tests map names to fixture
    /// addresses without touching public DNS).
    pub(crate) fn start_with_resolver(
        allow_private: AllowPrivateFetch,
        resolver: Arc<dyn DnsResolver>,
        allowlist: Arc<PrivateOriginAllowlist>,
    ) -> Result<(SocketAddr, ProxyHandle)> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| PrimeCortexError::Tool(format!("browser proxy: bind 127.0.0.1: {e}")))?;
        let addr = listener
            .local_addr()
            .map_err(|e| PrimeCortexError::Tool(format!("browser proxy: local addr: {e}")))?;
        // `from_std` requires a non-blocking socket (a blocking std
        // listener panics when registered with the tokio reactor).
        listener
            .set_nonblocking(true)
            .map_err(|e| PrimeCortexError::Tool(format!("browser proxy: set nonblocking: {e}")))?;
        let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| {
            PrimeCortexError::Tool(format!("browser proxy: register listener: {e}"))
        })?;
        let cancel = CancellationToken::new();
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_PROXY_CONNECTIONS));
        let accept_task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        accepted = listener.accept() => match accepted {
                            Ok((stream, _)) => {
                                let Ok(permit) = permits.clone().try_acquire_owned() else {
                                    continue;
                                };
                                let resolver = Arc::clone(&resolver);
                                let allowlist = Arc::clone(&allowlist);
                                let allow_private = Arc::clone(&allow_private);
                                let conn_cancel = cancel.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_connection(
                                        stream,
                                        allow_private,
                                        resolver,
                                        allowlist,
                                        conn_cancel,
                                    )
                                    .await;
                                });
                            }
                            Err(_) => {
                                // Back off briefly instead of spinning
                                // on a persistent accept error (TOOLS-14).
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                continue;
                            }
                        }
                    }
                }
            }
        });
        Ok((
            addr,
            ProxyHandle {
                cancel,
                accept_task,
            },
        ))
    }
}

/// Write a refusal response and let the caller close.
async fn respond(stream: &mut TcpStream, status: u16) {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Bad Gateway",
    };
    let _ = stream
        .write_all(
            format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await;
}

/// Map a resolve/validate failure to a refusal status.
fn status_for(err: &PrimeCortexError) -> u16 {
    match err {
        PrimeCortexError::PermissionDenied(_) => 403,
        _ => 502,
    }
}

/// Serve one proxy connection: decide, resolve+validate, dial a
/// validated address, then copy bytes both ways. Established
/// tunnels have no idle timeout (WebSockets are long-lived); the
/// proxy handle's cancellation token ends them on session drop.
async fn handle_connection(
    mut client: TcpStream,
    allow_private: AllowPrivateFetch,
    resolver: Arc<dyn DnsResolver>,
    allowlist: Arc<PrivateOriginAllowlist>,
    cancel: CancellationToken,
) {
    let parsed = match read_head(&mut client, &cancel).await {
        Ok(p) => p,
        Err(status) => {
            if !cancel.is_cancelled() {
                respond(&mut client, status).await;
            }
            return;
        }
    };
    let decision = match decide(&parsed.method, &parsed.target, &allow_private, &allowlist) {
        Ok(d) => d,
        Err(status) => {
            respond(&mut client, status).await;
            return;
        }
    };
    let (host, port, scheme) = match &decision {
        Decision::Connect { host, port, scheme }
        | Decision::Forward {
            host, port, scheme, ..
        } => (host.clone(), *port, scheme.clone()),
    };
    let addrs = match resolve_and_validate(
        &host,
        port,
        &scheme,
        &allow_private,
        &allowlist,
        resolver.as_ref(),
    )
    .await
    {
        Ok(a) => a,
        Err(e) => {
            respond(&mut client, status_for(&e)).await;
            return;
        }
    };
    let mut upstream = match connect_validated(&addrs).await {
        Ok(s) => s,
        Err(_) => {
            respond(&mut client, 502).await;
            return;
        }
    };
    match &decision {
        Decision::Connect { .. } => {
            if !parsed.leftover.is_empty() && upstream.write_all(&parsed.leftover).await.is_err() {
                return;
            }
            if client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .is_err()
            {
                return;
            }
        }
        Decision::Forward { origin_form, .. } => {
            let rewritten = forward_head(&parsed.raw_head, origin_form);
            if upstream.write_all(&rewritten).await.is_err() {
                return;
            }
            if !parsed.leftover.is_empty() && upstream.write_all(&parsed.leftover).await.is_err() {
                return;
            }
        }
    }
    tokio::select! {
        _ = cancel.cancelled() => {}
        copied = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {
            let _ = copied;
        }
    }
}

#[cfg(test)]
#[path = "../browser_proxy_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../browser_proxy_integration_tests.rs"]
mod integration_tests;

#[cfg(test)]
#[path = "../browser_proxy_flag_tests.rs"]
mod flag_tests;
