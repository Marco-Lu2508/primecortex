//! Real headless-Chromium fetch over the Chrome DevTools Protocol.
//!
//! `browser.fetch` spawns the locally installed Chromium
//! (`PRIMECORTEX_CHROMIUM`, a path to a Chromium/Chrome binary — no
//! download, no bundled browser) and speaks CDP over the pipe
//! transport by default (`--remote-debugging-pipe`, fds 3/4, see
//! `browser_session::pipe`; TCP port behind
//! `PRIMECORTEX_BROWSER_CDP_TRANSPORT=tcp`), navigates,
//! waits for the load event, and extracts rendered text via
//! `Runtime.evaluate` (`document.body.innerText` + `document.title`).
//! Without the env var (or with a missing binary) it returns an honest
//! `Unsupported` — never a static fetch in disguise.
//!
//! Honest limits: one page per call (fresh browser process, killed and
//! reaped after the call); no screenshots, no interaction, no cookie
//! persistence (scrubbed env + ephemeral `--user-data-dir` profile per
//! call). Rendering runs on the shared session core
//! (`browser_session::fetch_rendered_via_session`): the start URL is
//! SSRF-guarded before launch and every in-renderer request
//! (redirects, subresources) is re-decided by the CDP Fetch guard.
//! Chromium still resolves DNS itself with no pinning — a public
//! hostname resolving to a private address remains a documented
//! residual risk (see the tool description).

use super::browser_allowlist::{PrivateOriginAllowlist, resolve_browser_allowlist};
use super::browser_session::normalize_object_keys;
use super::path::truncate_middle;
use super::scrubbed_env;
use super::web_http::{guard_url_with_allowlist, parse_http_url};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Env var naming the local Chromium/Chrome binary to drive.
pub(crate) const CHROMIUM_ENV: &str = "PRIMECORTEX_CHROMIUM";
/// Env var opting a non-root user into Chromium `--no-sandbox`.
/// Intended for containers, where the container itself is the
/// sandbox boundary and Docker's default seccomp profile blocks
/// Chromium's own sandbox for non-root users (see `chromium_argv`).
pub(crate) const CHROMIUM_NO_SANDBOX_ENV: &str = "PRIMECORTEX_CHROMIUM_NO_SANDBOX";
/// Default total budget for one browser fetch (spawn + navigate + extract).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on the browser fetch budget (seconds).
const MAX_TIMEOUT_SECS: u64 = 120;
/// Textual output cap (characters), same order as `web.fetch`.
const MAX_CONTENT_CHARS: usize = 100_000;

/// Extract rendered text from a CDP `Runtime.evaluate` result value:
/// accepts the `{title, text}` object the tool requests, or a bare
/// string. Pure function so the parsing is unit-testable without a browser.
pub(crate) fn extract_rendered_text(value: &serde_json::Value) -> Option<(Option<String>, String)> {
    if let Some(text) = value.as_str() {
        return Some((None, text.to_owned()));
    }
    let text = value.get("text").and_then(serde_json::Value::as_str)?;
    let title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Some((title, text.to_owned()))
}

/// Verify that a CDP debugger WebSocket URL points strictly to loopback
/// (`127.0.0.1`, `[::1]`, or `localhost`), preventing hijacked `/json/list`
/// responses or DNS-rebinding targets from capturing the browser session.
#[must_use]
pub(crate) fn is_loopback_ws_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "ws" | "wss") {
        return false;
    }
    match url
        .host_str()
        .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
    {
        Some(ref h) if h == "localhost" => true,
        Some(ref h) => h
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => false,
    }
}

/// Parse a `/json/list` entry into its `webSocketDebuggerUrl`.
/// Pure function (unit-tested); returns `None` for non-page entries,
/// non-loopback targets, or malformed payloads instead of guessing.
pub(crate) fn page_ws_url(list: &serde_json::Value) -> Option<String> {
    let entries = list.as_array()?;
    for entry in entries {
        let kind = entry.get("type").and_then(serde_json::Value::as_str);
        let url = entry
            .get("webSocketDebuggerUrl")
            .and_then(serde_json::Value::as_str);
        if kind == Some("page")
            && let Some(url) = url
            && !url.trim().is_empty()
            && is_loopback_ws_url(url)
        {
            return Some(url.to_owned());
        }
    }
    None
}

/// `browser.fetch` — JS-rendered fetch via local headless Chromium/CDP.
///
/// The production tool is a unit struct: no `allow_private_localhost`
/// argument exists (a supplied one is ignored). Before Chromium is
/// launched, the start URL passes the same lexical SSRF guard as
/// `web.fetch` (`guard_url` with `allow_private=false`): `localhost`,
/// `.local`/`.internal` names, non-global IP literals and
/// non-80/443 ports are refused.
///
/// Honest residual DNS risk (unlike `web.fetch`, which pins DNS):
/// Chromium resolves hostnames itself, so a *public-looking* name
/// that resolves to a private/loopback address is **not** pinned.
/// Redirects, subresources and script-initiated requests inside the
/// renderer are re-checked per-request by the Fetch guard. The env
/// scrub + ephemeral profile limit what a hostile page can reach,
/// but browser.fetch is not equivalent to web.fetch's pinned posture.
pub struct BrowserFetchTool;

impl BrowserFetchTool {
    /// Test-only constructor: widens the start-URL lexical guard so
    /// loopback fixture servers can be rendered. Never wired into
    /// `builtin_registry`, unreachable from tool arguments.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn for_test_allow_private() -> BrowserFetchToolTestInner {
        BrowserFetchToolTestInner {
            allow_private: true,
        }
    }
}

/// Test-only `browser.fetch` (see [`BrowserFetchTool::for_test_allow_private`]).
#[cfg(test)]
pub(crate) struct BrowserFetchToolTestInner {
    allow_private: bool,
}

fn browser_fetch_definition() -> ToolDefinition {
    ToolDefinition {
        name: "browser.fetch".to_owned(),
        description: "Fetch a URL through a real headless Chromium (JavaScript rendering \
             via CDP) and return the rendered text (innerText + title). Requires a local \
             Chromium binary named by PRIMECORTEX_CHROMIUM; without it this tool honestly \
             returns Unsupported — use web.fetch for static pages. The start URL is \
             SSRF-guarded before launch (private/loopback hostnames and IP literals \
             and non-80/443 ports are refused); there is no tool argument to lift this (an operator may allowlist exact private origins via PRIMECORTEX_BROWSER_ALLOW_ORIGINS). \
             Every request inside the renderer (redirects and subresources \\
             included) is re-checked by the CDP Fetch SSRF guard before it \\
             proceeds. RESIDUAL RISK: Chromium resolves DNS itself and \\
             hostnames are not pinned — a public hostname resolving to a \\
             private address can still be reached by the renderer, unlike the \\
             DNS pinning of web.fetch. Chromium runs with a scrubbed environment \
             and an ephemeral per-call profile (no operator cookies/logins)."
            .to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "url": {"type": "string", "description": "http(s) URL to render in a browser."},
                "timeout_seconds": {"type": "integer", "description": "Total budget in seconds (default 30, max 120)."}
            },
            "required": ["url"],
            "additionalProperties": false
        }),
        requires_approval: false,
        mutates: false,
    }
}

/// Shared `browser.fetch` run; `allow_private` is an internal seam
/// (production `false`, `#[cfg(test)]` constructors `true`). The
/// lexical guard runs before any Chromium launch in both cases.
async fn run_browser_fetch(
    ctx: &ToolContext,
    arguments: serde_json::Value,
    allow_private: bool,
    private_allowlist: std::sync::Arc<PrivateOriginAllowlist>,
) -> Result<ToolOutput> {
    // Tolerant keys (W5 T36). Like web.fetch, unknown arguments
    // are ignored here (never honoured), so only normalise.
    let arguments = normalize_object_keys(&arguments);
    let url = super::path::required_string(&arguments, "url")?;
    let timeout_secs = super::path::optional_usize(&arguments, "timeout_seconds")?
        .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
        .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;

    let parsed = parse_http_url(&url)?;
    guard_url_with_allowlist(&parsed, allow_private, &private_allowlist)?;
    // Site permission (row B4) before any Chromium launch.
    super::browser_session::guard_browse(ctx, &url).await?;
    let target = parsed.to_string();

    let binary = configured_chromium()?;
    let budget = Duration::from_secs(timeout_secs);
    let (title, text) = tokio::time::timeout(
        budget,
        super::browser_session::fetch_rendered_via_session(
            &binary,
            &target,
            allow_private,
            budget,
            private_allowlist,
        ),
    )
    .await
    .map_err(|_| {
        PrimeCortexError::Tool(format!(
            "browser.fetch: timed out after {timeout_secs}s rendering {url}"
        ))
    })??;

    let (content, truncated) = truncate_middle(&text, MAX_CONTENT_CHARS);
    Ok(ToolOutput::ok(serde_json::json!({
        "url": target,
        "title": title,
        "content": content,
        "truncated": truncated,
        "engine": "chromium-cdp",
    })))
}

#[async_trait]
impl Tool for BrowserFetchTool {
    fn definition(&self) -> ToolDefinition {
        browser_fetch_definition()
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let private_allowlist = resolve_browser_allowlist(&[ctx.session_id.as_str()])?;
        run_browser_fetch(ctx, arguments, false, private_allowlist).await
    }
}

#[cfg(test)]
#[async_trait]
impl Tool for BrowserFetchToolTestInner {
    fn definition(&self) -> ToolDefinition {
        browser_fetch_definition()
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_browser_fetch(
            ctx,
            arguments,
            self.allow_private,
            std::sync::Arc::new(PrivateOriginAllowlist::default()),
        )
        .await
    }
}

/// Chromium binary from `PRIMECORTEX_CHROMIUM`, honestly `Unsupported`
/// when unset or pointing at a missing file.
pub(crate) fn configured_chromium() -> Result<String> {
    match std::env::var(CHROMIUM_ENV) {
        Ok(value) if !value.trim().is_empty() => {
            let path = value.trim().to_owned();
            if std::path::Path::new(&path).exists() {
                Ok(path)
            } else {
                Err(PrimeCortexError::Unsupported(format!(
                    "browser.fetch: {CHROMIUM_ENV}={path:?} does not exist; \
                     point it at a local Chromium/Chrome binary or use web.fetch"
                )))
            }
        }
        _ => Err(PrimeCortexError::Unsupported(format!(
            "browser.fetch is not configured: set {CHROMIUM_ENV} to a local \
             Chromium/Chrome binary (headless CDP rendering); use web.fetch for static pages"
        ))),
    }
}

static PROFILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Fresh per-call Chromium profile directory (under the system temp
/// dir; caller creates and later removes it). Unpredictable enough
/// (pid + counter + nanos) that a co-tenant cannot pre-plant a
/// symlink farm for the next call.
pub(crate) fn ephemeral_profile_dir() -> PathBuf {
    let seq = PROFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "primecortex-browser-{}-{seq}-{nanos}",
        std::process::id()
    ))
}

/// Chromium argv (pure; unit-tested). The `--user-data-dir` points at
/// the ephemeral per-call profile: no operator cookies, logins,
/// local storage or autofill are ever visible to (or written by)
/// the rendered page, and the profile is deleted after the call.
///
/// `--no-sandbox` is added only when running as root (effective uid
/// 0) or when the operator explicitly opted in via
/// `PRIMECORTEX_CHROMIUM_NO_SANDBOX=1`: Chromium's setuid sandbox
/// cannot engage for root, and in a container Docker's default
/// seccomp profile blocks it for non-root users too (the container
/// is the boundary there). For ordinary desktop users the sandbox
/// stays on — disabling it would strip a real isolation boundary
/// for no reason.
///
/// When `proxy` is `Some`, `--proxy-server=http://<addr>` routes
/// all Chromium TCP traffic (http/https/ws/wss) through the
/// in-process filtering proxy, and `--disable-quic` is added:
/// QUIC runs over UDP, which a TCP proxy cannot see, so leaving
/// QUIC enabled would let the renderer bypass the proxy (and its
/// connect-time IP validation) entirely. `--proxy-bypass-list=<-loopback>`
/// removes Chromium's implicit bypass rules: without it, requests to
/// `localhost`, `127.0.0.1/8`, `[::1]`, `169.254/16` (cloud metadata) and
/// `[fe80::]/10` go direct and never reach the proxy, so a hostile page
/// could open `ws://127.0.0.1:<port>` (WebSocket handshakes are not seen
/// by the CDP Fetch guard). Without a proxy none of these flags is emitted.
pub(crate) fn chromium_argv(
    binary: &str,
    port: u16,
    profile_dir: &Path,
    proxy: Option<SocketAddr>,
) -> Vec<String> {
    let mut argv = vec![
        binary.to_owned(),
        "--headless=new".to_owned(),
        "--disable-gpu".to_owned(),
    ];
    if running_as_root() || chromium_no_sandbox_opted_in() {
        argv.push("--no-sandbox".to_owned());
    }
    argv.push("--mute-audio".to_owned());
    // Puppeteer's defaults: no component updates, no background
    // networking (time sync, update pings) from an agent-driven browser.
    argv.push("--disable-background-networking".to_owned());
    argv.push("--disable-component-update".to_owned());
    argv.push(format!("--remote-debugging-port={port}"));
    argv.push("--remote-debugging-address=127.0.0.1".to_owned());
    argv.push(format!("--user-data-dir={}", profile_dir.to_string_lossy()));
    if let Some(addr) = proxy {
        argv.push(format!("--proxy-server=http://{addr}"));
        argv.push("--proxy-bypass-list=<-loopback>".to_owned());
        argv.push("--disable-quic".to_owned());
    }
    argv.push("about:blank".to_owned());
    argv
}

/// Pipe-transport argv: [`chromium_argv`] with the port flags
/// replaced by `--remote-debugging-pipe` (fds 3/4; `browser_session::pipe`).
pub(crate) fn chromium_argv_pipe(
    binary: &str,
    profile_dir: &Path,
    proxy: Option<SocketAddr>,
) -> Vec<String> {
    chromium_argv(binary, 0, profile_dir, proxy)
        .into_iter()
        .filter(|a| {
            !a.starts_with("--remote-debugging-port=")
                && !a.starts_with("--remote-debugging-address=")
        })
        .flat_map(|a| {
            if a.starts_with("--user-data-dir=") {
                vec!["--remote-debugging-pipe".to_owned(), a]
            } else {
                vec![a]
            }
        })
        .collect()
}

/// Parse a `PRIMECORTEX_CHROMIUM_NO_SANDBOX` value: only an explicit
/// yes (`1`, `true`, `yes`; trimmed, case-insensitive) opts in.
/// Unset, empty, `0`/`false`/`no` and any other value stay off, so a
/// stray or misspelled variable cannot silently strip Chromium's
/// sandbox. Pure function so the parsing is unit-testable.
pub(crate) fn chromium_no_sandbox_from_value(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        Some(v) => {
            v.eq_ignore_ascii_case("1")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
        }
        None => false,
    }
}

/// Whether the operator explicitly opted into `--no-sandbox` via
/// `PRIMECORTEX_CHROMIUM_NO_SANDBOX` (see `chromium_argv` for why
/// containers need this and desktops must not set it).
pub(crate) fn chromium_no_sandbox_opted_in() -> bool {
    chromium_no_sandbox_from_value(std::env::var(CHROMIUM_NO_SANDBOX_ENV).ok().as_deref())
}

/// Whether this process runs with effective uid 0. On Linux the
/// effective uid is parsed from `/proc/self/status` (no `unsafe`,
/// no libc call); elsewhere the answer is conservatively `false`.
pub(crate) fn running_as_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok();
        euid_is_root_from_status(status.as_deref())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Effective-uid==0 check over `/proc/self/status` content: the
/// `Uid:` line lists `real effective saved-set fsuid`, so the
/// second field decides. Missing/unparseable input is not root.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn euid_is_root_from_status(status: Option<&str>) -> bool {
    let Some(status) = status else {
        return false;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().nth(1) == Some("0");
        }
    }
    false
}

/// Environment handed to Chromium (pure-ish: reads the scrubbed
/// parent env): secret-looking and `PRIMECORTEX_*`/`DIRIGENT_*`
/// variables are stripped by [`scrubbed_env`], and `HOME` is pinned
/// to the ephemeral profile so Chromium cannot fall back to the
/// operator's real `~/.config` when the profile flag is ignored by
/// some build.
pub(crate) fn chromium_env(profile_dir: &Path) -> HashMap<String, String> {
    let mut env = scrubbed_env();
    let home = profile_dir.to_string_lossy().into_owned();
    env.insert("HOME".to_owned(), home.clone());
    env.insert("XDG_CACHE_HOME".to_owned(), format!("{home}/.cache"));
    env.insert("XDG_CONFIG_HOME".to_owned(), format!("{home}/.config"));
    env
}

/// Pick a currently-free loopback port (bind 0, read it back, drop).
pub(crate) async fn free_port() -> Result<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: bind failed: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: local_addr failed: {e}")))?
        .port();
    drop(listener);
    Ok(port)
}

/// Strict base64 decode (length must be a multiple of 4; moved here
/// from the deleted `browser_dom` stateless tools — `media.rs` is the
/// remaining caller).
pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return Err(PrimeCortexError::Tool("invalid base64 length".into()));
    }
    let val = |b: u8| -> Result<u8> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(PrimeCortexError::Tool(format!("invalid base64 byte {b}"))),
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "browser_cdp_tests.rs"]
mod tests;
