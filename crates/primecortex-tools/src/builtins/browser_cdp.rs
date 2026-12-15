//! Real headless-Chromium fetch over the Chrome DevTools Protocol.
//!
//! `browser.fetch` spawns the locally installed Chromium
//! (`PRIMECORTEX_CHROMIUM`, a path to a Chromium/Chrome binary — no
//! download, no bundled browser) with `--headless --remote-debugging-port`,
//! speaks CDP over a loopback WebSocket (`tokio-tungstenite`), navigates,
//! waits for the load event, and extracts rendered text via
//! `Runtime.evaluate` (`document.body.innerText` + `document.title`).
//! Without the env var (or with a missing binary) it returns an honest
//! `Unsupported` — never a static fetch in disguise.
//!
//! Honest limits: one page per call (fresh browser process, killed and
//! reaped after the call); no screenshots, no interaction, no cookie
//! persistence (scrubbed env + ephemeral `--user-data-dir` profile per
//! call). The start URL is SSRF-guarded before launch, but Chromium
//! resolves DNS itself and browser-internal redirects/subresources
//! are **not** re-guarded or pinned like `web.fetch` — a public
//! hostname resolving to a private address remains a documented
//! residual risk (see the tool description).

use super::path::truncate_middle;
use super::scrubbed_env;
use super::web_http::{guard_url, parse_http_url};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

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

/// Parse a `/json/list` entry into its `webSocketDebuggerUrl`.
/// Pure function (unit-tested); returns `None` for non-page entries or
/// malformed payloads instead of guessing.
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
/// that resolves to a private/loopback address, and any redirect,
/// subresource or script-initiated request inside the renderer,
/// are **not** re-checked. The env scrub + ephemeral profile below
/// limit what a hostile page can reach, but browser.fetch is not
/// equivalent to web.fetch's pinned SSRF posture.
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
             and non-80/443 ports are refused); there is no argument to lift this. \
             RESIDUAL RISK: Chromium resolves DNS itself and redirects/subresources \
             inside the page are not re-guarded — a public hostname resolving to a \
             private address can still be reached by the renderer, unlike the \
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
    arguments: serde_json::Value,
    allow_private: bool,
) -> Result<ToolOutput> {
    let url = super::path::required_string(&arguments, "url")?;
    let timeout_secs = super::path::optional_usize(&arguments, "timeout_seconds")?
        .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
        .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;

    let parsed = parse_http_url(&url)?;
    guard_url(&parsed, allow_private)?;
    let target = parsed.to_string();

    let binary = configured_chromium()?;
    let budget = Duration::from_secs(timeout_secs);
    let rendered = tokio::time::timeout(budget, fetch_rendered(&binary, &target, budget))
        .await
        .map_err(|_| {
            PrimeCortexError::Tool(format!(
                "browser.fetch: timed out after {timeout_secs}s rendering {url}"
            ))
        })??;

    let (content, truncated) = truncate_middle(&rendered.text, MAX_CONTENT_CHARS);
    Ok(ToolOutput::ok(serde_json::json!({
        "url": target,
        "title": rendered.title,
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

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_browser_fetch(arguments, false).await
    }
}

#[cfg(test)]
#[async_trait]
impl Tool for BrowserFetchToolTestInner {
    fn definition(&self) -> ToolDefinition {
        browser_fetch_definition()
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_browser_fetch(arguments, self.allow_private).await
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

struct Rendered {
    title: Option<String>,
    text: String,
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
pub(crate) fn chromium_argv(binary: &str, port: u16, profile_dir: &Path) -> Vec<String> {
    let mut argv = vec![
        binary.to_owned(),
        "--headless=new".to_owned(),
        "--disable-gpu".to_owned(),
    ];
    if running_as_root() || chromium_no_sandbox_opted_in() {
        argv.push("--no-sandbox".to_owned());
    }
    argv.push("--mute-audio".to_owned());
    argv.push(format!("--remote-debugging-port={port}"));
    argv.push("--remote-debugging-address=127.0.0.1".to_owned());
    argv.push(format!("--user-data-dir={}", profile_dir.to_string_lossy()));
    argv.push("about:blank".to_owned());
    argv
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

/// Spawn Chromium headless on a free loopback debugging port, discover
/// the page target, navigate, wait for load, extract text, and kill +
/// reap the browser process (always, via the guard below). The
/// browser gets a scrubbed environment and an ephemeral per-call
/// profile that is removed afterwards.
async fn fetch_rendered(binary: &str, target: &str, budget: Duration) -> Result<Rendered> {
    let port = free_port().await?;
    let profile_dir = ephemeral_profile_dir();
    tokio::fs::create_dir_all(&profile_dir).await.map_err(|e| {
        PrimeCortexError::Tool(format!("browser.fetch: create ephemeral profile: {e}"))
    })?;
    let argv = chromium_argv(binary, port, &profile_dir);
    let mut cmd = tokio::process::Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env_clear()
        .kill_on_drop(true);
    for (key, value) in chromium_env(&profile_dir) {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().map_err(|e| {
        PrimeCortexError::Tool(format!("browser.fetch: cannot spawn {binary:?}: {e}"))
    })?;

    let result = render_over_cdp(port, target, budget).await;
    let _ = child.kill().await;
    let _ = child.wait().await; // reap: no zombie Chromium
    let _ = tokio::fs::remove_dir_all(&profile_dir).await;
    result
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

/// Poll `http://127.0.0.1:<port>/json/list` until the page target appears.
pub(crate) async fn discover_page(port: u16, budget: Duration) -> Result<String> {
    let deadline = std::time::Instant::now() + budget;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: http client: {e}")))?;
    loop {
        let url = format!("http://127.0.0.1:{port}/json/list");
        if let Ok(resp) = client.get(&url).send().await
            && resp.status().is_success()
            && let Ok(list) = resp.json::<serde_json::Value>().await
            && let Some(ws) = page_ws_url(&list)
            // Only trust a debugger URL on the exact loopback port we
            // launched Chromium on (guards the free-port race where a
            // co-tenant binds the freed port first).
            && ws.starts_with(&format!("ws://127.0.0.1:{port}/"))
        {
            return Ok(ws);
        }
        if std::time::Instant::now() >= deadline {
            return Err(PrimeCortexError::Tool(
                "browser.fetch: Chromium debugging endpoint never answered".to_owned(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// One CDP session: enable Page/Runtime, navigate, await Page.loadEventFired
/// (or fall back to evaluating after a short settle), extract text.
async fn render_over_cdp(port: u16, target: &str, budget: Duration) -> Result<Rendered> {
    let ws_url = discover_page(port, budget).await?;
    let (mut socket, _) = tokio_tungstenite::connect_async(ws_url.as_str())
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: CDP connect failed: {e}")))?;

    let mut next_id: i64 = 0;
    let mut call = |method: &str, params: serde_json::Value| {
        next_id += 1;
        let frame = serde_json::json!({"id": next_id, "method": method, "params": params});
        (next_id, frame.to_string())
    };

    // Await one response by id, skipping events; bounded by budget.
    async fn await_id<S>(socket: &mut S, want: i64, budget: Duration) -> Result<serde_json::Value>
    where
        S: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
            + Unpin,
    {
        let deadline = std::time::Instant::now() + budget;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(PrimeCortexError::Tool(
                    "browser.fetch: CDP call timed out".to_owned(),
                ));
            }
            match tokio::time::timeout(remaining, socket.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let value: serde_json::Value = match serde_json::from_str(text.as_ref()) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if value.get("id").and_then(serde_json::Value::as_i64) == Some(want) {
                        if let Some(err) = value.get("error") {
                            return Err(PrimeCortexError::Tool(format!(
                                "browser.fetch: CDP error: {err}"
                            )));
                        }
                        return Ok(value
                            .get("result")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null));
                    }
                    // Events (Page.loadEventFired etc.) are skipped here;
                    // the caller waits for load separately.
                }
                Ok(Some(Ok(_))) => continue,
                Ok(Some(Err(e))) => {
                    return Err(PrimeCortexError::Tool(format!(
                        "browser.fetch: CDP socket error: {e}"
                    )));
                }
                Ok(None) => {
                    return Err(PrimeCortexError::Tool(
                        "browser.fetch: CDP socket closed".to_owned(),
                    ));
                }
                Err(_) => {
                    return Err(PrimeCortexError::Tool(
                        "browser.fetch: CDP call timed out".to_owned(),
                    ));
                }
            }
        }
    }

    for (method, params) in [
        ("Page.enable", serde_json::json!({})),
        ("Runtime.enable", serde_json::json!({})),
    ] {
        let (id, frame) = call(method, params);
        socket
            .send(Message::Text(frame.into()))
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: CDP send: {e}")))?;
        let _ = await_id(&mut socket, id, budget).await?;
    }

    // Navigate, then wait (bounded) for the load event or settle delay.
    let (nav_id, frame) = call("Page.navigate", serde_json::json!({"url": target}));
    socket
        .send(Message::Text(frame.into()))
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: score send: {e}")))?;
    let nav = await_id(&mut socket, nav_id, budget).await?;
    if let Some(err_text) = nav.get("errorText").and_then(serde_json::Value::as_str)
        && !err_text.is_empty()
    {
        return Err(PrimeCortexError::Tool(format!(
            "browser.fetch: navigation failed: {err_text}"
        )));
    }
    wait_for_load(&mut socket, Duration::from_secs(10)).await;

    let expression = "(() => ({title: document.title || '', \
         text: (document.body ? document.body.innerText : '')}))()";
    let (eval_id, frame) = call(
        "Runtime.evaluate",
        serde_json::json!({
            "expression": expression,
            "returnByValue": true,
        }),
    );
    socket
        .send(Message::Text(frame.into()))
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser.fetch: CDP send: {e}")))?;
    let result = await_id(&mut socket, eval_id, budget).await?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let (title, text) = extract_rendered_text(&value).ok_or_else(|| {
        PrimeCortexError::Tool(
            "browser.fetch: Runtime.evaluate returned no rendered text".to_owned(),
        )
    })?;
    let _ = socket.send(Message::Close(None)).await;
    Ok(Rendered { title, text })
}

/// Drain events until `Page.loadEventFired` or the budget expires
/// (whichever comes first). Never hangs the fetch: timeout is fine,
/// the subsequent evaluate still runs on whatever rendered.
pub(crate) async fn wait_for_load<S>(socket: &mut S, budget: Duration)
where
    S: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
{
    let deadline = std::time::Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        match tokio::time::timeout(remaining, socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if text.as_str().contains("Page.loadEventFired") {
                    return;
                }
            }
            Ok(Some(Ok(_))) => continue,
            _ => return,
        }
    }
}

#[cfg(test)]
#[path = "browser_cdp_tests.rs"]
mod tests;
