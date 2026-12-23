//! `BrowserSession` state, the session registry and identity setup.
use super::*;

pub(crate) struct BrowserSession {
    /// Filtering forward proxy for this session's Chromium, started
    /// before launch and dropped with the session (which aborts the
    /// proxy accept loop and any established tunnels). `None` only
    /// for the fake test session. Held for its `Drop` side effect;
    /// never read directly.
    #[allow(dead_code)]
    pub(crate) proxy: Option<crate::builtins::browser_proxy::ProxyHandle>,
    pub(crate) owner: String,
    /// Last-used wall-clock millis (session launch or last owned
    /// access); the idle-TTL reaper drops non-shared sessions that
    /// pass `BROWSER_SESSION_IDLE_TTL_MS` without use (TOOLS-7).
    pub(crate) last_used_ms: u64,
    /// The launched Chromium; `None` for desktop-shell tabs.
    pub(crate) child: Option<Child>,
    /// Set when the page is a tab of the desktop app's browser.
    pub(crate) native: Option<NativeTab>,
    pub(crate) conn: Arc<CdpConn>,
    pub(crate) debug_port: u16,
    /// True when launched over the CDP pipe transport (no listening
    /// debugging port; `debug_port` is then 0 and tab operations go
    /// through CDP `Target.*` calls instead of HTTP endpoints).
    pub(crate) pipe_transport: bool,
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
    /// Bounded repeated-open digest cache (see `digest_cache`).
    pub(crate) digest_cache: std::collections::HashMap<String, CachedDigest>,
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
    /// Site-permission + download policy shared with the CDP reader
    /// (row B4/B3): every tab attach clones it into the new
    /// connection, so verdicts apply per connection, not per tool.
    pub(crate) fetch_policy: Arc<super::fetch_policy::FetchPolicy>,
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
        if self.native.is_some() {
            let _ = self.conn.fire(
                "Runtime.evaluate",
                serde_json::json!({ "expression": cursor_script(x, y, action, label) }),
            );
        }
    }

    /// Whether this session carries logins that outlive it.
    pub(crate) fn is_persistent(&self) -> bool {
        match &self.native {
            Some(tab) => tab.persistent,
            None => self.ephemeral_dir.is_none(),
        }
    }

    /// Whether the shell tab behind this session is gone.
    pub(crate) fn native_tab_closed(&self) -> bool {
        self.native.is_some() && self.conn.is_closed()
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
                serde_json::json!({ "patterns": [
                    { "urlPattern": "*" },
                    // The answer tells whether a page is a download.
                    { "urlPattern": "*", "resourceType": "Document", "requestStage": "Response" },
                ] }),
            )
            .await;
        self.enable_downloads().await;
    }

    /// Downloads (row B3): save into the store's folder (system
    /// Downloads by default) and report begins/progress through the
    /// policy's download list. The desktop app places the files of its
    /// own tabs, the user's included, so nothing is set there.
    pub(crate) async fn enable_downloads(&mut self) {
        if self.native.is_some() {
            return;
        }
        let folder = self
            .fetch_policy
            .store()
            .map(|s| s.download_folder())
            .unwrap_or_else(crate::builtins::browser_data::system_downloads_dir);
        let _ = std::fs::create_dir_all(&folder);
        let _ = self
            .cdp(
                "Browser.setDownloadBehavior",
                serde_json::json!({
                    "behavior": "allow",
                    "downloadPath": folder.to_string_lossy(),
                    "eventsEnabled": true,
                }),
            )
            .await;
        let _ = self.cdp("Page.enable", serde_json::json!({})).await;
    }

    pub(crate) async fn start_screencast(&self) {
        // The user sees a shell tab directly; no frame stream needed.
        if self.native.is_some() {
            return;
        }
        let max_w = ((f64::from(self.width) * self.dpr).round() as u32).clamp(360, 3840);
        let max_h = ((f64::from(self.height) * self.dpr).round() as u32).clamp(300, 2160);
        let _ = self.conn.fire("Page.stopScreencast", serde_json::json!({}));
        let _ = self.conn.fire(
            "Page.startScreencast",
            serde_json::json!({
                "format": "jpeg",
                "quality": 94,
                "maxWidth": max_w,
                "maxHeight": max_h,
                "everyNthFrame": 1
            }),
        );
    }

    pub(crate) fn shutdown(&mut self) {
        // Kill the whole process GROUP first (a launched Chromium
        // is a process tree: killing only the leader orphans its
        // children on init when this process exits). The group
        // signal is a no-op when the child was not spawned grouped
        // (fake test sessions); `child.kill()` then still reaps the
        // leader directly. Idempotent: a reaped child errors and is
        // ignored, and `ephemeral_dir` is taken on first call.
        if let Some(child) = &mut self.child {
            kill_tree(child.id() as i32);
            let _ = child.kill();
            let _ = child.wait();
        }
        // Agent tabs go away with their session; the user's own tabs
        // are only detached.
        if let Some(tab) = self.native.take()
            && !tab.persistent
        {
            tab.shell.close_profile_sync(&tab.profile);
        }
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

/// `navigator.platform`, Client-Hints platform and version of the host
/// (they must agree with the OS named in the User-Agent).
const fn host_platform() -> (&'static str, &'static str, &'static str) {
    if cfg!(windows) {
        ("Win32", "Windows", "15.0.0")
    } else if cfg!(target_os = "macos") {
        ("MacIntel", "macOS", "15.0.0")
    } else {
        ("Linux x86_64", "Linux", "6.8.0")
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
    let (js_platform, ch_platform, platform_version) = host_platform();
    let _ = s
        .cdp(
            "Emulation.setUserAgentOverride",
            serde_json::json!({
                "userAgent": clean_ua,
                "acceptLanguage": browser_language().accept_language(),
                "platform": js_platform,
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
                    "platform": ch_platform,
                    "platformVersion": platform_version,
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

/// Current wall-clock time in epoch millis (0 on clock failure).
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(0))
        .unwrap_or(0)
}

/// Hard cap on simultaneously registered non-shared browser
/// sessions (TOOLS-7, mirroring the PTY/REPL 32-session caps): a
/// looping caller opening fresh session ids must not launch an
/// unbounded number of Chromium trees. The web-UI `"shared"`
/// session is exempt (one well-known slot, replaced in place).
pub(crate) const MAX_BROWSER_SESSIONS: usize = 32;

/// Idle TTL for non-shared browser sessions: unused sessions older
/// than this are reaped at the next insert (TOOLS-7, like the PTY
/// 30-minute idle TTL).
pub(crate) const BROWSER_SESSION_IDLE_TTL_MS: u64 = 30 * 60 * 1000;

fn session_expired(last_used_ms: u64, now: u64) -> bool {
    now.saturating_sub(last_used_ms) > BROWSER_SESSION_IDLE_TTL_MS
}

/// Remove expired non-shared sessions from `table`, returning their
/// arcs for stop-after-unlock. A session whose lock is held (a tool
/// call is running on it) is treated as active and kept.
fn drain_expired_sessions(
    table: &mut HashMap<String, Arc<tokio::sync::Mutex<BrowserSession>>>,
) -> Vec<Arc<tokio::sync::Mutex<BrowserSession>>> {
    let now = now_ms();
    let keys: Vec<String> = table
        .iter()
        .filter(|(key, _)| key.as_str() != "shared")
        .filter_map(|(key, arc)| {
            arc.try_lock()
                .ok()
                .filter(|sess| session_expired(sess.last_used_ms, now))
                .map(|_| key.clone())
        })
        .collect();
    keys.iter().filter_map(|key| table.remove(key)).collect()
}

/// Reap idle-expired non-shared browser sessions (TOOLS-7): removes
/// them from the registry and stops their process trees.
pub(crate) fn reap_expired_browser_sessions() {
    let drained = match sessions_table().lock() {
        Ok(mut table) => drain_expired_sessions(&mut table),
        Err(poisoned) => drain_expired_sessions(&mut poisoned.into_inner()),
    };
    for arc in &drained {
        stop_session_sync(arc);
    }
}

/// Insert a launched session into the registry, enforcing the
/// session cap (after an expiry reap) for non-shared keys
/// (TOOLS-7). On failure the caller drops its `Arc`, and the
/// session's `Drop` stops its Chromium tree.
pub(crate) fn insert_browser_session(
    key: &str,
    arc: Arc<tokio::sync::Mutex<BrowserSession>>,
) -> Result<()> {
    reap_expired_browser_sessions();
    let mut table = sessions_table()
        .lock()
        .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
    if key != "shared" && !table.contains_key(key) && table.len() >= MAX_BROWSER_SESSIONS {
        return Err(PrimeCortexError::Tool(format!(
            "browser session limit reached ({MAX_BROWSER_SESSIONS} live sessions); \
             close one with browser.close before opening another"
        )));
    }
    if let Ok(sess) = arc.try_lock() {
        remember_stream(key, &sess);
    }
    table.insert(key.to_owned(), arc);
    Ok(())
}

/// What a viewer needs of a session. Kept beside the session, because a
/// running tool holds the session's lock for its whole duration.
/// Receivers only, so a closed session still ends its viewers' streams.
pub(crate) struct StreamView {
    pub(crate) owner: String,
    pub(crate) persistent: bool,
    pub(crate) frames: watch::Receiver<Option<Arc<BrowserScreencastPacket>>>,
    pub(crate) meta: watch::Receiver<BrowserPageMeta>,
    pub(crate) cursor: tokio::sync::broadcast::Receiver<BrowserCursorEvent>,
}

static STREAM_VIEWS: OnceLock<Mutex<HashMap<String, StreamView>>> = OnceLock::new();

pub(crate) fn stream_views() -> std::sync::MutexGuard<'static, HashMap<String, StreamView>> {
    STREAM_VIEWS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn remember_stream(key: &str, sess: &BrowserSession) {
    let mut views = stream_views();
    // Forget the views of closed sessions.
    views.retain(|_, v| v.meta.has_changed().is_ok());
    views.insert(
        key.to_owned(),
        StreamView {
            owner: sess.owner.clone(),
            persistent: sess.is_persistent(),
            frames: sess.frame_tx.subscribe(),
            meta: sess.meta_tx.subscribe(),
            cursor: sess.cursor_tx.subscribe(),
        },
    );
}

pub(crate) fn session_key(ctx: &ToolContext, args: &serde_json::Value) -> String {
    optional_string(args, "session")
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ctx.session_id.clone())
}

/// Resolve the session for a model-facing browser tool call.
///
/// Ownership (TOOLS-3): the session registered under the exact
/// `key` is served only when its `owner` is this caller's
/// `session_id`, or when `key` is the explicitly requested
/// `"shared"` session owned by `"shared"`. A missing key is a
/// `NotFound` — the previous silent fallbacks (to `"shared"`, or
/// to the single registered session whatever it was) let a
/// subagent read the human's logged-in browser without ever being
/// granted it, and are gone.
pub(crate) async fn get_owned_session(
    ctx: &ToolContext,
    key: &str,
) -> Result<Arc<tokio::sync::Mutex<BrowserSession>>> {
    let arc = {
        let table = sessions_table()
            .lock()
            .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
        table.get(key).cloned()
    };
    let Some(arc) = arc else {
        return Err(PrimeCortexError::NotFound(format!(
            "browser session {key:?} not found (open one via browser.open or Workspace -> Live Browser)"
        )));
    };
    let private_page = {
        let mut sess = arc.lock().await;
        if sess.native_tab_closed() {
            drop(sess);
            close_browser_session(key).await;
            return Err(PrimeCortexError::NotFound(format!(
                "browser session {key:?}: its tab was closed (open a new one via browser.open)"
            )));
        }
        sess.last_used_ms = now_ms();
        let owner_ok = sess.owner == ctx.session_id || (key == "shared" && sess.owner == "shared");
        if !owner_ok {
            return Err(PrimeCortexError::PermissionDenied(format!(
                "browser session {key:?} is owned by another session"
            )));
        }
        // Successful owned access makes this the agent session's
        // last-used browser session (the T36 default-session rule).
        remember_last_browser_session(ctx, key);
        sync_native_viewport(&mut sess).await;
        refresh_policy(&sess, ctx);
        guard_page(&mut sess)
            .await?
            .map(|url| (url, Arc::clone(&sess.private_allowlist)))
    };
    // Asked without the lock, so the tab stays usable meanwhile.
    if let Some((url, allowlist)) = private_page
        && !allowlist.ask_private(&url).await
    {
        return Err(PrimeCortexError::PermissionDenied(
            "this tab shows a page of the user's private network and they did not allow you to \
             use it. Open another page, or ask them what you need to know."
                .into(),
        ));
    }
    Ok(arc)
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

/// Shut one session down synchronously when its lock is free.
/// When a tool currently holds the lock, the stop happens via
/// [`BrowserSession`]'s `Drop` once the last `Arc` clone is
/// released (the table entry is already removed by the caller, so
/// no new clones can appear).
pub(crate) fn stop_session_sync(arc: &Arc<tokio::sync::Mutex<BrowserSession>>) {
    if let Ok(mut sess) = arc.try_lock() {
        sess.shutdown();
    }
}

/// Close one browser session by id: remove it from the registry
/// and shut its Chromium process tree down (locks the session, so
/// an in-flight tool call finishes its current step first).
/// Returns `true` when a session was registered under `id`.
/// Idempotent — a second call finds nothing and returns `false`.
pub async fn close_browser_session(id: &str) -> bool {
    forget_last_browser_session(id);
    let removed = match sessions_table().lock() {
        Ok(mut table) => table.remove(id),
        Err(poisoned) => poisoned.into_inner().remove(id),
    };
    if let Some(arc) = removed {
        let mut sess = arc.lock().await;
        sess.shutdown();
        true
    } else {
        false
    }
}

/// Close EVERY registered browser session (process trees killed,
/// ephemeral profile dirs removed). The one-shot `run`, bench and
/// web-server ends call this: the registry is a process-global
/// table whose statics are never dropped at process exit, so
/// without an explicit close every launched Chromium outlives the
/// agent process (reparented to init) with its profile dir left
/// on disk.
pub async fn close_all_browser_sessions() {
    clear_last_browser_sessions();
    let drained: Vec<Arc<tokio::sync::Mutex<BrowserSession>>> = match sessions_table().lock() {
        Ok(mut table) => table.drain().map(|(_, arc)| arc).collect(),
        Err(poisoned) => poisoned.into_inner().drain().map(|(_, arc)| arc).collect(),
    };
    for arc in drained {
        let mut sess = arc.lock().await;
        sess.shutdown();
    }
}

/// Synchronous best-effort [`close_all_browser_sessions`] for
/// `Drop` guards (panic unwinds, where no async context may be
/// awaited): drains the registry and shuts down every session
/// whose lock is free; a still-locked session shuts down via its
/// `Drop` when the last clone releases it.
pub fn close_all_browser_sessions_sync() {
    clear_last_browser_sessions();
    let drained: Vec<Arc<tokio::sync::Mutex<BrowserSession>>> = match sessions_table().lock() {
        Ok(mut table) => table.drain().map(|(_, arc)| arc).collect(),
        Err(poisoned) => poisoned.into_inner().drain().map(|(_, arc)| arc).collect(),
    };
    for arc in &drained {
        stop_session_sync(arc);
    }
}

/// Test-only: serialize tests that plant a fake `"shared"` session
/// (the session table is global, so parallel planting would race).
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn fake_shared_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Test-only: plant a fake `"shared"` session wired to a fake CDP
/// WebSocket server (the dummy `sleep` child is reaped on drop), so
/// `browser.cua` batch semantics can be exercised without Chromium.
#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)] // test-support seam: used by downstream-crate tests
pub(crate) async fn plant_fake_shared_session(ws_url: &str) -> Result<()> {
    plant_fake_session("shared", ws_url, None).await
}

/// Test-only: `plant_fake_shared_session` generalized to any
/// registry key with an optional ephemeral profile dir, so the
/// close-path tests (T28 F3) can assert the child is reaped and
/// the dir removed by a registry close even while the test still
/// holds an `Arc` clone of the session.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn plant_fake_session(
    key: &str,
    ws_url: &str,
    ephemeral_dir: Option<PathBuf>,
) -> Result<()> {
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
        owner: key.to_owned(),
        last_used_ms: now_ms(),
        child: Some(child),
        native: None,
        conn,
        debug_port: 0,
        pipe_transport: false,
        active_target_id: "fake-target".to_owned(),
        ephemeral_dir,
        width: 1280,
        height: 800,
        dpr: 1.5,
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
        fetch_policy: Arc::new(super::fetch_policy::FetchPolicy::for_session(key, true)),
        cursor_tx,
        frame_tx,
        meta_tx,
    };
    if let Ok(mut table) = sessions_table().lock() {
        table.insert(key.to_owned(), Arc::new(tokio::sync::Mutex::new(sess)));
    }
    Ok(())
}

/// Test-support (feature `test-support`, T29): the shared lock
/// serializing fake-session planting across a test process. Tests
/// in downstream crates hold it while planting + running the code
/// under test so parallel tests cannot close each other's fake
/// sessions via the global registry.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[must_use]
pub fn fake_shared_lock_for_tests() -> &'static tokio::sync::Mutex<()> {
    fake_shared_lock()
}

/// Test-support (feature `test-support`, T29): plant a fake browser
/// session under `key` (fake CDP WebSocket server + `sleep` child,
/// no real Chromium) with an optional ephemeral profile dir, and
/// return the fake child's PID so callers can assert the child is
/// reaped and the dir removed when the code under test ends.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub async fn plant_fake_browser_for_tests(
    key: &str,
    ephemeral_dir: Option<PathBuf>,
) -> Result<u32> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("fake cdp bind: {e}")))?;
    let addr = listener
        .local_addr()
        .map_err(|e| PrimeCortexError::Tool(format!("fake cdp addr: {e}")))?;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                    while let Some(Ok(_)) = ws.next().await {}
                    let _ = ws.close(None).await;
                }
            });
        }
    });
    let ws_url = format!("ws://{addr}/devtools/page/fake");
    plant_fake_session(key, &ws_url, ephemeral_dir).await?;
    let arc = lookup_web_browser(key)?;
    let pid = arc.lock().await.child.as_ref().map(Child::id);
    pid.ok_or_else(|| PrimeCortexError::Tool("fake session has no child".into()))
}
