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
//! - `browser.fetch`: registered but always `Unsupported`: real
//!   browser automation (JS rendering) is planned for a later phase
//!   and must not be faked by a static fetch. The registry keeps the
//!   tool so UIs can hide/disable it based on the error kind.

use super::path::{optional_bool, optional_usize, required_string, truncate_line, truncate_middle};
use super::web_html::{extract_title, html_to_text, inline_text};
use super::web_http::{SEARCH_URL_ENV, fetch_capped, parse_http_url, redact_credentials};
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
pub struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "web.fetch".to_owned(),
            description: "Fetch an http(s) URL (GET) and return its text content. HTML is \
                 converted to plain text; other text formats pass through. Private, \
                 loopback and link-local targets are refused by default (SSRF guard) \
                 unless `allow_private_localhost` is set (intended for local tests). \
                 Responses are size-capped and redirects limited."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http(s) URL to fetch."},
                    "timeout_seconds": {"type": "integer", "description": "Request timeout in seconds (default 20, max 120)."},
                    "max_bytes": {"type": "integer", "description": "Maximum response body size in bytes (default 1048576, max 16777216); larger responses are rejected."},
                    "max_redirects": {"type": "integer", "description": "Maximum redirects to follow (default 5, max 20)."},
                    "allow_private_localhost": {"type": "boolean", "description": "Allow private/loopback/link-local targets (default false; for local tests only)."}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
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
        let allow_private = optional_bool(&arguments, "allow_private_localhost", false)?;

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
}

/// `web.search` — SearXNG-compatible search via env configuration.
pub struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "web.search".to_owned(),
            description: "Search the web via a SearXNG-compatible endpoint configured with the \
                 PRIMECORTEX_WEB_SEARCH_URL environment variable. Returns top results \
                 (title, url, snippet). Without a configured endpoint this tool honestly \
                 reports Unsupported instead of fabricating results."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query."},
                    "limit": {"type": "integer", "description": "Maximum results to return (default 5, max 20)."},
                    "timeout_seconds": {"type": "integer", "description": "Request timeout in seconds (default 20, max 120)."},
                    "allow_private_localhost": {"type": "boolean", "description": "Allow a private/loopback search endpoint (default false; for local tests only)."}
                },
                "required": ["query"],
                "additionalProperties": false
            }),
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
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
        let allow_private = optional_bool(&arguments, "allow_private_localhost", false)?;

        let endpoint = search_endpoint(&arguments)?;
        let mut url = parse_http_url(&endpoint)?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("format", "json");
            pairs.append_pair("q", &query);
        }

        let response = fetch_capped(
            url.as_str(),
            Duration::from_secs(timeout_secs as u64),
            SEARCH_MAX_BYTES,
            DEFAULT_MAX_REDIRECTS,
            allow_private,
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
}

/// `browser.fetch` — honest placeholder for the planned browser
/// automation phase. Always `Unsupported`, never a static fetch in
/// disguise: JS-rendered pages need a real browser engine.
pub struct BrowserFetchTool;

#[async_trait]
impl Tool for BrowserFetchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.fetch".to_owned(),
            description: "Fetch a URL through a real browser (JavaScript rendering). \
                 NOT YET IMPLEMENTED — always returns Unsupported; use web.fetch for \
                 static pages. UIs should hide or disable this tool until browser \
                 automation lands in a later phase."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http(s) URL to render in a browser."}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, _arguments: serde_json::Value) -> Result<ToolOutput> {
        Err(PrimeCortexError::Unsupported(
            "browser.fetch is not implemented yet: browser automation (JS rendering) \
             follows in a later phase; use web.fetch for static pages"
                .to_owned(),
        ))
    }
}

/// Search endpoint from the tool argument override, else the
/// `PRIMECORTEX_WEB_SEARCH_URL` environment variable.
fn search_endpoint(arguments: &serde_json::Value) -> Result<String> {
    if let Some(override_url) = super::path::optional_string(arguments, "endpoint")? {
        let trimmed = override_url.trim().to_owned();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    match std::env::var(SEARCH_URL_ENV) {
        Ok(value) if !value.trim().is_empty() => Ok(value.trim().to_owned()),
        _ => Err(PrimeCortexError::Unsupported(format!(
            "web.search is not configured: set {SEARCH_URL_ENV} to a \
             SearXNG-compatible endpoint (e.g. http://localhost:8080) \
             or pass an `endpoint` argument"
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
        let text = html_to_text(&html);
        let title = extract_title(&html);
        let mut rendered = text;
        if let Some(title) = title {
            if !rendered.starts_with(&title) {
                rendered = format!("{title}\n{rendered}");
            }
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
