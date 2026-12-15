//! Exact-origin allowlist for private browser targets.
//!
//! By default every browser surface refuses non-global targets
//! (loopback/private hosts, non-standard ports): the start-URL
//! guards, the CDP Fetch verdict, and the filtering proxy's
//! connect-time check. Operators who need the agent's browser to
//! reach *their own* dev server or fixture server (for example
//! `http://localhost:3000`) can opt in to exact origins here:
//!
//! - [`PrivateOriginAllowlist`] holds exact `scheme://host:port`
//!   origins (http/https only). The host must be exactly
//!   `localhost` or a literal loopback/private IP — no wildcards,
//!   no paths, no public hosts. Matching is exact after
//!   normalising case and the scheme-default port: listing
//!   `127.0.0.1:3000` does not allow `localhost:3000`, another
//!   port, or the other scheme.
//! - Sources, in resolution order: an explicit in-process
//!   registration per tool-session id
//!   ([`set_browser_private_allowlist`], used by the harness bench
//!   runner so parallel runs never share process-global env), then
//!   the `PRIMECORTEX_BROWSER_ALLOW_ORIGINS` env var
//!   (comma-separated origins, read where a browser session/tool
//!   context is built). The default is empty: production behaviour
//!   is unchanged unless an operator opts in.
//! - The allowlist is fixed on a session at launch (like the proxy
//!   that starts with it) and shared into every CDP reader attach,
//!   so the Fetch verdict, the navigation guards and the proxy all
//!   consult the same origins for that session. A request may
//!   reach a non-global address only when its origin matches
//!   exactly; redirects and subresources are re-decided per
//!   request, so a redirect from an allowlisted origin to a
//!   different private origin stays blocked.

use crate::builtins::web_http::is_global_ip;
use primecortex_types::{PrimeCortexError, Result};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock};

/// Env var with comma-separated exact origins (`scheme://host:port`)
/// the browser may reach despite the private-target SSRF guards,
/// e.g. `http://localhost:3000,http://127.0.0.1:3000`.
pub const BROWSER_ALLOW_ORIGINS_ENV: &str = "PRIMECORTEX_BROWSER_ALLOW_ORIGINS";

/// Host side of one allowlisted origin: exactly `localhost`, or one
/// literal non-global IP (loopback/private).
#[derive(Debug, Clone, PartialEq, Eq)]
enum AllowHost {
    Localhost,
    Ip(IpAddr),
}

/// One exact origin: scheme (`http`/`https`), host, effective port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrivateOrigin {
    scheme: &'static str,
    host: AllowHost,
    port: u16,
}

impl PrivateOrigin {
    /// Normalised `scheme://host:port` text (explicit port).
    fn to_origin_string(&self) -> String {
        let host = match &self.host {
            AllowHost::Localhost => "localhost".to_owned(),
            AllowHost::Ip(ip) => match ip {
                IpAddr::V4(_) => ip.to_string(),
                IpAddr::V6(_) => format!("[{ip}]"),
            },
        };
        format!("{}://{}:{}", self.scheme, host, self.port)
    }
}

/// Set of exact private origins the browser SSRF guards let
/// through for one session. Empty (the default) changes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivateOriginAllowlist {
    origins: Vec<PrivateOrigin>,
}

impl PrivateOriginAllowlist {
    /// Parse one exact origin (`scheme://host:port`, optional `/`
    /// path only) into a single-entry allowlist.
    ///
    /// # Errors
    /// [`PrimeCortexError::InvalidInput`] for wildcards, paths,
    /// queries, userinfo, non-http(s) schemes, public hosts, and
    /// any host that is neither exactly `localhost` nor a literal
    /// loopback/private IP.
    pub fn from_origin(origin: &str) -> Result<Self> {
        Ok(Self {
            origins: vec![parse_single_origin(origin)?],
        })
    }

    /// Parse a comma-separated origin list (the
    /// [`BROWSER_ALLOW_ORIGINS_ENV`] format). Empty segments are
    /// skipped; duplicates collapse. See [`Self::from_origin`] for
    /// the per-origin rules and errors.
    pub fn parse(value: &str) -> Result<Self> {
        let mut origins: Vec<PrivateOrigin> = Vec::new();
        for raw in value.split(',') {
            if raw.trim().is_empty() {
                continue;
            }
            let origin = parse_single_origin(raw)?;
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        Ok(Self { origins })
    }

    /// Allowlist from [`BROWSER_ALLOW_ORIGINS_ENV`]. Unset or blank
    /// env means the empty allowlist (production default).
    ///
    /// # Errors
    /// [`PrimeCortexError::InvalidInput`] when the env value is set
    /// but malformed (see [`Self::from_origin`]).
    pub fn from_env() -> Result<Self> {
        match std::env::var(BROWSER_ALLOW_ORIGINS_ENV) {
            Ok(value) => Self::parse(&value),
            Err(_) => Ok(Self::default()),
        }
    }

    /// Number of exact origins in the list.
    #[must_use]
    pub fn len(&self) -> usize {
        self.origins.len()
    }

    /// Whether the list is empty (the production default).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.origins.is_empty()
    }

    /// Normalised origin strings (`scheme://host:port`, explicit
    /// effective port), in insertion order.
    #[must_use]
    pub fn origins(&self) -> Vec<String> {
        self.origins
            .iter()
            .map(PrivateOrigin::to_origin_string)
            .collect()
    }

    /// Whether `url`'s origin matches an entry exactly (scheme,
    /// normalised host, effective port). `localhost` never matches
    /// a literal-IP entry and vice versa.
    pub(crate) fn allows_url(&self, url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let Some(port) = url.port_or_known_default() else {
            return false;
        };
        self.allows_host_port(url.scheme(), host, port)
    }

    /// Exact-origin match on parts (proxy resolve step, where only
    /// `host:port` plus the already-decided scheme are at hand).
    pub(crate) fn allows_host_port(&self, scheme: &str, host: &str, port: u16) -> bool {
        let normalized = normalize_host(host);
        self.origins.iter().any(|origin| {
            origin.scheme == scheme
                && origin.port == port
                && match &origin.host {
                    AllowHost::Localhost => normalized == "localhost",
                    AllowHost::Ip(ip) => normalized
                        .parse::<IpAddr>()
                        .map(|candidate| normalize_ip(candidate) == *ip)
                        .unwrap_or(false),
                }
        })
    }
}

/// Lowercase host without trailing dot or IPv6 brackets (the same
/// normalisation `web_http`'s guard uses).
fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.')
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

/// IPv4-mapped IPv6 (`::ffff:127.0.0.1`) collapses to the embedded
/// IPv4 so literal comparisons stay exact across spellings.
fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

fn parse_single_origin(raw: &str) -> Result<PrivateOrigin> {
    let item = raw.trim();
    let invalid = |why: String| {
        PrimeCortexError::InvalidInput(format!(
            "browser allow origin `{item}` rejected: {why} \
             (exact origins only, e.g. http://127.0.0.1:3000)"
        ))
    };
    if item.is_empty() {
        return Err(invalid("empty origin".to_owned()));
    }
    if item.contains('*') {
        return Err(invalid("wildcards are not allowed".to_owned()));
    }
    let url = reqwest::Url::parse(item).map_err(|e| invalid(format!("invalid URL: {e}")))?;
    let scheme = match url.scheme() {
        "http" => "http",
        "https" => "https",
        other => return Err(invalid(format!("scheme `{other}` is not http/https"))),
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("userinfo is not allowed".to_owned()));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid("query/fragment are not allowed".to_owned()));
    }
    let path = url.path();
    if !(path.is_empty() || path == "/") {
        return Err(invalid(format!("path `{path}` is not allowed")));
    }
    let host = normalize_host(
        url.host_str()
            .ok_or_else(|| invalid("URL has no host".to_owned()))?,
    );
    let port = url
        .port_or_known_default()
        .ok_or_else(|| invalid("URL has no port".to_owned()))?;
    let host_kind = if host == "localhost" {
        AllowHost::Localhost
    } else {
        match host.parse::<IpAddr>() {
            Ok(ip) => {
                let ip = normalize_ip(ip);
                if is_global_ip(ip) {
                    return Err(invalid(format!(
                        "public IP `{host}` needs no private-target allowlist"
                    )));
                }
                AllowHost::Ip(ip)
            }
            Err(_) => {
                return Err(invalid(format!(
                    "host `{host}` is neither exactly `localhost` nor a literal \
                     loopback/private IP"
                )));
            }
        }
    };
    Ok(PrivateOrigin {
        scheme,
        host: host_kind,
        port,
    })
}

fn registry() -> &'static Mutex<HashMap<String, Arc<PrivateOriginAllowlist>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<PrivateOriginAllowlist>>>> =
        OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Register the private-origin allowlist for one tool session id
/// (explicit in-process API). Browser sessions launched for that
/// session id — including the shared live browser a tool call
/// inherits from it — resolve this list ahead of the env var.
/// Registration is keyed by session id, so parallel runs with
/// distinct ids never share state; call
/// [`clear_browser_private_allowlist`] when the run ends.
pub fn set_browser_private_allowlist(session_id: &str, allowlist: Arc<PrivateOriginAllowlist>) {
    let mut map = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(session_id.to_owned(), allowlist);
}

/// Drop the registration made by [`set_browser_private_allowlist`].
pub fn clear_browser_private_allowlist(session_id: &str) {
    let mut map = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.remove(session_id);
}

/// The registered allowlist for `session_id`, if any.
#[must_use]
pub fn browser_private_allowlist_for(session_id: &str) -> Option<Arc<PrivateOriginAllowlist>> {
    let map = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(session_id).cloned()
}

/// Resolve the allowlist for a browser session/tool context:
/// the first registration matching any of `session_ids` (in
/// order), else [`PrivateOriginAllowlist::from_env`].
pub(crate) fn resolve_browser_allowlist(
    session_ids: &[&str],
) -> Result<Arc<PrivateOriginAllowlist>> {
    for id in session_ids {
        if let Some(found) = browser_private_allowlist_for(id) {
            return Ok(found);
        }
    }
    Ok(Arc::new(PrivateOriginAllowlist::from_env()?))
}

#[cfg(test)]
#[path = "browser_allowlist_tests.rs"]
mod tests;
