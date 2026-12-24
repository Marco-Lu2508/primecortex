//! `web_browser_list` / `web_browser_open`: shared session entry points.
use super::*;

/// List all live browser sessions (both human web UI and agent-opened sessions).
pub async fn web_browser_list() -> Vec<BrowserSessionInfo> {
    let entries: Vec<(String, Arc<tokio::sync::Mutex<BrowserSession>>)> = {
        let Ok(table) = sessions_table().lock() else {
            return Vec::new();
        };
        table
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    };
    let mut out = Vec::with_capacity(entries.len());
    for (id, arc) in entries {
        let Ok(mut s) = arc.try_lock() else {
            // A tool is working in it; do not wait until it is done.
            if let Some(v) = stream_views().get(&id) {
                let meta = v.meta.borrow().clone();
                out.push(BrowserSessionInfo {
                    id: id.clone(),
                    owner: v.owner.clone(),
                    url: meta.url,
                    title: meta.title,
                    width: meta.width,
                    height: meta.height,
                    persistent_profile: v.persistent,
                });
            }
            continue;
        };
        let url = eval_string(&mut s, "location.href")
            .await
            .unwrap_or_default();
        let title = eval_string(&mut s, "document.title")
            .await
            .unwrap_or_default();
        out.push(BrowserSessionInfo {
            id,
            owner: s.owner.clone(),
            url,
            title,
            width: s.width,
            height: s.height,
            persistent_profile: s.is_persistent(),
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Open (or reuse) a shared Human + Agent stealth Chromium session from the Web UI.
/// Uses a persistent `profile_dir` so logins, cookies, and sessions survive restarts.
/// The private-origin allowlist resolves from the env var only (no
/// tool session is attached to the Web UI entry point).
pub async fn web_browser_open(
    id: &str,
    initial_url: Option<&str>,
    profile_dir: Option<&std::path::Path>,
    width: u32,
    height: u32,
) -> Result<BrowserSessionInfo> {
    let private_allowlist = resolve_browser_allowlist(&[])?;
    web_browser_open_with(
        id,
        initial_url,
        profile_dir,
        width,
        height,
        private_allowlist,
    )
    .await
}

/// [`web_browser_open`] with an explicit private-origin allowlist
/// (resolved by the calling tool from its tool session). An
/// existing session keeps the allowlist it was launched with.
pub(crate) async fn web_browser_open_with(
    id: &str,
    initial_url: Option<&str>,
    profile_dir: Option<&std::path::Path>,
    width: u32,
    height: u32,
    private_allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<BrowserSessionInfo> {
    web_browser_open_as(
        id,
        SHARED_BROWSER_SESSION,
        initial_url,
        profile_dir,
        width,
        height,
        private_allowlist,
    )
    .await
}

/// [`web_browser_open_with`] for the session of one chat, which only
/// that chat (`owner`) may use.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn web_browser_open_as(
    id: &str,
    owner: &str,
    initial_url: Option<&str>,
    profile_dir: Option<&std::path::Path>,
    width: u32,
    height: u32,
    private_allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<BrowserSessionInfo> {
    // Panel and agent may ask at the same moment; one browser is enough.
    static LAUNCHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = LAUNCHING.lock().await;
    let w = width.clamp(640, 1920);
    let h = height.clamp(480, 1200);
    // A shell tab the user closed leaves a dead session behind.
    if let Ok(arc) = lookup_web_browser(id)
        && arc.lock().await.tab_closed()
    {
        close_browser_session(id).await;
    }
    if let Some(existing) = {
        sessions_table()
            .lock()
            .ok()
            .and_then(|t| t.get(id).cloned())
    } {
        let mut s = existing.lock().await;
        if let Some(u) = initial_url.map(str::trim).filter(|u| !u.is_empty()) {
            let _ = s
                .cdp("Page.navigate", serde_json::json!({ "url": u }))
                .await;
        }
        let url = eval_string(&mut s, "location.href")
            .await
            .unwrap_or_default();
        let title = eval_string(&mut s, "document.title")
            .await
            .unwrap_or_default();
        return Ok(BrowserSessionInfo {
            id: id.to_owned(),
            owner: s.owner.clone(),
            url,
            title,
            width: s.width,
            height: s.height,
            persistent_profile: s.is_persistent(),
        });
    }

    if let Some(shell) = native_browser() {
        let profile = if owner == SHARED_BROWSER_SESSION {
            AGENT_PROFILE.to_owned()
        } else {
            isolated_profile(id)
        };
        let mut sess = launch_native_session(
            shell,
            owner,
            &profile,
            false,
            initial_url,
            private_allowlist,
        )
        .await?;
        let info = BrowserSessionInfo {
            id: id.to_owned(),
            owner: owner.to_owned(),
            url: eval_string(&mut sess, "location.href")
                .await
                .unwrap_or_default(),
            title: eval_string(&mut sess, "document.title")
                .await
                .unwrap_or_default(),
            width: sess.width,
            height: sess.height,
            persistent_profile: sess.is_persistent(),
        };
        insert_browser_session(id, Arc::new(tokio::sync::Mutex::new(sess)))?;
        return Ok(info);
    }

    let chromium = find_chromium_binary()?;
    let kind = preferred_cdp_transport();
    let port = if kind.is_pipe() {
        0
    } else {
        free_port().await?
    };
    let (profile_path, ephemeral_dir) = if let Some(dir) = profile_dir {
        std::fs::create_dir_all(dir)
            .map_err(|e| PrimeCortexError::Tool(format!("browser mkdir profile: {e}")))?;
        (dir.to_path_buf(), None)
    } else {
        let dir = std::env::temp_dir().join(format!(
            "primecortex-web-browser-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir)
            .map_err(|e| PrimeCortexError::Tool(format!("browser mkdir temp profile: {e}")))?;
        (dir.clone(), Some(dir))
    };

    let x11_display = ensure_x11_display().await;
    let profile_path = absolute_profile_path(profile_path);
    if ephemeral_dir.is_none() {
        reclaim_stale_profile_locks(&profile_path).await;
    }
    let chromium_str = chromium.to_string_lossy().into_owned();
    let allow_private_fetch = allow_private_fetch_flag(false);
    let (proxy_addr, proxy_handle) = BrowserProxy::start(
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
    )?;
    let mut argv =
        chromium_argv_for_transport(kind, &chromium_str, port, &profile_path, Some(proxy_addr));
    let tail_url = argv.pop();
    if x11_display.is_some() {
        // Real non-headless desktop Chrome on Xvfb/X11 — eliminates Chrome 159 headless SVG
        // icon drops (YouTube icons, sidebar, avatars, 3-dot menus) & headless bot flags.
        argv.retain(|a| a != "--headless=new" && a != "--headless");
        argv.push("--window-position=0,0".to_owned());
    }
    argv.push("--disable-blink-features=AutomationControlled".to_owned());
    argv.push("--no-first-run".to_owned());
    argv.push("--no-default-browser-check".to_owned());
    argv.push("--disable-infobars".to_owned());
    argv.push(browser_language().lang_arg());
    argv.push(format!("--window-size={w},{h}"));
    if let Some(u) = tail_url {
        argv.push(u);
    }

    let mut cmd = Command::new(&chromium);
    // Clean up any stale Chromium profile locks left behind by a prior server crash/restart.
    for lock_name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        let _ = std::fs::remove_file(profile_path.join(lock_name));
    }
    cmd.args(&argv[1..])
        .env_clear()
        .envs(chromium_env(&profile_path))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(ref disp) = x11_display {
        cmd.env("DISPLAY", disp);
    }
    let (mut pipe_parent, pipe_child_ends) = if kind.is_pipe() {
        prepare_pipe_launch_std(&mut cmd)?
    } else {
        configure_process_group(&mut cmd);
        (None, None)
    };
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            if let Some(dir) = &ephemeral_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(PrimeCortexError::Tool(format!(
                "live browser failed to spawn {}: {e}",
                chromium.display()
            )));
        }
    };
    drop(pipe_child_ends);
    let capture = StderrCapture::attach(&mut child);
    let (cursor_tx, _) = tokio::sync::broadcast::channel(256);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: initial_url.unwrap_or("https://www.google.com").to_owned(),
        title: String::new(),
        width: w,
        height: h,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let fetch_policy = Arc::new(super::fetch_policy::FetchPolicy::for_session(
        owner,
        owner != SHARED_BROWSER_SESSION,
    ));
    let launched = match connect_launched_cdp(
        kind,
        &mut child,
        &capture,
        port,
        Duration::from_secs(12),
        "live browser",
        frame_tx.clone(),
        meta_tx.clone(),
        Arc::clone(&diagnostics),
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
        pipe_parent.take(),
        &fetch_policy,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            reap_launched_child(&mut child, &ephemeral_dir);
            return Err(e);
        }
    };
    let mut sess = BrowserSession {
        proxy: Some(proxy_handle),
        owner: owner.to_owned(),
        last_used_ms: now_ms(),
        child: Some(child),
        native: None,
        conn: launched.conn,
        debug_port: launched.debug_port,
        pipe_transport: launched.pipe,
        active_target_id: launched.target_id,
        ephemeral_dir,
        width: w,
        height: h,
        dpr: 1.5,
        cursor_x: f64::from(w) / 2.0,
        cursor_y: f64::from(h) / 2.0,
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
    let _ = sess.cdp("Page.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Runtime.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Network.enable", serde_json::json!({})).await;
    sess.enable_fetch_guard().await;
    let _ = sess.cdp("DOM.enable", serde_json::json!({})).await;
    let _ = sess
        .cdp("Accessibility.enable", serde_json::json!({}))
        .await;
    let _ = sess
        .cdp(
            "Emulation.setDeviceMetricsOverride",
            serde_json::json!({
                "width": w,
                "height": h,
                "deviceScaleFactor": sess.dpr,
                "mobile": false
            }),
        )
        .await;
    apply_authentic_browser_identity(&mut sess).await;
    let _ = sess
        .cdp(
            "Page.addScriptToEvaluateOnNewDocument",
            serde_json::json!({ "source": STEALTH_INIT_SCRIPT }),
        )
        .await;

    let start_url = initial_url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or("https://www.google.com");
    let _ = sess
        .cdp("Page.navigate", serde_json::json!({ "url": start_url }))
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    let url = eval_string(&mut sess, "location.href")
        .await
        .unwrap_or_else(|| start_url.to_owned());
    let title = eval_string(&mut sess, "document.title")
        .await
        .unwrap_or_default();
    sess.meta_tx.send_modify(|m| {
        m.url = url.clone();
        m.title = title.clone();
        m.width = w;
        m.height = h;
    });
    sess.start_screencast().await;
    let info = BrowserSessionInfo {
        id: id.to_owned(),
        owner: owner.to_owned(),
        url,
        title,
        width: w,
        height: h,
        persistent_profile: sess.is_persistent(),
    };
    insert_browser_session(id, Arc::new(tokio::sync::Mutex::new(sess)))?;
    Ok(info)
}
