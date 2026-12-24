//! Desktop-shell browser backend: the agent drives tabs of the
//! browser built into the desktop app instead of launching its own
//! Chromium.
//!
//! The shell owns the tabs. It exports three variables to this
//! process: the loopback CDP port of its browser environment, the
//! port of its control listener and the control token. The control
//! channel is one JSON line per connection (`open`, `list`,
//! `activate`, `close`); page automation runs over plain CDP.
//!
//! Isolation: agent sessions get their own cookie profile, so the
//! approval-free tools never see the user's logins. The user's own
//! profile ([`USER_PROFILE`]) is reachable only through the
//! approval-gated `browser.open_profile`, and tab operations are
//! limited to the session's profile.
use super::*;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

/// Loopback CDP port of the shell's browser environment.
pub(crate) const NATIVE_CDP_PORT_ENV: &str = "PRIMECORTEX_NATIVE_BROWSER_CDP_PORT";
/// Loopback port of the shell's tab control listener.
pub(crate) const NATIVE_CONTROL_PORT_ENV: &str = "PRIMECORTEX_NATIVE_BROWSER_CONTROL_PORT";
/// Control token (the name marks it as secret for env scrubbing).
pub(crate) const NATIVE_TOKEN_ENV: &str = "PRIMECORTEX_NATIVE_BROWSER_TOKEN";
/// Private profile of the shared agent session.
pub(crate) const AGENT_PROFILE: &str = "agent";

/// Connection data of the shell's browser.
#[derive(Clone)]
pub(crate) struct NativeBrowser {
    pub(crate) cdp_port: u16,
    pub(crate) control_port: u16,
    pub(crate) token: String,
}

/// Shell-owned tab binding of a session.
#[derive(Clone)]
pub(crate) struct NativeTab {
    pub(crate) shell: NativeBrowser,
    pub(crate) profile: String,
    /// `false` for private agent profiles.
    pub(crate) persistent: bool,
}

/// One shell tab as reported by the control channel.
#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct NativeTabInfo {
    pub(crate) target_id: String,
    pub(crate) profile: String,
    #[serde(default)]
    pub(crate) title: String,
    #[serde(default)]
    pub(crate) url: String,
    /// The tab the user sees.
    #[serde(default)]
    pub(crate) active: bool,
}

/// Parse the three env values (pure; unit-tested).
pub(crate) fn native_browser_from(
    cdp: Option<&str>,
    control: Option<&str>,
    token: Option<&str>,
) -> Option<NativeBrowser> {
    let port = |v: Option<&str>| v?.trim().parse::<u16>().ok().filter(|p| *p != 0);
    let token = token?.trim();
    if token.len() < 16 {
        return None;
    }
    Some(NativeBrowser {
        cdp_port: port(cdp)?,
        control_port: port(control)?,
        token: token.to_owned(),
    })
}

/// The shell's browser, when this process was started by the
/// desktop app.
pub(crate) fn native_browser() -> Option<NativeBrowser> {
    let var = |k: &str| std::env::var(k).ok();
    native_browser_from(
        var(NATIVE_CDP_PORT_ENV).as_deref(),
        var(NATIVE_CONTROL_PORT_ENV).as_deref(),
        var(NATIVE_TOKEN_ENV).as_deref(),
    )
}

/// Whether this process belongs to the desktop app.
#[must_use]
pub fn desktop_app_available() -> bool {
    native_browser().is_some()
}

/// How long the app may take for a request without a question.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);

/// Send one request to the desktop app's control channel.
pub async fn desktop_app_request(body: serde_json::Value) -> Result<serde_json::Value> {
    desktop_app_request_within(body, REQUEST_LIMIT).await
}

/// The same for questions the user has to answer first.
pub async fn desktop_app_request_within(
    body: serde_json::Value,
    limit: Duration,
) -> Result<serde_json::Value> {
    match native_browser() {
        Some(shell) => shell.request_within(body, limit).await,
        None => Err(PrimeCortexError::Unsupported(
            "only available in the desktop app".into(),
        )),
    }
}

/// Profile for an isolated agent session: stable per session key,
/// never equal to [`USER_PROFILE`] or [`AGENT_PROFILE`].
pub(crate) fn isolated_profile(key: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let hash = Sha256::digest(key.as_bytes());
    let hex: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    format!("agent-{hex}")
}

impl NativeBrowser {
    /// One control request; `Err` carries the shell's message.
    pub(crate) async fn request(&self, body: serde_json::Value) -> Result<serde_json::Value> {
        self.request_within(body, REQUEST_LIMIT).await
    }

    async fn request_within(
        &self,
        mut body: serde_json::Value,
        limit: Duration,
    ) -> Result<serde_json::Value> {
        body["token"] = serde_json::json!(self.token);
        let port = self.control_port;
        let exchange = async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
            stream.write_all(format!("{body}\n").as_bytes()).await?;
            let mut line = String::new();
            tokio::io::BufReader::new(stream)
                .read_line(&mut line)
                .await?;
            Ok::<String, std::io::Error>(line)
        };
        let line = tokio::time::timeout(limit, exchange)
            .await
            .map_err(|_| PrimeCortexError::Tool("the desktop app did not answer in time".into()))?
            .map_err(|e| PrimeCortexError::Tool(format!("desktop browser unreachable: {e}")))?;
        let reply: serde_json::Value = serde_json::from_str(line.trim())
            .map_err(|e| PrimeCortexError::Tool(format!("desktop browser reply: {e}")))?;
        if reply["ok"].as_bool() == Some(true) {
            Ok(reply)
        } else {
            Err(PrimeCortexError::Tool(format!(
                "desktop browser: {}",
                reply["error"].as_str().unwrap_or("request failed")
            )))
        }
    }

    /// Open a tab in `profile` and return its CDP target id.
    /// It comes to the front when the user is looking at `chat`.
    pub(crate) async fn open_tab(
        &self,
        profile: &str,
        private: bool,
        chat: &str,
    ) -> Result<String> {
        let reply = self
            .request(serde_json::json!({
                "op": "open", "profile": profile, "private": private, "chat": chat,
            }))
            .await?;
        reply["target_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| PrimeCortexError::Tool("desktop browser returned no tab id".into()))
    }

    /// Tabs of `profile` only.
    pub(crate) async fn tabs(&self, profile: &str) -> Result<Vec<NativeTabInfo>> {
        let reply = self.request(serde_json::json!({ "op": "list" })).await?;
        let all: Vec<NativeTabInfo> = serde_json::from_value(reply["tabs"].clone())
            .map_err(|e| PrimeCortexError::Tool(format!("desktop browser tabs: {e}")))?;
        Ok(all.into_iter().filter(|t| t.profile == profile).collect())
    }

    /// Run an expression in the tab the user sees and return its value.
    /// The connection lives for this one call, so nothing is changed in
    /// the user's tab.
    pub(crate) async fn eval_in_front(&self, expression: &str) -> Result<serde_json::Value> {
        use futures::{SinkExt as _, StreamExt as _};
        use tokio_tungstenite::tungstenite::Message;
        let failed = |e: String| PrimeCortexError::Tool(format!("desktop browser tab: {e}"));
        let reply = self.request(serde_json::json!({ "op": "list" })).await?;
        let tabs: Vec<NativeTabInfo> =
            serde_json::from_value(reply["tabs"].clone()).map_err(|e| failed(e.to_string()))?;
        let front = tabs
            .into_iter()
            .find(|t| t.active)
            .ok_or_else(|| PrimeCortexError::NotFound("no page is open".into()))?;
        let mut ws = connect_tab(&self.ws_url(&front.target_id)).await?;
        let call = serde_json::json!({
            "id": 1, "method": "Runtime.evaluate",
            "params": { "expression": expression, "returnByValue": true, "awaitPromise": true },
        });
        let answer = tokio::time::timeout(Duration::from_secs(20), async {
            ws.send(Message::Text(call.to_string().into()))
                .await
                .map_err(|e| failed(e.to_string()))?;
            while let Some(message) = ws.next().await {
                let Message::Text(text) = message.map_err(|e| failed(e.to_string()))? else {
                    continue;
                };
                let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                if value["id"] == 1 {
                    return Ok(value);
                }
            }
            Err(failed("closed".into()))
        })
        .await
        .map_err(|_| failed("no answer in time".into()))??;
        let _ = ws.close(None).await;
        Ok(answer
            .pointer("/result/result/value")
            .cloned()
            .unwrap_or_default())
    }

    /// CDP WebSocket URL of a tab.
    pub(crate) fn ws_url(&self, target_id: &str) -> String {
        format!("ws://127.0.0.1:{}/devtools/page/{target_id}", self.cdp_port)
    }

    /// Fire-and-forget request from sync code (`Drop`): close every
    /// tab of a private agent profile.
    pub(crate) fn close_profile_sync(&self, profile: &str) {
        use std::io::Write as _;
        let addr = SocketAddr::from(([127, 0, 0, 1], self.control_port));
        if let Ok(mut s) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            let body = serde_json::json!({
                "token": self.token, "op": "close_profile", "profile": profile,
            });
            let _ = s.write_all(format!("{body}\n").as_bytes());
        }
    }
}

/// Connect to a shell tab; a just-created target can take a moment
/// to appear on the CDP endpoint.
async fn connect_tab(ws_url: &str) -> Result<CdpWs> {
    let mut last = String::new();
    for _ in 0..40 {
        match tokio_tungstenite::connect_async(ws_url).await {
            Ok((ws, _)) => return Ok(ws),
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(PrimeCortexError::Tool(format!(
        "desktop browser tab did not accept a connection: {last}"
    )))
}

/// Open a shell tab and wrap it in a [`BrowserSession`].
pub(crate) async fn launch_native_session(
    shell: NativeBrowser,
    owner: &str,
    profile: &str,
    persistent: bool,
    initial_url: Option<&str>,
    private_allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<BrowserSession> {
    let chat = Some(owner).filter(|o| *o != SHARED_BROWSER_SESSION);
    let target_id = shell
        .open_tab(profile, !persistent, chat.unwrap_or_default())
        .await?;
    let ws = connect_tab(&shell.ws_url(&target_id)).await?;
    let (cursor_tx, _) = tokio::sync::broadcast::channel(256);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: initial_url.unwrap_or_default().to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let allow_private_fetch = allow_private_fetch_flag(false);
    // The panel's own session belongs to the person: nobody is asked there.
    let fetch_policy = Arc::new(super::fetch_policy::FetchPolicy::for_session(
        owner,
        !persistent && owner != "shared",
    ));
    if profile == USER_PROFILE {
        fetch_policy.mark_own_browser();
    }
    let conn = CdpConn::spawn_with_policy(
        ws,
        frame_tx.clone(),
        meta_tx.clone(),
        Arc::clone(&diagnostics),
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
        (*fetch_policy).clone(),
    );
    let mut sess = BrowserSession {
        proxy: None,
        owner: owner.to_owned(),
        last_used_ms: now_ms(),
        child: None,
        debug_port: shell.cdp_port,
        native: Some(NativeTab {
            shell,
            profile: profile.to_owned(),
            persistent,
        }),
        conn,
        pipe_transport: false,
        active_target_id: target_id,
        ephemeral_dir: None,
        width: 1280,
        height: 800,
        dpr: 1.0,
        cursor_x: 640.0,
        cursor_y: 400.0,
        refs: HashMap::new(),
        last_ax_snapshot: None,
        last_consent_banner: None,
        last_screenshot_hash: None,
        digest_cache: std::collections::HashMap::new(),
        diagnostics,
        diagnostics_seen_ts: 0,
        agent_created_tabs: std::collections::HashSet::new(),
        kept_tabs: std::collections::HashSet::new(),
        allow_private_fetch,
        private_allowlist,
        fetch_policy,
        cursor_tx,
        frame_tx,
        meta_tx,
    };
    enable_native_target(&mut sess).await;
    if let Some(u) = initial_url.map(str::trim).filter(|u| !u.is_empty()) {
        sess.cdp("Page.navigate", serde_json::json!({ "url": u }))
            .await?;
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    Ok(sess)
}

/// Domains and the request guard for a shell tab. No viewport, user
/// agent or stealth override: this is the user's real browser window.
pub(crate) async fn enable_native_target(s: &mut BrowserSession) {
    for domain in ["Page.enable", "Runtime.enable", "Network.enable"] {
        let _ = s.cdp(domain, serde_json::json!({})).await;
    }
    s.enable_fetch_guard().await;
    for domain in ["DOM.enable", "Accessibility.enable"] {
        let _ = s.cdp(domain, serde_json::json!({})).await;
    }
    sync_native_viewport(s).await;
}

/// Follow the size of the docked view (the user can drag it).
pub(crate) async fn sync_native_viewport(s: &mut BrowserSession) {
    if s.native.is_none() {
        return;
    }
    let raw = eval_string(
        s,
        "JSON.stringify([innerWidth, innerHeight, devicePixelRatio])",
    )
    .await;
    let Some([w, h, dpr]) = raw.and_then(|r| serde_json::from_str::<[f64; 3]>(&r).ok()) else {
        return;
    };
    if w >= 1.0 && h >= 1.0 {
        s.width = w as u32;
        s.height = h as u32;
        s.dpr = dpr.clamp(0.5, 4.0);
    }
}

/// Script drawing the agent's pointer inside the page (the shell's
/// tab is a native view, so an HTML overlay cannot sit above it).
/// Built from DOM calls only: pages may enforce Trusted Types.
pub(crate) fn cursor_script(x: f64, y: f64, action: &str, label: &str) -> String {
    const JS: &str = r##"((x, y, action, label) => {
  const KEY = Symbol.for("pc.agent.cursor");
  let c = window[KEY];
  if (!c || !c.host.isConnected) {
    const NS = "http://www.w3.org/2000/svg";
    const host = document.createElement("div");
    host.setAttribute("aria-hidden", "true");
    host.style.cssText = "all:initial;position:fixed;left:0;top:0;z-index:2147483647;pointer-events:none;transition:transform 60ms linear,opacity 200ms";
    const root = host.attachShadow({ mode: "closed" });
    const svg = document.createElementNS(NS, "svg");
    svg.setAttribute("width", "24"); svg.setAttribute("height", "24"); svg.setAttribute("viewBox", "0 0 24 24");
    const p = document.createElementNS(NS, "path");
    p.setAttribute("d", "M4 3l7.2 17 2.5-6.2L20 11.2 4 3z");
    p.setAttribute("fill", "#d97745"); p.setAttribute("stroke", "#fff"); p.setAttribute("stroke-width", "1.9");
    svg.appendChild(p); root.appendChild(svg);
    const tag = document.createElement("span");
    tag.style.cssText = "position:absolute;left:20px;top:18px;white-space:nowrap;font:500 11px/1.5 system-ui,sans-serif;padding:1px 7px;border-radius:7px;background:#d97745;color:#fff";
    root.appendChild(tag);
    (document.body || document.documentElement).appendChild(host);
    c = window[KEY] = { host, svg, tag, timer: 0 };
  }
  c.tag.textContent = label;
  c.host.style.opacity = "1";
  c.host.style.transform = `translate(${x - 4}px,${y - 3}px)`;
  if (action === "click") c.svg.animate([{ transform: "scale(.7)" }, { transform: "scale(1)" }], 180);
  clearTimeout(c.timer);
  c.timer = setTimeout(() => { c.host.style.opacity = "0"; }, 4000);
})"##;
    let short: String = label.chars().take(24).collect();
    format!(
        "{JS}({x:.0},{y:.0},{},{})",
        serde_json::json!(action),
        serde_json::json!(if short.is_empty() { "Agent" } else { &short })
    )
}

#[cfg(test)]
#[path = "native_tests.rs"]
mod tests;
