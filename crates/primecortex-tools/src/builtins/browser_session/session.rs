//! `BrowserSession` state, the session registry and identity setup.
use super::*;

/// Shared live SSRF policy for the Fetch interceptor: one flag owned
/// by the session and cloned into every `CdpConn` reader (initial
/// attach and every tab re-attach), so a flip after spawn is seen by
/// the next `Fetch.requestPaused` instead of silently diverging.
pub(crate) type AllowPrivateFetch = Arc<AtomicBool>;

/// Build a fresh shared [`AllowPrivateFetch`] flag with `initial`.
pub(crate) fn allow_private_fetch_flag(initial: bool) -> AllowPrivateFetch {
    Arc::new(AtomicBool::new(initial))
}

pub(crate) struct BrowserSession {
    /// Filtering forward proxy for this session's Chromium, started
    /// before launch and dropped with the session (which aborts the
    /// proxy accept loop and any established tunnels). `None` only
    /// for the fake test session. Held for its `Drop` side effect;
    /// never read directly.
    #[allow(dead_code)]
    pub(crate) proxy: Option<crate::builtins::browser_proxy::ProxyHandle>,
    pub(crate) owner: String,
    pub(crate) child: Child,
    pub(crate) conn: Arc<CdpConn>,
    pub(crate) debug_port: u16,
    pub(crate) active_target_id: String,
    pub(crate) ephemeral_dir: Option<PathBuf>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) dpr: f64,
    pub(crate) cursor_x: f64,
    pub(crate) cursor_y: f64,
    pub(crate) refs: HashMap<String, AxRef>,
    pub(crate) last_ax_snapshot: Option<crate::builtins::browser_cua::AxTreeSnapshot>,
    /// Most recent consent-banner report (kept after a RejectOnly
    /// click so the observation can still carry `action: "rejected"`
    /// once the banner is gone).
    pub(crate) last_consent_banner: Option<ConsentReport>,
    pub(crate) last_screenshot_hash: Option<u64>,
    pub(crate) diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
    pub(crate) diagnostics_seen_ts: u64,
    pub(crate) agent_created_tabs: std::collections::HashSet<String>,
    pub(crate) kept_tabs: std::collections::HashSet<String>,
    /// Per-session SSRF policy for the Fetch interceptor: `false` in
    /// production; `true` only for the loopback-fixture test seam of
    /// `browser.fetch`. Shared with the `CdpConn` reader (one source
    /// of truth): flip it through [`BrowserSession::set_allow_private_fetch`]
    /// and the reader applies the new value from the next paused request.
    pub(crate) allow_private_fetch: AllowPrivateFetch,
    /// Exact-origin private-target allowlist for this session,
    /// fixed at launch (registration for the owning tool session,
    /// else `PRIMECORTEX_BROWSER_ALLOW_ORIGINS`, else empty) and
    /// shared into every CDP reader attach and the filtering
    /// proxy, so all decision points consult the same origins.
    pub(crate) private_allowlist: Arc<PrivateOriginAllowlist>,
    pub(crate) cursor_tx: tokio::sync::broadcast::Sender<BrowserCursorEvent>,
    pub(crate) frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
    pub(crate) meta_tx: watch::Sender<BrowserPageMeta>,
}

impl BrowserSession {
    /// Current Fetch-interceptor SSRF policy (the live shared flag
    /// the `CdpConn` reader consults on every paused request).
    // Read by the loopback-fixture seam/tests; the reader itself
    // loads the shared flag directly.
    #[allow(dead_code)]
    #[must_use]
    pub(crate) fn allow_private_fetch(&self) -> bool {
        self.allow_private_fetch.load(Ordering::Acquire)
    }

    /// Set the Fetch-interceptor SSRF policy. The `CdpConn` reader
    /// shares this flag, so the new value applies from the next
    /// `Fetch.requestPaused` on every attached tab — no re-attach
    /// needed and the session field can never disagree with the
    /// guard actually in force.
    // Written by the loopback-fixture seam (tests) today.
    #[allow(dead_code)]
    pub(crate) fn set_allow_private_fetch(&self, allow: bool) {
        self.allow_private_fetch.store(allow, Ordering::Release);
    }

    pub(crate) fn emit_cursor(&self, x: f64, y: f64, action: &str, label: &str) {
        let ts_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0);
        let _ = self.cursor_tx.send(BrowserCursorEvent {
            x,
            y,
            action: action.to_owned(),
            label: label.to_owned(),
            ts_ms,
        });
    }

    pub(crate) async fn cdp(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.conn.call(method, params).await
    }

    /// Enable CDP Fetch interception on this tab: every request is
    /// paused and decided by `browser_guard::fetch_verdict` in the
    /// reader task. Call right after `Network.enable`, on the initial
    /// attach and on every newly attached tab.
    pub(crate) async fn enable_fetch_guard(&mut self) {
        let _ = self
            .cdp(
                "Fetch.enable",
                serde_json::json!({ "patterns": [{ "urlPattern": "*" }] }),
            )
            .await;
    }

    pub(crate) async fn start_screencast(&self) {
        let max_w = ((f64::from(self.width) * self.dpr).round() as u32).clamp(360, 2560);
        let max_h = ((f64::from(self.height) * self.dpr).round() as u32).clamp(300, 1600);
        let _ = self.conn.fire("Page.stopScreencast", serde_json::json!({}));
        let _ = self.conn.fire(
            "Page.startScreencast",
            serde_json::json!({
                "format": "jpeg",
                "quality": 82,
                "maxWidth": max_w,
                "maxHeight": max_h,
                "everyNthFrame": 1
            }),
        );
    }

    pub(crate) fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(dir) = self.ephemeral_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Build a matching, authentic User-Agent + Sec-CH-UA metadata directly from
/// the running Chromium's own `Browser.getVersion` so TLS, V8, User-Agent,
/// and Client Hints NEVER mismatch (eliminates Cloudflare/Google bot checks).
pub(crate) async fn apply_authentic_browser_identity(s: &mut BrowserSession) {
    let ver = s
        .cdp("Browser.getVersion", serde_json::json!({}))
        .await
        .ok();
    let raw_ua = ver
        .as_ref()
        .and_then(|v| v.get("userAgent"))
        .and_then(|v| v.as_str())
        .unwrap_or("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36");
    let clean_ua = raw_ua.replace("HeadlessChrome/", "Chrome/");
    let product = ver
        .as_ref()
        .and_then(|v| v.get("product"))
        .and_then(|v| v.as_str())
        .unwrap_or("Chrome/136.0.0.0");
    let full_ver = product.rsplit('/').next().unwrap_or("136.0.0.0").to_owned();
    let major = full_ver.split('.').next().unwrap_or("136").to_owned();
    let _ = s
        .cdp(
            "Emulation.setUserAgentOverride",
            serde_json::json!({
                "userAgent": clean_ua,
                "acceptLanguage": browser_language().accept_language(),
                "platform": "Linux x86_64",
                "userAgentMetadata": {
                    "brands": [
                        { "brand": "Chromium", "version": major },
                        { "brand": "Google Chrome", "version": major },
                        { "brand": "Not_A Brand", "version": "24" }
                    ],
                    "fullVersionList": [
                        { "brand": "Chromium", "version": full_ver },
                        { "brand": "Google Chrome", "version": full_ver },
                        { "brand": "Not_A Brand", "version": "24.0.0.0" }
                    ],
                    "fullVersion": full_ver,
                    "platform": "Linux",
                    "platformVersion": "6.8.0",
                    "architecture": "x86",
                    "model": "",
                    "mobile": false,
                    "bitness": "64",
                    "wow64": false
                }
            }),
        )
        .await;
    let _ = s
        .cdp(
            "Emulation.setEmulatedMedia",
            serde_json::json!({
                "features": [{ "name": "prefers-color-scheme", "value": "dark" }]
            }),
        )
        .await;
}

static BROWSER_SESSIONS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<BrowserSession>>>>> =
    OnceLock::new();

pub(crate) fn sessions_table()
-> &'static Mutex<HashMap<String, Arc<tokio::sync::Mutex<BrowserSession>>>> {
    BROWSER_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn session_key(ctx: &ToolContext, args: &serde_json::Value) -> String {
    optional_string(args, "session")
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.session_id.clone())
}

pub(crate) fn get_owned_session(
    ctx: &ToolContext,
    key: &str,
) -> Result<Arc<tokio::sync::Mutex<BrowserSession>>> {
    let table = sessions_table()
        .lock()
        .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
    // Allow seamless human -> agent hand-off: if the agent's own session id isn't open,
    // fall back to the shared human-authenticated browser session ("shared") or any single active session.
    let found = table.get(key).or_else(|| table.get("shared")).or_else(|| {
        if table.len() == 1 {
            table.values().next()
        } else {
            None
        }
    });
    let Some(s) = found else {
        return Err(PrimeCortexError::NotFound(format!(
            "browser session {key:?} not found (open one via browser.open or Workspace -> Live Browser)"
        )));
    };
    let s_clone = Arc::clone(s);
    drop(table);
    let _ = ctx;
    Ok(s_clone)
}

pub(crate) fn lookup_web_browser(id: &str) -> Result<Arc<tokio::sync::Mutex<BrowserSession>>> {
    let table = sessions_table()
        .lock()
        .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
    table
        .get(id)
        .cloned()
        .ok_or_else(|| PrimeCortexError::NotFound(format!("browser session {id:?} not found")))
}

/// Test-only: serialize tests that plant a fake `"shared"` session
/// (the session table is global, so parallel planting would race).
#[cfg(test)]
pub(crate) fn fake_shared_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Test-only: plant a fake `"shared"` session wired to a fake CDP
/// WebSocket server (the dummy `sleep` child is reaped on drop), so
/// `browser.cua` batch semantics can be exercised without Chromium.
#[cfg(test)]
pub(crate) async fn plant_fake_shared_session(ws_url: &str) -> Result<()> {
    let (ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("fake session ws connect: {e}")))?;
    let child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| PrimeCortexError::Tool(format!("fake session child: {e}")))?;
    let (cursor_tx, _) = tokio::sync::broadcast::channel(16);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: "https://example.invalid/".to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let allow_private_fetch = allow_private_fetch_flag(false);
    let private_allowlist = Arc::new(PrivateOriginAllowlist::default());
    let conn = CdpConn::spawn(
        ws,
        frame_tx.clone(),
        meta_tx.clone(),
        Arc::clone(&diagnostics),
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
    );
    let sess = BrowserSession {
        proxy: None,
        owner: "shared".to_owned(),
        child,
        conn,
        debug_port: 0,
        active_target_id: "fake-target".to_owned(),
        ephemeral_dir: None,
        width: 1280,
        height: 800,
        dpr: 1.5,
        cursor_x: 640.0,
        cursor_y: 400.0,
        refs: HashMap::new(),
        last_ax_snapshot: None,
        last_consent_banner: None,
        last_screenshot_hash: None,
        diagnostics,
        diagnostics_seen_ts: 0,
        agent_created_tabs: std::collections::HashSet::new(),
        kept_tabs: std::collections::HashSet::new(),
        allow_private_fetch,
        private_allowlist,
        cursor_tx,
        frame_tx,
        meta_tx,
    };
    if let Ok(mut table) = sessions_table().lock() {
        table.insert("shared".to_owned(), Arc::new(tokio::sync::Mutex::new(sess)));
    }
    Ok(())
}
