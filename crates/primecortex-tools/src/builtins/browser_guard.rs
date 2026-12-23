//! Pure safety decisions for the browser engine: SSRF fetch verdicts,
//! irreversible-action patterns, untrusted-content framing, and
//! snapshot geometry. Everything here is deterministic and unit-tested
//! without a browser; the CDP reader task and the `browser.cua`
//! executor only apply these decisions.
//!
//! The Fetch verdicts below are defence-in-depth: proxied Chromium
//! traffic (http/https/ws/wss) is primarily connect-time IP-validated
//! by the in-process filtering proxy (`browser_proxy`), which resolves
//! and pins addresses before dialling. Fetch interception remains for
//! traffic the proxy cannot see — non-proxied schemes such as
//! `data:`/`blob:` — and for no-Chromium paths.

use super::browser_allowlist::PrivateOriginAllowlist;
use super::web_http::{guard_url, parse_http_url};

/// Verdict for one paused CDP `Fetch` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchVerdict {
    /// Let the request continue (`Fetch.continueRequest`).
    Allow,
    /// Abort the request (`Fetch.failRequest` with `Aborted`).
    Block,
}

/// SSRF verdict for one request URL, production policy
/// (`allow_private = false`): the same lexical guard the start URLs
/// get (`guard_url` over `parse_http_url`), applied per-request so
/// redirects and subresources inside Chromium are re-checked.
///
/// A URL `parse_http_url` rejects (non-http(s) schemes such as
/// `data`/`blob`, malformed input) maps to `Block` — except
/// `ws`/`wss` (TOOLS-15): the filtering proxy validates those at
/// connect time, so the verdict applies the same host guard to the
/// mapped `http`/`https` URL instead of aborting every websocket
/// handshake Chromium pauses. Private/non-standard-port websocket
/// targets still block here (defence in depth under the proxy).
///
/// Residual: this verdict alone is URL-level only, but live Chromium
/// sessions route http/https/ws/wss traffic through the filtering
/// forward proxy (`browser_proxy`), which resolves each hostname and
/// refuses the connection when any resolved address is non-global
/// before dialling a validated IP — so a public hostname resolving
/// to a private address no longer reaches the renderer. Direct-IP
/// public hosts are still allowed by policy (a literal public IP is
/// validated exactly like a resolved one). This verdict remains as
/// defence-in-depth for non-proxied schemes (`data:`/`blob:`) and
/// no-Chromium paths.
#[must_use]
pub(crate) fn fetch_verdict(url: &str) -> FetchVerdict {
    fetch_verdict_with(url, false)
}

/// [`fetch_verdict`] with an explicit private-target policy. The
/// `allow_private = true` arm exists only for the test seam
/// (`BrowserFetchTool::for_test_allow_private` rendering loopback
/// fixtures); production sessions always pass `false`.
#[must_use]
pub(crate) fn fetch_verdict_with(url: &str, allow_private: bool) -> FetchVerdict {
    if let Some(mapped) = ws_mapped_http_url(url) {
        return match parse_http_url(&mapped) {
            Ok(parsed) if guard_url(&parsed, allow_private).is_ok() => FetchVerdict::Allow,
            _ => FetchVerdict::Block,
        };
    }
    match parse_http_url(url) {
        Ok(parsed) if guard_url(&parsed, allow_private).is_ok() => FetchVerdict::Allow,
        _ => FetchVerdict::Block,
    }
}

/// Map a `ws://`/`wss://` URL onto its `http://`/`https://` policy
/// twin (TOOLS-15); `None` for every other scheme.
fn ws_mapped_http_url(url: &str) -> Option<String> {
    let lower: String = url.chars().take(6).collect::<String>().to_ascii_lowercase();
    if lower.starts_with("wss://") {
        // SAFETY-UTF8: `lower` is the first 6 chars lowercased; it can
        // only start with `wss://` when the first 6 bytes are ASCII.
        #[allow(clippy::string_slice)]
        let tail = &url[6..];
        Some(format!("https://{}", tail))
    } else if lower.starts_with("ws://") {
        // SAFETY-UTF8: as above for the 5-byte `ws://` prefix.
        #[allow(clippy::string_slice)]
        let tail = &url[5..];
        Some(format!("http://{}", tail))
    } else {
        None
    }
}

/// [`fetch_verdict`] with an explicit private-target policy and
/// the session's exact-origin allowlist: a request whose origin
/// matches an allowlisted `scheme://host:port` is allowed even
/// under the production policy, every other private/loopback
/// target (another port, `localhost` vs `127.0.0.1` mismatch, a
/// redirect into a different private origin) follows the normal
/// verdict. The `allow_private = true` arm remains the test seam
/// (`BrowserFetchTool::for_test_allow_private` rendering loopback
/// fixtures); production sessions pass `false`.
#[must_use]
pub(crate) fn fetch_verdict_for(
    url: &str,
    allow_private: bool,
    allowlist: &PrivateOriginAllowlist,
) -> FetchVerdict {
    if let Ok(parsed) = parse_http_url(url)
        && allowlist.allows_url(&parsed)
    {
        return FetchVerdict::Allow;
    }
    // ws/wss: the mapped http(s) twin consults the same allowlist.
    if let Some(mapped) = ws_mapped_http_url(url)
        && let Ok(parsed) = parse_http_url(&mapped)
        && allowlist.allows_url(&parsed)
    {
        return FetchVerdict::Allow;
    }
    if allow_private {
        fetch_verdict_with(url, true)
    } else {
        fetch_verdict(url)
    }
}

/// Label substrings (lowercase) marking a click/submit target as
/// irreversible (row B6): submitting data, buying, changing
/// permissions, deleting, sending, publishing or granting. Matched
/// case-insensitively as substrings of the resolved element's
/// accessible name/value, so e.g. "Senden" matches "send".
pub(crate) const IRREVERSIBLE_PATTERNS: &[&str] = &[
    "submit",
    "pay",
    "complete purchase",
    "place order",
    "buy now",
    "checkout",
    "delete",
    "remove permanently",
    "send",
    "publish",
    "grant",
    "allow access",
    "change permissions",
];

/// Whether `label` names an irreversible action (see
/// [`IRREVERSIBLE_PATTERNS`]).
#[must_use]
pub(crate) fn is_irreversible_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    IRREVERSIBLE_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Executor decision for one click/submit action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionGate {
    /// Execute the action.
    Execute,
    /// Do not execute; report `needs_confirmation` for this action
    /// and halt the batch.
    NeedsConfirmation,
}

/// Gate one click/submit action by its resolved target label.
#[must_use]
pub(crate) fn gate_click(label: &str) -> ActionGate {
    if is_irreversible_label(label) {
        ActionGate::NeedsConfirmation
    } else {
        ActionGate::Execute
    }
}

/// Batch-halt entries for actions after a halted index: each later
/// action is reported `not_executed` without running (stop-on-first-
/// error / stop-on-gate batch semantics).
#[must_use]
pub(crate) fn not_executed_entries(actions: &[serde_json::Value]) -> Vec<serde_json::Value> {
    actions
        .iter()
        .map(|act| {
            let kind = act
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            serde_json::json!({"type": kind, "status": "not_executed"})
        })
        .collect()
}

/// Strip control characters from page-controlled text before it is
/// returned to the model (untrusted framing). `\n` and `\t` survive:
/// `innerText` layout and AX indentation depend on them; every other
/// C0/C1-style control (including ESC) is dropped.
#[must_use]
pub(crate) fn strip_control_chars(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

/// Convert a `DOM.getBoxModel` content quad
/// (`[x1,y1,x2,y2,x3,y3,x4,y4]`, CSS px) to `[x, y, w, h]`.
/// Returns `None` for short/non-finite input instead of guessing.
#[must_use]
pub(crate) fn box_from_content_quad(coords: &[f64]) -> Option<[f64; 4]> {
    if coords.len() < 8 || coords[..8].iter().any(|v| !v.is_finite()) {
        return None;
    }
    let (mut min_x, mut min_y) = (f64::MAX, f64::MAX);
    let (mut max_x, mut max_y) = (f64::MIN, f64::MIN);
    for i in 0..4 {
        min_x = min_x.min(coords[2 * i]);
        max_x = max_x.max(coords[2 * i]);
        min_y = min_y.min(coords[2 * i + 1]);
        max_y = max_y.max(coords[2 * i + 1]);
    }
    Some([min_x, min_y, max_x - min_x, max_y - min_y])
}

#[cfg(test)]
#[path = "browser_guard_tests.rs"]
mod tests;
