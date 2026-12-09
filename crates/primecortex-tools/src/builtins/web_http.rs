//! Shared HTTP fetch with SSRF guard, redirect limits and size caps.
//!
//! Both `web.fetch` and `web.search` talk to the network only through
//! this module, so the SSRF posture lives in exactly one place:
//!
//! - Only `http`/`https` URLs are accepted.
//! - Unless the caller passes `allow_private_localhost` (tests only),
//!   requests to private, loopback, link-local, multicast, broadcast
//!   or otherwise non-global addresses are refused. The check runs
//!   for the initial URL and for every redirect target.
//! - Redirects are followed manually so each hop re-runs the SSRF
//!   check: a public URL that redirects to an internal address is
//!   refused the same way.
//! - Response bodies are read chunk-by-chunk and capped at
//!   `max_bytes`; oversized bodies fail loudly instead of silently
//!   truncating (the model must never see a cut-off page as complete).
//!
//! Residual risk (honest): for non-literal hostnames the guard checks
//! the *literal* host (`localhost`, `.local`, trailing-dot variants)
//! but it does **not** resolve the name and pin the connection to a
//! vetted address. A hostname that resolves to a private IP — whether
//! by DNS rebinding (TTL trickery between check and connect) or by a
//! hostile zone — therefore still reaches internal services. Closing
//! that hole needs resolve-then-connect pinning (``resolve_to_addrs``
//! at the client level plus per-hop re-validation), which is tracked
//! as follow-up work; until then `web.fetch` must not be exposed to
//! untrusted prompts pointing at attacker-controlled hostnames.

use primecortex_types::{PrimeCortexError, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// Env var configuring the SearXNG-compatible search endpoint for
/// `web.search` (e.g. `http://localhost:8080`).
pub(crate) const SEARCH_URL_ENV: &str = "PRIMECORTEX_WEB_SEARCH_URL";

/// Play the role of a browser enough that origin servers accept the
/// request (many reject empty/default agents outright).
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/126.0 PrimeCortex/0.1";

/// One completed HTTP GET: final status, final (post-redirect) URL,
/// content type and the already size-capped body.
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
    let parsed = parse_http_url(url)?;
    guard_url(&parsed, allow_private)?;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("web: cannot build HTTP client: {e}")))?;

    let mut current = parsed;
    let mut redirects_followed = 0usize;
    loop {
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
            guard_url(&next, allow_private)?;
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
    Ok(())
}

/// Whether `host` (a URL host string) names a non-public target:
/// `localhost` and friends, or a literal IP that is not global.
pub(crate) fn is_blocked_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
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
    if segments[0] == 0x2001 && segments[2] == 0x0002 {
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
