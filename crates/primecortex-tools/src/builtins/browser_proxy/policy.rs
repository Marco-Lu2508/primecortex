//! Proxy policy core: request-form decisions and DNS
//! resolve+validate (no sockets dialled here until validated).
use crate::builtins::web_http::{
    DnsResolver, guard_url, is_global_ip, parse_http_url, validate_resolved,
};
use primecortex_types::{PrimeCortexError, Result};
use std::net::{IpAddr, SocketAddr};

/// What the proxy decided to do with one request head.
#[derive(Debug, PartialEq)]
pub(super) enum Decision {
    /// `CONNECT authority`: reply 200 after dialling, then tunnel.
    Connect { host: String, port: u16 },
    /// Absolute-URI forward: rewrite to origin-form, then tunnel.
    Forward {
        host: String,
        port: u16,
        origin_form: String,
    },
}

/// Parse an `authority` (`host:port`, brackets on IPv6 literals).
/// `None` on any malformed shape (missing port, empty host, junk).
fn parse_authority(authority: &str) -> Option<(String, u16)> {
    if authority.is_empty() || authority.contains('@') || authority.contains('/') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        let port: u16 = port.parse().ok()?;
        if host.is_empty() {
            return None;
        }
        return Some((format!("[{host}]"), port));
    }
    let (host, port) = authority.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    if host.is_empty() || host.contains(':') {
        return None;
    }
    Some((host.to_owned(), port))
}

/// Syntactic policy for one request (no DNS, no sockets). Returns
/// the decision, or the HTTP status to refuse with: `400` for a
/// malformed/unsupported request form, `403` for a policy refusal
/// (blocked host or non-standard port under `allow_private=false`).
pub(super) fn decide(
    method: &str,
    target: &str,
    allow_private: bool,
) -> std::result::Result<Decision, u16> {
    if method == "CONNECT" {
        let (host, port) = parse_authority(target).ok_or(400u16)?;
        // Reuse the web_http guard verbatim: synthetic URL on the
        // scheme whose default port matches the authority port, so
        // :80/:443 pass the port policy and every other port is
        // refused (unless allow_private lifts the guard entirely).
        let scheme = if port == 443 { "https" } else { "http" };
        let url = reqwest::Url::parse(&format!("{scheme}://{target}")).map_err(|_| 400u16)?;
        guard_url(&url, allow_private).map_err(|_| 403u16)?;
        return Ok(Decision::Connect { host, port });
    }
    // Absolute-URI form only: origin-form / asterisk-form without
    // CONNECT is unsupported by a forward proxy.
    let (scheme, rest) = target.split_once("://").ok_or(400u16)?;
    // Scheme table: ws follows the http policy, wss the https one.
    let mapped_scheme = match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" => "http",
        "https" | "wss" => "https",
        _ => return Err(400),
    };
    let url = parse_http_url(&format!("{mapped_scheme}://{rest}")).map_err(|_| 400u16)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(400);
    }
    guard_url(&url, allow_private).map_err(|_| 403u16)?;
    let host = url.host_str().ok_or(400u16)?.to_owned();
    let port = url.port_or_known_default().ok_or(400u16)?;
    let path = if url.path().is_empty() {
        "/"
    } else {
        url.path()
    };
    let origin_form = match url.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_owned(),
    };
    Ok(Decision::Forward {
        host,
        port,
        origin_form,
    })
}

/// Resolve `host` and validate the answer before any dialling:
/// every address must be global unless `allow_private` (one private
/// address poisons the whole answer — the DNS-rebinding defence,
/// exactly `web_http`'s rule). Literal IPs skip the resolver call.
pub(super) async fn resolve_and_validate(
    host: &str,
    port: u16,
    allow_private: bool,
    resolver: &dyn DnsResolver,
) -> Result<Vec<SocketAddr>> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if !allow_private && !is_global_ip(ip) {
            return Err(PrimeCortexError::PermissionDenied(format!(
                "browser proxy: refusing non-public literal host `{host}`"
            )));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs = resolver.resolve(bare, port).await?;
    if addrs.is_empty() {
        return Err(PrimeCortexError::Tool(format!(
            "browser proxy: DNS lookup for `{host}` returned no addresses"
        )));
    }
    if !allow_private {
        validate_resolved(bare, &addrs)?;
    }
    Ok(addrs)
}
