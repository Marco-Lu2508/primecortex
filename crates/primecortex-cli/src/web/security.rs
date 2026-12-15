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
/// header, when present, must name an allowed host; `Sec-Fetch-Site`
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
            let authority = origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))
                .and_then(|rest| rest.split('/').next())
                .unwrap_or_default();
            if !allowed.contains(&host_of_authority(authority)) {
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

/// Validate a provider `base_url` before it is persisted: https
/// everywhere except loopback (http allowed), no link-local or
/// cloud-metadata targets, no userinfo smuggling.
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
    if host == "metadata.google.internal" || host == "metadata" {
        return Err("base_url points at a cloud metadata host".to_owned());
    }
    let loopback = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let link_local_or_unspecified = host.parse::<IpAddr>().is_ok_and(|ip| {
        ip.is_unspecified()
            || match ip {
                IpAddr::V4(v4) => v4.is_link_local(),
                IpAddr::V6(v6) => v6.is_unicast_link_local(),
            }
    });
    if link_local_or_unspecified {
        return Err("base_url must not point at an unspecified or link-local address".to_owned());
    }
    if scheme == "http" && !loopback {
        return Err("base_url must use https (http is allowed only for loopback)".to_owned());
    }
    Ok(url.to_owned())
}
