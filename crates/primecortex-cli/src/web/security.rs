//! Web-server security middleware shared by every route: Host
//! allowlist, same-origin enforcement on mutations, security
//! response headers, request timeouts, per-IP rate limiting, the
//! single-use WebSocket ticket store, the privileged-action audit
//! log, and provider `base_url` validation.
use super::*;
use std::net::IpAddr;
use std::time::Duration;

/// Default bind host for `primecortex web` (loopback containment).
#[must_use]
pub fn web_default_bind() -> &'static str {
    "127.0.0.1"
}

/// Validate a `--host` value: must be a bare IP literal (no DNS name,
/// which could resolve off-loopback unpredictably at bind time).
pub fn web_validate_bind(host: &str) -> Result<IpAddr, String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err("empty --host value".to_owned());
    }
    trimmed
        .parse::<IpAddr>()
        .map_err(|e| format!("invalid --host `{host}` (expected an IP literal): {e}"))
}

/// Hostname part of an `authority` (`host:port` or `[v6]:port`), lowercased.
#[must_use]
pub fn host_of_authority(authority: &str) -> String {
    let a = authority.trim();
    if let Some(rest) = a.strip_prefix('[') {
        return rest
            .split(']')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
    }
    a.split(':').next().unwrap_or_default().to_ascii_lowercase()
}

/// Port part of an `authority` (`host:port` or `[v6]:port`).
#[must_use]
pub fn port_of_authority(authority: &str) -> Option<u16> {
    let a = authority.trim();
    let port = if let Some(rest) = a.strip_prefix('[') {
        let end = rest.find(']')?;
        // SAFETY-UTF8: `end + 1` crosses the ASCII `]` found by `find`.
        #[allow(clippy::string_slice)]
        let after = &rest[end + 1..];
        after.strip_prefix(':')?
    } else {
        a.split_once(':')?.1
    };
    port.parse::<u16>().ok()
}

/// Authority part of an `http(s)://` origin string.
#[must_use]
pub fn origin_authority(origin: &str) -> Option<&str> {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    let authority = rest.split('/').next().unwrap_or_default();
    (!authority.is_empty()).then_some(authority)
}

/// True when `origin` names exactly the request `Host` authority:
/// same host (case-insensitive) and same effective port (an absent
/// port means the scheme default). This is the same-origin rule —
/// any other local port is cross-origin (WEB-7).
#[must_use]
pub fn origin_matches_host(origin: &str, host_authority: &str) -> bool {
    let default_port = if origin.starts_with("https://") {
        443
    } else if origin.starts_with("http://") {
        80
    } else {
        return false;
    };
    let Some(authority) = origin_authority(origin) else {
        return false;
    };
    let host_authority = host_authority.trim();
    if host_authority.is_empty() {
        return false;
    }
    if host_of_authority(authority) != host_of_authority(host_authority) {
        return false;
    }
    let origin_port = port_of_authority(authority).unwrap_or(default_port);
    let host_port = port_of_authority(host_authority).unwrap_or(default_port);
    origin_port == host_port
}

/// Allowed `Host` values: loopback names, the bind address, the
/// host of `PRIMECORTEX_PUBLIC_URL` (when set — compose topologies
/// reach containers by service name), and
/// `PRIMECORTEX_WEB_ALLOWED_HOSTS` (comma-separated, may carry ports).
#[must_use]
pub fn allowed_hosts(state: &WebState) -> Vec<String> {
    let mut out: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
    let push_unique = |out: &mut Vec<String>, h: String| {
        if !h.is_empty() && !out.contains(&h) {
            out.push(h);
        }
    };
    if let Some(addr) = state.bind_addr {
        push_unique(&mut out, addr.ip().to_string().to_ascii_lowercase());
    }
    if let Ok(raw) = std::env::var("PRIMECORTEX_PUBLIC_URL") {
        let authority = raw
            .trim()
            .strip_prefix("https://")
            .or_else(|| raw.trim().strip_prefix("http://"))
            .unwrap_or(raw.trim())
            .split('/')
            .next()
            .unwrap_or_default();
        push_unique(&mut out, host_of_authority(authority));
    }
    if let Ok(raw) = std::env::var("PRIMECORTEX_WEB_ALLOWED_HOSTS") {
        for part in raw.split(',') {
            push_unique(&mut out, host_of_authority(part));
        }
    }
    out
}

/// Host-header allowlist middleware: forged/foreign `Host` (DNS
/// rebinding shape) is refused with 421 for every route.
pub(crate) async fn host_check(
    State(state): State<Arc<WebState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let host_hdr = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
    let Some(host_hdr) = host_hdr.map(str::trim).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::MISDIRECTED_REQUEST,
            Json(serde_json::json!({"error": "missing Host header"})),
        )
            .into_response();
    };
    let host = host_of_authority(host_hdr);
    if !allowed_hosts(&state).contains(&host) {
        return (
            StatusCode::MISDIRECTED_REQUEST,
            Json(serde_json::json!({
                "error": format!(
                    "Host `{host}` is not in the allowed-hosts list; allow it via PRIMECORTEX_WEB_ALLOWED_HOSTS (comma-separated) or set PRIMECORTEX_PUBLIC_URL to its public URL"
                ),
                "host": host,
                "env": "PRIMECORTEX_WEB_ALLOWED_HOSTS",
            })),
        )
            .into_response();
    }
    next.run(req).await
}

fn is_mutating(method: &axum::http::Method) -> bool {
    matches!(
        *method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    )
}

/// Same-origin enforcement for mutating requests: a browser `Origin`
/// header, when present, must match the request `Host` authority
/// exactly (host AND effective port — WEB-7) and name an allowed
/// host; `Sec-Fetch-Site`
/// must be same-origin; cookie-bearing requests without either
/// header are refused. Webhook calls (HMAC-authenticated, not
/// cookie-ambient) are exempt. Bearer-only non-browser clients
/// without cookies pass through to the auth gate.
pub(crate) async fn origin_check(
    State(state): State<Arc<WebState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path().to_owned();
    if is_mutating(req.method()) && !path.starts_with("/api/webhooks/") {
        let headers = req.headers();
        let allowed = allowed_hosts(&state);
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        let forbidden = |msg: &str| {
            (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"error": format!("cross-origin request refused: {msg}")})),
            )
                .into_response()
        };
        if let Some(origin) = origin {
            let host_hdr = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let authority_ok = origin_authority(origin)
                .is_some_and(|authority| allowed.contains(&host_of_authority(authority)));
            let matches_host = host_hdr.is_some_and(|host| origin_matches_host(origin, host));
            if !authority_ok || !matches_host {
                return forbidden("Origin does not match Host");
            }
        } else if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if !matches!(site.trim(), "same-origin" | "none") {
                return forbidden("Sec-Fetch-Site is not same-origin");
            }
        } else if headers.contains_key(header::COOKIE)
            && state.auth.user_from_cookie_header(headers).await.is_some()
        {
            return forbidden(
                "mutating request with an ambient cookie needs Origin/Sec-Fetch-Site",
            );
        }
    }
    next.run(req).await
}

/// Global CSP for the web shell/API: no `'unsafe-inline'` scripts
/// (the shell ships only external modules), no Google Fonts
/// origins (fonts are self-hosted under `/ui/fonts/`). Canvas
/// artifacts are NOT served under this policy — see
/// [`ARTIFACT_CSP`] on their own route.
#[must_use]
pub fn global_csp(host_authority: &str) -> String {
    format!(
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; style-src-elem 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' ws://{host_authority} wss://{host_authority}; frame-ancestors 'none'; base-uri 'self'; form-action 'self'"
    )
}

/// Per-response CSP for canvas artifact documents
/// (`GET /ui/canvas/{id}`): the artifact's own inline script/style
/// is allowed only there; everything else is denied, `connect-src`
/// is none (no `/api` access), and the document is sandboxed to
/// script-only (no `allow-same-origin`, so it runs in an opaque
/// origin even if embedded without the iframe `sandbox` attr).
pub const ARTIFACT_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' data: blob:; font-src 'self' data:; connect-src 'none'; frame-ancestors 'self'; base-uri 'none'; form-action 'none'; sandbox allow-scripts";

/// Security headers on every response. The CSP is built per
/// response because `connect-src` pins WebSocket schemes to the
/// already-validated request `Host` authority (never bare any-host
/// `ws:`/`wss:`). A handler-set CSP (the OAuth callback's
/// hash-pinned page, canvas artifacts) is preserved, never
/// overwritten.
pub(crate) async fn security_headers(req: Request<Body>, next: Next) -> Response {
    let host_authority = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    let csp = global_csp(&host_authority);
    match h.entry(header::HeaderName::from_static("content-security-policy")) {
        axum::http::header::Entry::Vacant(e) => {
            if let Ok(v) = header::HeaderValue::from_str(&csp) {
                e.insert(v);
            }
        }
        axum::http::header::Entry::Occupied(_) => {}
    }
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    h.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    resp
}

/// Routes that legitimately stream for a long time (turn budget
/// applies inside the turn runner instead of this transport cap).
fn is_streaming_path(path: &str, headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        || path.ends_with("/chat")
        || path.ends_with("/stream")
        || path.ends_with("/remote-stream")
}

/// Timeout for non-streaming requests (180 s); streaming routes and
/// WebSocket upgrades are exempt (bounded by the turn timeout).
pub(crate) async fn request_timeout(
    State(_state): State<Arc<WebState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    if is_streaming_path(req.uri().path(), req.headers()) {
        return next.run(req).await;
    }
    match tokio::time::timeout(Duration::from_secs(180), next.run(req)).await {
        Ok(resp) => resp,
        Err(_) => (
            StatusCode::REQUEST_TIMEOUT,
            Json(serde_json::json!({"error": "request timed out"})),
        )
            .into_response(),
    }
}

/// Append one JSON line to `<data_dir>/web-audit.jsonl` (privileged
/// web actions) and echo it to stderr so it lands in server logs too.
pub(crate) fn audit_web_event(state: &WebState, action: &str, actor: &str, detail: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let line = serde_json::json!({
        "ts": ts, "type": "web_admin", "action": action, "actor": actor, "detail": detail,
    })
    .to_string();
    eprintln!("[web-audit] {line}");
    if let Some(dir) = state.data_dir.as_deref() {
        use std::io::Write;
        let _ = std::fs::create_dir_all(dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("web-audit.jsonl"))
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

/// Whether `ip` is in a range a provider `base_url` must never
/// target: unspecified, private, link-local, multicast, CGNAT
/// (`100.64.0.0/10`, includes cloud-metadata addresses such as
/// `100.100.100.200`), broadcast, or documentation ranges.
/// Loopback is deliberately NOT non-public here: literal loopback
/// providers are the local-dev exception handled by the caller.
pub(crate) fn ip_is_nonpublic(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_unspecified()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || (o[0] == 100 && (64..=127).contains(&o[1]))
                || (o[0] == 192 && o[1] == 0 && o[2] == 2)
                || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                || (o[0] == 203 && o[1] == 0 && o[2] == 113)
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unicast_link_local()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        }
    }
}

/// Whether any resolved socket address is forbidden for a provider
/// endpoint. Resolved loopback counts as forbidden (a hostname
/// resolving to loopback is a rebinding shape; only a literal
/// loopback/`localhost` base_url is the dev exception).
#[must_use]
pub(crate) fn provider_resolved_addrs_blocked(addrs: &[SocketAddr]) -> bool {
    addrs
        .iter()
        .any(|a| a.ip().is_loopback() || ip_is_nonpublic(a.ip()))
}

/// Validate a provider `base_url` before it is persisted: https
/// everywhere except loopback (http allowed), no private,
/// link-local, CGNAT or metadata targets (IP literals and known
/// metadata hostnames), no userinfo smuggling.
pub(crate) fn validate_provider_base_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err("base_url must start with https:// (http:// only for loopback)".to_owned());
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.contains('@') {
        return Err("base_url must not embed userinfo".to_owned());
    }
    let host = host_of_authority(authority);
    if host.is_empty() {
        return Err("base_url has no host".to_owned());
    }
    let host = host.trim_end_matches('.').to_owned();
    if host == "metadata.google.internal"
        || host.ends_with(".metadata.google.internal")
        || host == "metadata"
    {
        return Err("base_url points at a cloud metadata host".to_owned());
    }
    let literal_ip = host.parse::<IpAddr>().ok();
    let loopback = host == "localhost" || literal_ip.is_some_and(|ip| ip.is_loopback());
    if let Some(ip) = literal_ip {
        if ip.is_unspecified() {
            return Err("base_url must not point at an unspecified address".to_owned());
        }
        if !ip.is_loopback() && ip_is_nonpublic(ip) {
            return Err(
                "base_url must not point at a private, link-local, or reserved address".to_owned(),
            );
        }
    }
    if scheme == "http" && !loopback {
        return Err("base_url must use https (http is allowed only for loopback)".to_owned());
    }
    Ok(url.to_owned())
}

/// [`validate_provider_base_url`] plus a resolved-address check
/// for hostnames (WEB-10): the name must not resolve to a
/// private/loopback/link-local/CGNAT/metadata address. A DNS
/// failure at validation time does not reject (the connect itself
/// will fail honestly then); literal and `localhost` hosts skip
/// resolution (handled synchronously above).
pub(crate) async fn validate_provider_base_url_resolved(raw: &str) -> Result<String, String> {
    let url = validate_provider_base_url(raw)?;
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = url.strip_prefix("http://") {
        ("http", r)
    } else {
        return Ok(url);
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = host_of_authority(authority)
        .trim_end_matches('.')
        .to_owned();
    if host == "localhost" || host.parse::<IpAddr>().is_ok() {
        return Ok(url);
    }
    let port = port_of_authority(authority).unwrap_or(if scheme == "https" { 443 } else { 80 });
    match tokio::net::lookup_host((host.as_str(), port)).await {
        Ok(addrs) => {
            let resolved: Vec<SocketAddr> = addrs.collect();
            if provider_resolved_addrs_blocked(&resolved) {
                return Err(
                    "base_url host resolves to a private, loopback, or reserved address".to_owned(),
                );
            }
            Ok(url)
        }
        Err(_) => Ok(url),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WEB-10: private/CGNAT/metadata IP literals (and metadata
    /// hostname suffixes) are refused even over https; public and
    /// loopback-dev literals still pass.
    #[test]
    fn provider_base_url_blocks_private_cgnat_and_metadata_literals() {
        for bad in [
            "https://100.100.100.200/v1",
            "https://192.168.1.5/v1",
            "https://10.1.2.3/v1",
            "https://172.16.0.9/v1",
            "https://[fd00::1]/v1",
            "https://evil.metadata.google.internal/v1",
            "https://169.254.169.254/latest",
        ] {
            assert!(
                validate_provider_base_url(bad).is_err(),
                "{bad} must be refused"
            );
        }
        for good in [
            "https://8.8.8.8/v1",
            "https://127.0.0.1:8443/v1",
            "http://127.0.0.1:11434/v1",
            "http://localhost:11434/v1",
            "https://api.example.com/v1",
        ] {
            assert!(
                validate_provider_base_url(good).is_ok(),
                "{good} must be allowed"
            );
        }
    }

    /// WEB-7: origin authority must equal the Host authority
    /// (host + effective port); scheme defaults normalize.
    #[test]
    fn origin_matches_host_authority_and_port() {
        assert!(origin_matches_host(
            "http://localhost:8765",
            "localhost:8765"
        ));
        assert!(!origin_matches_host(
            "http://localhost:9999",
            "localhost:8765"
        ));
        assert!(!origin_matches_host(
            "http://127.0.0.1:8765",
            "localhost:8765"
        ));
        assert!(origin_matches_host(
            "https://EXAMPLE.com",
            "example.com:443"
        ));
        assert!(origin_matches_host("http://example.com", "example.com"));
        assert!(!origin_matches_host(
            "http://example.com:8080",
            "example.com"
        ));
        assert!(!origin_matches_host("null", "example.com"));
        assert!(!origin_matches_host("http://[::1]:9000", "[::1]:8765"));
        assert!(origin_matches_host("http://[::1]:8765", "[::1]:8765"));
    }

    /// WEB-10: a hostname resolving anywhere non-public (including
    /// loopback) is blocked; public resolutions pass.
    #[test]
    fn resolved_addrs_blocked_for_nonpublic() {
        let blocked = |s: &str| {
            let addr: SocketAddr = s.parse().expect("addr");
            provider_resolved_addrs_blocked(&[addr])
        };
        assert!(blocked("192.168.1.5:443"));
        assert!(blocked("100.100.100.200:443"));
        assert!(blocked("169.254.169.254:443"));
        assert!(blocked("127.0.0.1:443"));
        assert!(blocked("[fd00::1]:443"));
        assert!(!blocked("8.8.8.8:443"));
        assert!(!blocked("[2606:4700:4700::1111]:443"));
    }
}
