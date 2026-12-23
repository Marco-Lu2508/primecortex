//! `web.fetch`, `web.search` and the `browser.fetch` placeholder.
//!
//! - `web.fetch`: plain HTTP(S) GET via [`super::web_http`] (SSRF
//!   guard, redirect limit, size cap, timeout). HTML responses are
//!   reduced to text by [`super::web_html`]; other text-like content
//!   types pass through as UTF-8 text. Everything else is reported,
//!   never dumped raw into the model context.
//! - `web.search`: queries a SearXNG-compatible endpoint configured
//!   via the `PRIMECORTEX_WEB_SEARCH_URL` environment variable
//!   (`?format=json&q=…`). Without a configured endpoint it returns
//!   an honest `Unsupported` error — never fabricated results.
//! - `browser.fetch` lives in [`super::browser_cdp`]: real JS rendering
//!   via a locally configured headless Chromium (CDP), honest
//!   `Unsupported` without `PRIMECORTEX_CHROMIUM`.

use super::path::{optional_usize, required_string, truncate_line, truncate_middle};
use super::web_html::{extract_title, html_to_markdown, html_to_text, inline_text};
use super::web_http::{
    AllowedEndpoint, SEARCH_URL_ENV, fetch_capped, fetch_capped_for_endpoint, parse_http_url,
    redact_credentials,
};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::time::Duration;

/// Default timeout for `web.fetch` / `web.search` (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 20;
/// Hard cap on a web request timeout (seconds).
const MAX_TIMEOUT_SECS: u64 = 120;
/// Default size cap for `web.fetch` bodies (1 MiB).
const DEFAULT_MAX_BYTES: usize = 1_048_576;
/// Hard cap on a `web.fetch` body (16 MiB).
const MAX_MAX_BYTES: usize = 16 * 1_048_576;
/// Default redirect limit for `web.fetch`.
const DEFAULT_MAX_REDIRECTS: usize = 5;
/// Hard cap on redirects followed by `web.fetch`.
const MAX_REDIRECTS: usize = 20;
/// Default number of search results returned.
const DEFAULT_SEARCH_LIMIT: usize = 5;
/// Hard cap on search results returned.
const MAX_SEARCH_LIMIT: usize = 20;
/// Cap on per-result snippet length (characters).
const MAX_SNIPPET_CHARS: usize = 500;
/// Cap on the server-side search request body (endpoint is trusted
/// config, but a hostile endpoint must not flood memory).
const SEARCH_MAX_BYTES: usize = DEFAULT_MAX_BYTES;
/// Textual output cap for `web.fetch` (characters).
const MAX_CONTENT_CHARS: usize = 100_000;

/// `web.fetch` — fetch an http(s) URL and return its text content.
///
/// The production tool is a unit struct with no knobs: the SSRF
/// guard always applies. In particular an `allow_private_localhost`
/// tool argument is **ignored** (it is not in the schema either) —
/// widening the guard is an operator/test decision, never a
/// model-controlled one. Tests that need loopback fixtures use the
/// `#[cfg(test)]` constructor below, which is not reachable from
/// tool arguments or the registry.
pub struct WebFetchTool;

impl WebFetchTool {
    /// Test-only constructor: allows private/loopback targets so
    /// loopback fixture servers can be fetched. Never wired into
    /// `builtin_registry` and unreachable from tool arguments.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test_allow_private() -> WebFetchToolTestInner {
        WebFetchToolTestInner {
            allow_private: true,
        }
    }
}

/// Test-only `web.fetch` with the SSRF guard widened (see
/// [`WebFetchTool::for_test_allow_private`]).
#[cfg(test)]
pub(crate) struct WebFetchToolTestInner {
    allow_private: bool,
}

fn web_fetch_definition() -> ToolDefinition {
    ToolDefinition {
        name: "web.fetch".to_owned(),
        description: "Fetch an http(s) URL (GET) and return its text content. HTML is \
             converted to plain text; other text formats pass through. Private, \
             loopback and link-local targets are refused (SSRF guard with DNS \
             pinning, ports 80/443 only) — there is no argument to lift this. \
             Responses are size-capped and redirects limited."
            .to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "http(s) URL to fetch."},
                "timeout_seconds": {"type": "integer", "description": "Request timeout in seconds (default 20, max 120)."},
                "max_bytes": {"type": "integer", "description": "Maximum response body size in bytes (default 1048576, max 16777216); larger responses are rejected."},
                "max_redirects": {"type": "integer", "description": "Maximum redirects to follow (default 5, max 20)."}
            },
            "required": ["url"],
            "additionalProperties": false
        }),
        requires_approval: false,
        mutates: false,
    }
}

/// Shared `web.fetch` run; `allow_private` comes from the chat's access
/// mode (or a test constructor). Tool arguments are never consulted for it — a model
/// supplied `allow_private_localhost` argument is simply ignored.
async fn run_web_fetch(arguments: serde_json::Value, allow_private: bool) -> Result<ToolOutput> {
    let url = required_string(&arguments, "url")?;
    let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
        .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
        .clamp(1, MAX_TIMEOUT_SECS as usize);
    let max_bytes = optional_usize(&arguments, "max_bytes")?
        .unwrap_or(DEFAULT_MAX_BYTES)
        .clamp(1, MAX_MAX_BYTES);
    let max_redirects = optional_usize(&arguments, "max_redirects")?
        .unwrap_or(DEFAULT_MAX_REDIRECTS)
        .min(MAX_REDIRECTS);

    let response = fetch_capped(
        &url,
        Duration::from_secs(timeout_secs as u64),
        max_bytes,
        max_redirects,
        allow_private,
    )
    .await?;

    let content_type = response.content_type.clone();
    let (text, extracted_as) = render_body(&response.body, content_type.as_deref())?;
    let (content, truncated) = truncate_middle(&text, MAX_CONTENT_CHARS);
    Ok(ToolOutput::ok(serde_json::json!({
        "url": response.final_url,
        "status": response.status,
        "content_type": content_type,
        "extracted_as": extracted_as,
        "content": content,
        "truncated": truncated,
    })))
}

#[async_trait]
impl Tool for WebFetchTool {
    fn definition(&self) -> ToolDefinition {
        web_fetch_definition()
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        // Full access includes the user's own network.
        let allow_private = super::browser_session::is_full_access(&ctx.session_id);
        run_web_fetch(arguments, allow_private).await
    }
}

#[cfg(test)]
#[async_trait]
impl Tool for WebFetchToolTestInner {
    fn definition(&self) -> ToolDefinition {
        web_fetch_definition()
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_web_fetch(arguments, self.allow_private).await
    }
}

/// `web.search` — SearXNG-compatible search via env configuration.
///
/// The endpoint comes **only** from `$PRIMECORTEX_WEB_SEARCH_URL`
/// (operator configuration). There is no `endpoint` tool argument
/// and no `allow_private_localhost` argument — both are ignored if
/// supplied; without the env var the tool honestly returns
/// `Unsupported`. The configured endpoint's exact host:port is
/// allowed through the SSRF guard explicitly (operator choice, e.g.
/// a LAN SearXNG on a non-standard port); redirects to any other
/// target stay guarded. Loopback fixture tests use the `#[cfg(test)]`
/// constructor, which pins an endpoint internally.
pub struct WebSearchTool;

impl WebSearchTool {
    /// Test-only constructor: pins `endpoint` internally and allows
    /// private/loopback targets (loopback fixture servers). Never
    /// wired into `builtin_registry`, unreachable from tool arguments.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test_endpoint(endpoint: impl Into<String>) -> WebSearchToolTestInner {
        WebSearchToolTestInner {
            allow_private: true,
            endpoint_override: Some(endpoint.into()),
        }
    }
}

/// Test-only `web.search` (see [`WebSearchTool::for_test_endpoint`]).
#[cfg(test)]
pub(crate) struct WebSearchToolTestInner {
    allow_private: bool,
    endpoint_override: Option<String>,
}

fn web_search_definition() -> ToolDefinition {
    ToolDefinition {
        name: "web.search".to_owned(),
        description: "Search the web via a SearXNG-compatible endpoint configured with the \
             PRIMECORTEX_WEB_SEARCH_URL environment variable. Returns top results \
             (title, url, snippet). Without a configured endpoint this tool honestly \
             reports Unsupported instead of fabricating results; the endpoint cannot \
             be set or widened via tool arguments."
            .to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query."},
                "limit": {"type": "integer", "description": "Maximum results to return (default 5, max 20)."},
                "timeout_seconds": {"type": "integer", "description": "Request timeout in seconds (default 20, max 120)."}
            },
            "required": ["query"],
            "additionalProperties": false
        }),
        requires_approval: false,
        mutates: false,
    }
}

/// Shared `web.search` run. `endpoint_override` is an internal
/// `#[cfg(test)]`-only seam; production passes `None` and the
/// endpoint comes from the environment alone (`endpoint` /
/// `allow_private_localhost` tool arguments are ignored).
async fn run_web_search(
    arguments: serde_json::Value,
    allow_private: bool,
    endpoint_override: Option<String>,
) -> Result<ToolOutput> {
    let query = required_string(&arguments, "query")?;
    if query.trim().is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "web.search `query` must not be empty".to_owned(),
        ));
    }
    let limit = optional_usize(&arguments, "limit")?
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);
    let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
        .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
        .clamp(1, MAX_TIMEOUT_SECS as usize);

    let endpoint_from_env = !matches!(
        &endpoint_override,
        Some(ep) if !ep.trim().is_empty()
    );
    let endpoint = match endpoint_override {
        Some(ep) if !ep.trim().is_empty() => ep.trim().to_owned(),
        _ => search_endpoint_from_env()?,
    };
    let mut url = parse_http_url(&endpoint)?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("format", "json");
        pairs.append_pair("q", &query);
    }
    // The operator-configured endpoint is allowed explicitly at its
    // exact host:port even when private/non-standard (a documented
    // local/LAN SearXNG); every other target keeps the full guard.
    let allowed = if endpoint_from_env && !allow_private {
        AllowedEndpoint::from_url(&url)
    } else {
        None
    };

    let response = fetch_capped_for_endpoint(
        url.as_str(),
        Duration::from_secs(timeout_secs as u64),
        SEARCH_MAX_BYTES,
        DEFAULT_MAX_REDIRECTS,
        allow_private,
        allowed,
    )
    .await?;
    if response.status != 200 {
        return Err(PrimeCortexError::Tool(format!(
            "web.search: endpoint {} returned HTTP {}",
            redact_credentials(&url),
            response.status
        )));
    }
    let parsed: serde_json::Value = serde_json::from_slice(&response.body).map_err(|e| {
        PrimeCortexError::Tool(format!(
            "web.search: endpoint {} returned invalid JSON: {e}",
            redact_credentials(&url)
        ))
    })?;
    let results = extract_results(&parsed, limit);
    Ok(ToolOutput::ok(serde_json::json!({
        "query": query,
        "results": results,
    })))
}

#[async_trait]
impl Tool for WebSearchTool {
    fn definition(&self) -> ToolDefinition {
        web_search_definition()
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_web_search(arguments, false, None).await
    }
}

#[cfg(test)]
#[async_trait]
impl Tool for WebSearchToolTestInner {
    fn definition(&self) -> ToolDefinition {
        web_search_definition()
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_web_search(
            arguments,
            self.allow_private,
            self.endpoint_override.clone(),
        )
        .await
    }
}

/// Search endpoint from the `PRIMECORTEX_WEB_SEARCH_URL` environment
/// variable only. Unset/empty is honest `Unsupported` — there is no
/// tool-argument fallback.
fn search_endpoint_from_env() -> Result<String> {
    match std::env::var(SEARCH_URL_ENV) {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
        _ => Err(PrimeCortexError::Unsupported(format!(
            "web.search is not configured: set {SEARCH_URL_ENV} to a \
             SearXNG-compatible endpoint (e.g. http://localhost:8080). \
             The endpoint cannot be supplied as a tool argument."
        ))),
    }
}

/// Turn a fetched body into `(text, kind)` according to its content
/// type. HTML (by header, or by sniffing when the header is missing/
/// generic) goes through the text extractor; other textual types
/// pass through as lossy UTF-8; binary bodies are refused with a
/// clear message instead of garbage.
fn render_body(body: &[u8], content_type: Option<&str>) -> Result<(String, &'static str)> {
    let mime = content_type
        .map(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    let is_html = mime == "text/html" || mime == "application/xhtml+xml";
    if is_html || (mime.is_empty() || mime == "application/octet-stream") && looks_like_html(body) {
        let html = String::from_utf8_lossy(body).into_owned();
        let text = html_to_markdown(&html);
        let title = extract_title(&html);
        let _ = html_to_text("");
        let mut rendered = text;
        if let Some(title) = title
            && !rendered.starts_with(&title)
        {
            rendered = format!("{title}\n{rendered}");
        }
        return Ok((rendered, "html_text"));
    }
    if is_textual_mime(&mime) || mime.is_empty() {
        return Ok((String::from_utf8_lossy(body).into_owned(), "text"));
    }
    Err(PrimeCortexError::Tool(format!(
        "web.fetch: refusing to return non-textual content (content_type: {})",
        content_type.unwrap_or("(none)")
    )))
}

/// Whether the body starts like an HTML document (used only when the
/// server sent no usable content type).
fn looks_like_html(body: &[u8]) -> bool {
    let head: String = body
        .iter()
        .take(512)
        .map(|b| b.to_ascii_lowercase())
        .collect::<Vec<u8>>()
        .iter()
        .map(|b| *b as char)
        .collect();
    let trimmed = head.trim_start();
    trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
        || trimmed.starts_with("<head")
        || trimmed.starts_with("<body")
}

/// Whether `mime` names a textual format safe to show as text.
fn is_textual_mime(mime: &str) -> bool {
    mime.starts_with("text/")
        || mime == "application/json"
        || mime == "application/xml"
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || mime == "application/javascript"
        || mime == "application/x-javascript"
}

/// Extract capped `[{title, url, snippet}]` from a SearXNG JSON body.
/// Entries missing a usable URL are skipped; title/snippet are
/// cleaned of any inline markup the endpoint returned.
fn extract_results(parsed: &serde_json::Value, limit: usize) -> Vec<serde_json::Value> {
    let mut results = Vec::new();
    let Some(items) = parsed.get("results").and_then(serde_json::Value::as_array) else {
        return results;
    };
    for item in items {
        if results.len() >= limit {
            break;
        }
        let Some(url) = item.get("url").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if url.trim().is_empty() {
            continue;
        }
        let title = item
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(inline_text)
            .unwrap_or_default();
        let snippet = item
            .get("content")
            .and_then(serde_json::Value::as_str)
            .map(inline_text)
            .unwrap_or_default();
        results.push(serde_json::json!({
            "title": title,
            "url": url,
            "snippet": truncate_line(&snippet, MAX_SNIPPET_CHARS),
        }));
    }
    results
}

#[cfg(test)]
#[path = "web_tests.rs"]
mod tests;
