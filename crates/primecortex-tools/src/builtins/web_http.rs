//! Shared HTTP fetch with SSRF guard, redirect limits and size caps.
//!
//! Both `web.fetch` and `web.search` talk to the network only through
//! this module, so the SSRF posture lives in exactly one place:
//!
//! - Only `http`/`https` URLs are accepted, and only on the scheme's
//!   default port (80/443) unless the internal `allow_private` seam
//!   is set — a public hostname on an unusual port is refused
//!   outright, so a hostile zone cannot point a lookup at an
//!   internal service port.
//! - Unless the internal `allow_private` seam is set (only
//!   `#[cfg(test)]` constructors pass it; it is never read from tool
//!   arguments), requests to private, loopback, link-local,
//!   multicast, broadcast or otherwise non-global addresses are
//!   refused.
//! - DNS resolution is pinned: every hop's hostname is resolved
//!   through a [`DnsResolver`] seam *before* connecting, **every**
//!   resolved address must be global (one private address poisons the
//!   whole answer), and the connection is then forced onto a checked
//!   address via reqwest's `resolve_to_addrs`. Host header and TLS
//!   SNI still carry the original hostname, so virtual hosting works.
//!   A DNS-rebinding attacker therefore cannot race check-vs-connect:
//!   there is no second lookup. Redirect hops repeat resolve + check.
//! - Redirects are followed manually so each hop re-runs the SSRF
//!   check: a public URL that redirects to an internal address is
//!   refused the same way.
//! - Response bodies are read chunk-by-chunk and capped at
//!   `max_bytes`; oversized bodies fail loudly instead of silently
//!   truncating (the model must never see a cut-off page as complete).
//!
//! Residual risk (honest): pinning closes check-vs-connect rebinding
//! for the addresses returned by the resolver used for the check.
//! reqwest's `resolve_to_addrs` pins the address list per
//! `(hostname, port)`; if a redirect chain revisits a hostname on a
//! different port, each hop builds its own client, so pinning is
//! per-hop exact. What remains out of scope: an attacker who controls
//! a *public* server (it can serve anything — that is the fetch's
//! purpose), and TOCTOU inside the resolver itself (caching layers
//! between us and the authoritative server are the resolver's own
//! policy, not ours).

use primecortex_types::{PrimeCortexError, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

/// Env var configuring the SearXNG-compatible search endpoint for
/// `web.search` (e.g. `http://localhost:8080`).
pub(crate) const SEARCH_URL_ENV: &str = "PRIMECORTEX_WEB_SEARCH_URL";

/// One operator-configured endpoint (`host` + effective port) that
/// the SSRF guard lets through explicitly — used only for the
/// `web.search` endpoint from `$PRIMECORTEX_WEB_SEARCH_URL`, where a
/// local/private/non-standard-port service (a LAN SearXNG on
/// `http://localhost:8080`) is the operator's deliberate choice.
/// Matching is exact (normalized host + port); any other host/port,
/// including redirect targets, goes through the normal guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllowedEndpoint {
    host: String,
    port: u16,
}

impl AllowedEndpoint {
    /// Capture the exact host:port of `url` (scheme-default port
    /// when unspecified). `None` when the URL has no usable port.
    pub(crate) fn from_url(url: &reqwest::Url) -> Option<Self> {
        Some(Self {
            host: normalize_host(url.host_str()?),
            port: url.port_or_known_default()?,
        })
    }

    /// Whether `url` is exactly this endpoint (host + effective port).
    pub(crate) fn allows(&self, url: &reqwest::Url) -> bool {
        match url.host_str() {
            Some(host) => {
                normalize_host(host) == self.host && url.port_or_known_default() == Some(self.port)
            }
            None => false,
        }
    }
}

/// Lowercase host without trailing dot or IPv6 brackets.
fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

/// Play the role of a browser enough that origin servers accept the
/// request (many reject empty/default agents outright).
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/126.0 PrimeCortex/0.1";

/// One completed HTTP GET: final status, final (post-redirect) URL,
/// content type and the already size-capped body.
#[derive(Debug)]
pub(crate) struct HttpResponse {
    /// HTTP status code of the final response.
    pub(crate) status: u16,
    /// URL after all redirects.
    pub(crate) final_url: String,
    /// `Content-Type` header of the final response, if any.
    pub(crate) content_type: Option<String>,
    /// Response body (at most `max_bytes` long).
    pub(crate) body: Vec<u8>,
}

/// DNS resolution seam for the SSRF guard.
///
/// Production uses [`SystemResolver`] (`tokio::net::lookup_host`);
/// tests inject a fake that maps names to fixture addresses without
/// touching public DNS. Implementations must return *all* addresses
/// they know for `host` — the guard refuses the hop when any one of
/// them is non-global, so a partial answer cannot smuggle a private
/// address past the check.
pub(crate) trait DnsResolver: Send + Sync {
    /// Resolve `host` (no port, no brackets) to socket addresses on
    /// `port`.
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<SocketAddr>>> + Send + 'a>>;
}

/// Production resolver: the OS resolver via tokio.
pub(crate) struct SystemResolver;

impl DnsResolver for SystemResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<SocketAddr>>> + Send + 'a>>
    {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, port)).await.map_err(|e| {
                PrimeCortexError::Tool(format!("web: DNS lookup for `{host}` failed: {e}"))
            })?;
            Ok(addrs.collect())
        })
    }
}

/// Fetch `url` with a GET request, following at most `max_redirects`
/// redirects, each hop re-checked against the SSRF guard unless
/// `allow_private` is set. The whole operation (connect + body) is
/// bounded by `timeout`; bodies larger than `max_bytes` are rejected.
pub(crate) async fn fetch_capped(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    max_redirects: usize,
    allow_private: bool,
) -> Result<HttpResponse> {
    fetch_with_resolver(
        url,
        timeout,
        max_bytes,
        max_redirects,
        allow_private,
        Arc::new(SystemResolver),
    )
    .await
}

/// Like [`fetch_capped`], but one exact operator-configured endpoint
/// (`allowed`, captured from the configured URL itself) bypasses the
/// private-host/port guard for hops to that host:port only. Redirects
/// to any other target are guarded normally.
pub(crate) async fn fetch_capped_for_endpoint(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    max_redirects: usize,
    allow_private: bool,
    allowed: Option<AllowedEndpoint>,
) -> Result<HttpResponse> {
    fetch_inner(
        url,
        timeout,
        max_bytes,
        max_redirects,
        allow_private,
        allowed,
        Arc::new(SystemResolver),
    )
    .await
}

/// Fetch with an explicit DNS resolver seam (tests inject fakes;
/// production passes [`SystemResolver`] via [`fetch_capped`]).
pub(crate) async fn fetch_with_resolver(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    max_redirects: usize,
    allow_private: bool,
    resolver: Arc<dyn DnsResolver>,
) -> Result<HttpResponse> {
    fetch_inner(
        url,
        timeout,
        max_bytes,
        max_redirects,
        allow_private,
        None,
        resolver,
    )
    .await
}

/// Shared fetch core: per-hop guard + DNS pinning. `allowed` (one
/// exact operator endpoint) lifts the guard for hops to that
/// host:port only.
#[allow(clippy::too_many_arguments)]
async fn fetch_inner(
    url: &str,
    timeout: Duration,
    max_bytes: usize,
    max_redirects: usize,
    allow_private: bool,
    allowed: Option<AllowedEndpoint>,
    resolver: Arc<dyn DnsResolver>,
) -> Result<HttpResponse> {
    let endpoint_allows =
        |u: &reqwest::Url| allow_private || allowed.as_ref().map(|a| a.allows(u)).unwrap_or(false);
    let parsed = parse_http_url(url)?;
    guard_url(&parsed, endpoint_allows(&parsed))?;

    let mut current = parsed;
    let mut redirects_followed = 0usize;
    loop {
        // Resolve + validate BEFORE connecting, then pin the client
        // to a checked address for exactly this hop/host/port. A
        // fresh client per hop keeps the pin exact across redirects
        // to the same hostname on a different port.
        let hop_allow_private = endpoint_allows(&current);
        let pinned = pin_addresses(&current, hop_allow_private, resolver.as_ref()).await?;
        let client = build_pinned_client(timeout, &current, pinned.as_deref())?;

        let response = client.get(current.clone()).send().await.map_err(|e| {
            if e.is_timeout() {
                PrimeCortexError::Tool(format!(
                    "web: request to {} timed out after {}s",
                    redact_credentials(&current),
                    timeout.as_secs()
                ))
            } else {
                PrimeCortexError::Tool(format!(
                    "web: request to {} failed: {e}",
                    redact_credentials(&current)
                ))
            }
        })?;
        let status = response.status().as_u16();
        if response.status().is_redirection() {
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
            else {
                return Err(PrimeCortexError::Tool(format!(
                    "web: redirect ({status}) without a Location header from {}",
                    redact_credentials(&current)
                )));
            };
            if redirects_followed >= max_redirects {
                return Err(PrimeCortexError::Tool(format!(
                    "web: too many redirects (limit {max_redirects}) starting from {url}"
                )));
            }
            redirects_followed += 1;
            let next = current.join(&location).map_err(|e| {
                PrimeCortexError::InvalidInput(format!("web: bad redirect target: {e}"))
            })?;
            guard_url(&next, endpoint_allows(&next))?;
            current = next;
            continue;
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut response = response;
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            PrimeCortexError::Tool(format!(
                "web: reading body of {} failed: {e}",
                redact_credentials(&current)
            ))
        })? {
            if body.len() + chunk.len() > max_bytes {
                return Err(PrimeCortexError::Tool(format!(
                    "web: response from {} exceeds the {max_bytes}-byte size cap",
                    redact_credentials(&current)
                )));
            }
            body.extend_from_slice(&chunk);
        }
        return Ok(HttpResponse {
            status,
            final_url: redact_credentials(&current),
            content_type,
            body,
        });
    }
}

/// Read a reqwest response body with a hard byte cap enforced while
/// streaming (TOOLS-8): oversized bodies fail loudly instead of
/// buffering unbounded into RAM or onto disk. `context` names the
/// calling tool/backend in errors.
pub(crate) async fn read_body_capped(
    mut resp: reqwest::Response,
    max_bytes: usize,
    context: &str,
) -> Result<Vec<u8>> {
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        PrimeCortexError::Tool(format!("{context}: reading response body failed: {e}"))
    })? {
        if body.len() + chunk.len() > max_bytes {
            return Err(PrimeCortexError::Tool(format!(
                "{context}: response exceeds the {max_bytes}-byte size cap"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Effective port of a URL (scheme default when unspecified).
fn effective_port(url: &reqwest::Url) -> Option<u16> {
    url.port_or_known_default()
}

/// Whether `port` may be used for `host` under the port policy:
/// default ports only, unless `allow_private` (local tests hit a
/// fixture server on an ephemeral port).
fn port_allowed(url: &reqwest::Url, allow_private: bool) -> bool {
    if allow_private {
        return true;
    }
    let default = match url.scheme() {
        "http" => 80,
        "https" => 443,
        _ => return false,
    };
    effective_port(url) == Some(default)
}

/// Resolve `url`'s host through `resolver`, validate every address
/// against the global-IP policy, and return the pin list for reqwest.
///
/// - Literal IP hosts parse directly (no resolver call).
/// - With `allow_private`, answers are returned unvalidated (still
///   resolved through the seam and pinned, so tests exercise the
///   exact production path) — the caller opted into local behaviour.
/// - Otherwise every resolved address must be global; an empty
///   answer or any non-global address refuses the hop.
async fn pin_addresses(
    url: &reqwest::Url,
    allow_private: bool,
    resolver: &dyn DnsResolver,
) -> Result<Option<Vec<SocketAddr>>> {
    let host = url.host_str().unwrap_or_default();
    let port = effective_port(url).ok_or_else(|| {
        PrimeCortexError::InvalidInput(format!(
            "web: cannot determine port for {}",
            redact_credentials(url)
        ))
    })?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        // Literal IP: already guarded by `guard_url`; pin it so
        // reqwest never re-resolves anything.
        if !allow_private && !is_global_ip(ip) {
            return Err(PrimeCortexError::PermissionDenied(format!(
                "web: refusing to fetch non-public host `{host}` (SSRF guard)"
            )));
        }
        return Ok(Some(vec![SocketAddr::new(ip, port)]));
    }
    let addrs = resolver.resolve(host, port).await?;
    if !allow_private {
        validate_resolved(host, &addrs)?;
    }
    Ok(Some(addrs))
}

/// Validate one DNS answer: non-empty and every address global.
/// One private address poisons the whole answer — a rebinding zone
/// must not be able to hide a loopback address behind a public one.
pub(crate) fn validate_resolved(host: &str, addrs: &[SocketAddr]) -> Result<()> {
    if addrs.is_empty() {
        return Err(PrimeCortexError::Tool(format!(
            "web: DNS lookup for `{host}` returned no addresses"
        )));
    }
    for addr in addrs {
        if !is_global_ip(addr.ip()) {
            return Err(PrimeCortexError::PermissionDenied(format!(
                "web: refusing to fetch `{host}`: it resolves to non-public address {} \
                 (SSRF guard, DNS pinning)",
                addr.ip()
            )));
        }
    }
    Ok(())
}

/// Build the per-hop client, pinning `url`'s host to `pinned` when
/// given. `resolve_to_addrs` (reqwest 0.12 spelling of the classic
/// "resolve override") keeps the original hostname for the `Host`
/// header and TLS SNI/certificate verification.
fn build_pinned_client(
    timeout: Duration,
    url: &reqwest::Url,
    pinned: Option<&[SocketAddr]>,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .user_agent(USER_AGENT);
    if let Some(addrs) = pinned {
        let host = url.host_str().unwrap_or_default().to_owned();
        let port = effective_port(url).ok_or_else(|| {
            PrimeCortexError::InvalidInput(format!(
                "web: cannot determine port for {}",
                redact_credentials(url)
            ))
        })?;
        let pinned: Vec<SocketAddr> = addrs
            .iter()
            .map(|addr| SocketAddr::new(addr.ip(), port))
            .collect();
        builder = builder.resolve_to_addrs(&host, &pinned);
    }
    builder
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("web: cannot build HTTP client: {e}")))
}

/// Parse `url`, requiring an `http`/`https` scheme and a host.
pub(crate) fn parse_http_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|e| PrimeCortexError::InvalidInput(format!("web: invalid URL `{url}`: {e}")))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(PrimeCortexError::InvalidInput(format!(
                "web: only http/https URLs are supported, got scheme `{other}`"
            )));
        }
    }
    if parsed.host_str().is_none() {
        return Err(PrimeCortexError::InvalidInput(format!(
            "web: URL `{url}` has no host"
        )));
    }
    Ok(parsed)
}

/// SSRF guard: refuse non-global targets unless `allow_private`.
///
/// Checks, in order: literal-host classification (`localhost`,
/// `.local`, non-global literal IPs), then the port policy (only
/// 80/443 without the flag). [`pin_addresses`] additionally resolves
/// and validates every DNS answer before connecting.
pub(crate) fn guard_url(url: &reqwest::Url, allow_private: bool) -> Result<()> {
    if allow_private {
        return Ok(());
    }
    let host = url.host_str().unwrap_or_default();
    if is_blocked_host(host) {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "web: refusing to fetch non-public host `{host}` (SSRF guard); \
             private/loopback addresses are denied by default"
        )));
    }
    if !port_allowed(url, allow_private) {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "web: refusing to fetch {} on non-standard port {} (SSRF guard); \
             only ports 80/443 are allowed by default",
            redact_credentials(url),
            effective_port(url).map_or_else(|| "?".to_owned(), |p| p.to_string())
        )));
    }
    Ok(())
}

/// [`guard_url`] plus the exact-origin private allowlist: a URL
/// whose origin matches (`scheme://host:port`, see
/// `browser_allowlist`) passes even when the host/port policy
/// would refuse it. Everything else goes through the normal
/// guard, so an empty allowlist changes nothing.
pub(crate) fn guard_url_with_allowlist(
    url: &reqwest::Url,
    allow_private: bool,
    allowlist: &crate::builtins::browser_allowlist::PrivateOriginAllowlist,
) -> Result<()> {
    if allow_private || allowlist.allows_url(url) {
        return Ok(());
    }
    guard_url(url, false)
}

/// Whether `host` (a URL host string) names a non-public target:
/// `localhost` and friends, or a literal IP that is not global.
pub(crate) fn is_blocked_host(host: &str) -> bool {
    // `Url::host_str` keeps the brackets on IPv6 literals
    // (`[::1]`); strip them or the IpAddr parse below silently
    // misses every bracketed private literal.
    let normalized = host
        .trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    if normalized.ends_with(".local") || normalized.ends_with(".internal") {
        return true;
    }
    match normalized.parse::<IpAddr>() {
        Ok(ip) => !is_global_ip(ip),
        Err(_) => false,
    }
}

/// Whether `ip` is a globally routable unicast address.
///
/// `IpAddr::is_global` is unstable, so the ranges are spelled out:
/// loopback, private (RFC 1918 / ULA), link-local, multicast,
/// broadcast, unspecified, documentation (TEST-NET / 2001:db8::),
/// benchmarking (198.18.0.0/15) and CGNAT shared space
/// (100.64.0.0/10, RFC 6598 — often internal infrastructure) are all
/// treated as non-public. IPv4-mapped IPv6 addresses defer to the
/// embedded IPv4 address.
pub(crate) fn is_global_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_global_v4(v4),
            None => is_global_v6(v6),
        },
    }
}

/// IPv4 half of [`is_global_ip`].
fn is_global_v4(ip: Ipv4Addr) -> bool {
    if ip.is_private()        // 10/8, 172.16/12, 192.168/16
        || ip.is_loopback()   // 127/8
        || ip.is_link_local() // 169.254/16
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
    {
        return false;
    }
    let o = ip.octets();
    // 0.0.0.0/8 — "this network" (RFC 1122); on Linux 0.x frequently
    // routes locally, so the whole /8 is non-public here (`is_unspecified`
    // only covers exactly 0.0.0.0).
    if o[0] == 0 {
        return false;
    }
    // 100.64.0.0/10 — CGNAT shared address space (RFC 6598).
    if o[0] == 100 && (64..=127).contains(&o[1]) {
        return false;
    }
    // 198.18.0.0/15 — benchmarking range (RFC 2544).
    if o[0] == 198 && (18..=19).contains(&o[1]) {
        return false;
    }
    // 192.0.0.0/24 — IETF protocol assignments (incl. 192.0.0.170/171
    // NAT64 well-known prefixes); 192.0.2.0/24 is documentation, which
    // `is_documentation` already covers.
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return false;
    }
    // 240.0.0.0/4 — reserved for future use (excl. 255.255.255.255,
    // already caught by `is_broadcast`).
    if o[0] >= 240 {
        return false;
    }
    true
}

/// IPv6 half of [`is_global_ip`].
fn is_global_v6(ip: Ipv6Addr) -> bool {
    if ip.is_loopback()
        || ip.is_multicast()
        || ip.is_unspecified()
        // `Ipv6Addr::is_unique_local`, `is_unicast_link_local` etc. are
        // stable since Rust 1.85-era std; keep to the stable set.
        || ip.is_unique_local()
        || ip.is_unicast_link_local()
    {
        return false;
    }
    let segments = ip.segments();
    // 2001:db8::/32 documentation range.
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    // 2001::/32 Teredo embeds an IPv4 address that may be private
    // (RFC 4380); treat the whole prefix as non-public.
    if segments[0] == 0x2001 && segments[1] == 0x0000 {
        return false;
    }
    // 64:ff9b::/96 NAT64 well-known prefix embeds an IPv4 address;
    // defer to it like the mapped form.
    if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6].iter().all(|s| *s == 0) {
        let v4 = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        );
        return is_global_v4(v4);
    }
    // fe80::/10 link-local is covered above; fc00::/7 covered by
    // unique-local. Everything else outside 2000::/3 (global unicast)
    // is special-purpose (discard-only, benchmarking 2001:2::/48 is
    // inside 2000::/3 but reserved for benchmarking — block it too).
    if segments[0] == 0x2001 && segments[1] == 0x0002 {
        return false;
    }
    (segments[0] & 0xe000) == 0x2000
}

/// Render a URL for logs/errors without leaking embedded credentials.
pub(crate) fn redact_credentials(url: &reqwest::Url) -> String {
    let mut shown = url.clone();
    if !shown.username().is_empty() {
        let _ = shown.set_username("");
    }
    let _ = shown.set_password(None);
    // `Url` Display cannot fail, but keep the fallback honest.
    shown.to_string()
}
