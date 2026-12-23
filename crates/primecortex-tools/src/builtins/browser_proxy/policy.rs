//! Proxy policy core: request-form decisions and DNS
//! resolve+validate (no sockets dialled here until validated).
use crate::builtins::browser_allowlist::{AllowPrivateFetch, PrivateOriginAllowlist};
use crate::builtins::web_http::{
    DnsResolver, guard_url_with_allowlist, is_global_ip, parse_http_url, validate_resolved,
};
use primecortex_types::{PrimeCortexError, Result};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;

/// What the proxy decided to do with one request head.
#[derive(Debug, PartialEq)]
pub(super) enum Decision {
    /// `CONNECT authority`: reply 200 after dialling, then tunnel.
    /// `scheme` is the mapped http(s) scheme the authority was
    /// guarded under (kept for the resolve step's origin match).
    Connect {
        host: String,
        port: u16,
        scheme: String,
    },
    /// Absolute-URI forward: rewrite to origin-form, then tunnel.
    Forward {
        host: String,
        port: u16,
        origin_form: String,
        scheme: String,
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
/// (blocked host or non-standard port under `allow_private=false`
/// without an exact-origin allowlist match).
pub(super) fn decide(
    method: &str,
    target: &str,
    allow_private: &AllowPrivateFetch,
    allowlist: &PrivateOriginAllowlist,
) -> std::result::Result<Decision, u16> {
    // Live shared flag, loaded for this decision: flipping the
    // session flag after proxy start applies to the next request.
    let allow_private = allow_private.load(Ordering::Acquire);
    if method == "CONNECT" {
        let (host, port) = parse_authority(target).ok_or(400u16)?;
        // Reuse the web_http guard verbatim: synthetic URL on the
        // scheme whose default port matches the authority port, so
        // :80/:443 pass the port policy and every other port is
        // refused (unless allow_private lifts the guard entirely,
        // or the exact origin is allowlisted for this session).
        // CONNECT carries no scheme (TOOLS-13): an allowlisted
        // `https://host:8443` origin must match even though the
        // port-inferred scheme is http, so consult the allowlist
        // under both schemes and keep the matching one.
        let mut scheme = if port == 443 { "https" } else { "http" };
        for candidate in ["https", "http"] {
            if let Ok(u) = reqwest::Url::parse(&format!("{candidate}://{target}"))
                && allowlist.allows_url(&u)
            {
                scheme = candidate;
                break;
            }
        }
        let url = reqwest::Url::parse(&format!("{scheme}://{target}")).map_err(|_| 400u16)?;
        guard_url_with_allowlist(&url, allow_private, allowlist).map_err(|_| 403u16)?;
        return Ok(Decision::Connect {
            host,
            port,
            scheme: scheme.to_owned(),
        });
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
    guard_url_with_allowlist(&url, allow_private, allowlist).map_err(|_| 403u16)?;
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
        scheme: mapped_scheme.to_owned(),
    })
}

/// Resolve `host` and validate the answer before any dialling:
/// every address must be global unless `allow_private` (one private
/// address poisons the whole answer — the DNS-rebinding defence,
/// exactly `web_http`'s rule). An exact-origin allowlist match
/// instead validates against the entry kind: a literal-IP entry
/// dials only that literal (this branch is that literal by
/// construction), and a `localhost` entry requires *every*
/// resolved address to be loopback. Literal IPs skip the resolver
/// call.
pub(super) async fn resolve_and_validate(
    host: &str,
    port: u16,
    scheme: &str,
    allow_private: &AllowPrivateFetch,
    allowlist: &PrivateOriginAllowlist,
    resolver: &dyn DnsResolver,
) -> Result<Vec<SocketAddr>> {
    // Live shared flag, loaded for this decision (see `decide`).
    let allow_private = allow_private.load(Ordering::Acquire);
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if !allow_private && !is_global_ip(ip) && !allowlist.allows_host_port(scheme, host, port) {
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
    if allow_private {
        return Ok(addrs);
    }
    if allowlist.lists(scheme, bare, port) {
        // `localhost` entry: the name may only ever dial loopback
        // addresses, whatever the resolver answers.
        for addr in &addrs {
            let ip = match addr.ip() {
                IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                    Some(v4) => IpAddr::V4(v4),
                    None => IpAddr::V6(v6),
                },
                v4 => v4,
            };
            if !ip.is_loopback() {
                return Err(PrimeCortexError::PermissionDenied(format!(
                    "browser proxy: allowlisted host `{host}` resolved to non-loopback \
                     address {} (refusing)",
                    addr.ip()
                )));
            }
        }
        return Ok(addrs);
    }
    if !allowlist.may_resolve_private(bare) {
        validate_resolved(bare, &addrs)?;
    }
    Ok(addrs)
}
