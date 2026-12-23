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

use crate::builtins::browser_perm;
use crate::builtins::web_http::{is_blocked_host, is_global_ip};
use primecortex_types::{PrimeCortexError, Result};
use std::net::IpAddr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// Shared live SSRF policy for the browser Fetch interceptor and
/// the filtering proxy: one flag owned by the session and cloned
/// into every `CdpConn` reader and the session's proxy, loaded
/// per decision, so a flip after spawn/start applies everywhere
/// instead of silently diverging between layers.
pub(crate) type AllowPrivateFetch = Arc<AtomicBool>;

/// Build a fresh shared [`AllowPrivateFetch`] flag with `initial`.
pub(crate) fn allow_private_fetch_flag(initial: bool) -> AllowPrivateFetch {
    Arc::new(AtomicBool::new(initial))
}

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
///
/// Next to the fixed origins it knows the chat it works for, and lets
/// through what the person allowed that chat (full access, or a yes to
/// the host). Looked up per request, so an answer applies at once.
#[derive(Debug, Clone, Default)]
pub struct PrivateOriginAllowlist {
    origins: Vec<PrivateOrigin>,
    chat: Arc<Mutex<Option<String>>>,
}

impl PartialEq for PrivateOriginAllowlist {
    fn eq(&self, other: &Self) -> bool {
        self.origins == other.origins
    }
}

impl Eq for PrivateOriginAllowlist {}

/// Names that only exist inside a private network.
fn is_private_name(host: &str) -> bool {
    let host = normalize_host(host);
    is_blocked_host(&host)
        || !host.contains('.')
        || [".lan", ".home", ".home.arpa", ".intranet"]
            .iter()
            .any(|end| host.ends_with(end))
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
            ..Self::default()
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
        Ok(Self {
            origins,
            ..Self::default()
        })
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

    /// The same origins, for a session of `chat`.
    pub(crate) fn for_chat(&self, chat: Option<&str>) -> Self {
        Self {
            origins: self.origins.clone(),
            chat: Arc::new(Mutex::new(chat.map(str::to_owned))),
        }
    }

    /// `chat` uses the session now (several can share the panel's).
    pub(crate) fn act_for(&self, chat: &str) {
        *self
            .chat
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(chat.to_owned());
    }

    fn chat(&self) -> Option<String> {
        self.chat
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn allowed_by_person(&self, host: &str) -> bool {
        self.chat()
            .is_some_and(|chat| browser_perm::may_open_private(&chat, host))
    }

    /// Whether the name may lead to a private address. A public-looking
    /// name does only with full access: a yes to a website must not
    /// become a way into the network when its owner changes the address.
    pub(crate) fn may_resolve_private(&self, host: &str) -> bool {
        self.allowed_by_person(host)
            && (is_private_name(host)
                || self
                    .chat()
                    .is_some_and(|chat| super::browser_session::is_full_access(&chat)))
    }

    /// Ask the person whether the chat may use the private page at `url`.
    pub(crate) async fn ask_private(&self, url: &str) -> bool {
        let host = super::browser_data::host_of(url);
        let (Some(chat), Some(store)) = (self.chat(), super::browser_data::shared_browser_store())
        else {
            return false;
        };
        let full_access = super::browser_session::is_full_access(&chat);
        let label = format!("Open {host}");
        !host.is_empty()
            && browser_perm::check_slot(&store, &chat, "browse", &host, &label, full_access).await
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
        matches!(url.scheme(), "http" | "https") && self.allows_host_port(url.scheme(), host, port)
    }

    /// On parts: the proxy's resolve step only has `host:port` plus the
    /// already-decided scheme.
    pub(crate) fn allows_host_port(&self, scheme: &str, host: &str, port: u16) -> bool {
        self.lists(scheme, host, port) || self.allowed_by_person(host)
    }

    /// Exact match with one of the fixed origins.
    pub(crate) fn lists(&self, scheme: &str, host: &str, port: u16) -> bool {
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

pub(crate) use super::browser_allowlist_registry::resolve_browser_allowlist;
pub use super::browser_allowlist_registry::{
    browser_private_allowlist_for, clear_browser_private_allowlist, set_browser_private_allowlist,
};

#[cfg(test)]
#[path = "browser_allowlist_tests.rs"]
mod tests;
