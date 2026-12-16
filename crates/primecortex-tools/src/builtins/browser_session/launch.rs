//! Chromium binary discovery, stale-profile reclaim, Xvfb and session launch.
use super::*;

pub(crate) fn find_chromium_binary() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("PRIMECORTEX_CHROMIUM")
        && !path.trim().is_empty()
    {
        return Ok(PathBuf::from(path.trim()));
    }
    for candidate in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/google-chrome",
    ] {
        if PathBuf::from(candidate).is_file() {
            return Ok(PathBuf::from(candidate));
        }
        if let Ok(out) = Command::new("which").arg(candidate).output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !p.is_empty() {
                return Ok(PathBuf::from(p));
            }
        }
    }
    Err(PrimeCortexError::Unsupported(
        "No Chromium binary found. Set PRIMECORTEX_CHROMIUM=/path/to/chromium.".into(),
    ))
}

/// Check if a local Chromium/Chrome binary is available for Live Browser sessions.
#[must_use]
pub fn web_browser_available() -> Option<String> {
    find_chromium_binary()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Reclaim any orphaned Chromium/Chrome processes still holding the same persistent
/// `--user-data-dir` (e.g. left over from a prior server restart/crash) and remove stale
/// `Singleton*` lock files. Without this, a second Chrome instance sharing the profile
/// deadlocks `StorageService` / `CacheStorage` (`caches.open()` hangs forever, leaving
/// PWAs like learning platforms or web apps stuck on a blank white screen).
pub(crate) async fn reclaim_stale_profile_locks(profile_dir: &std::path::Path) {
    #[cfg(target_os = "linux")]
    {
        let needle = format!("--user-data-dir={}", profile_dir.to_string_lossy());
        let my_pid = std::process::id();
        let mut stale_pids: Vec<u32> = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if pid == my_pid {
                    continue;
                }
                let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
                    continue;
                };
                let args: Vec<String> = raw
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect();
                let is_chrome = args.first().is_some_and(|bin| {
                    let lower = bin.to_ascii_lowercase();
                    lower.contains("chrome") || lower.contains("chromium")
                });
                if is_chrome && args.iter().any(|a| a == &needle) {
                    stale_pids.push(pid);
                }
            }
        }
        if !stale_pids.is_empty() {
            for pid in &stale_pids {
                let _ = Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            tokio::time::sleep(Duration::from_millis(450)).await;
            for pid in &stale_pids {
                if std::path::Path::new(&format!("/proc/{pid}")).exists() {
                    let _ = Command::new("kill")
                        .args(["-KILL", &pid.to_string()])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
    for lock_name in ["SingletonLock", "SingletonSocket", "SingletonCookie"] {
        let p = profile_dir.join(lock_name);
        if p.exists() || p.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Ensure an X11 virtual display (`Xvfb`) is available so the shared live browser runs
/// REAL non-headless desktop Chrome (native desktop rendering: 100% crisp SVG icons,
/// zero `--headless=new` Blink compositor regressions, and far fewer bot flags).
/// Falls back cleanly to `None` (`--headless=new`) when neither `DISPLAY` nor `Xvfb` exists.
pub(crate) async fn ensure_x11_display() -> Option<String> {
    #[cfg(unix)]
    {
        if let Ok(d) = std::env::var("DISPLAY") {
            let trimmed = d.trim();
            if let Some(num) = trimmed.strip_prefix(':').and_then(|s| s.split('.').next())
                && !num.is_empty()
                && std::path::Path::new(&format!("/tmp/.X11-unix/X{num}")).exists()
            {
                return Some(trimmed.to_owned());
            }
        }
        if std::path::Path::new("/tmp/.X11-unix/X99").exists() {
            return Some(":99".to_owned());
        }
        if std::process::Command::new("Xvfb")
            .args([":99", "-screen", "0", "1920x1080x24", "-nolisten", "tcp"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            for _ in 0..30 {
                if std::path::Path::new("/tmp/.X11-unix/X99").exists() {
                    return Some(":99".to_owned());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    None
}

/// Reap a just-spawned Chromium whose launch failed before a
/// [`BrowserSession`] could take ownership (discovery/connect
/// errors): kill the whole process group, reap the leader, and
/// remove the ephemeral profile dir when one was created for this
/// launch. Persistent profile dirs (`ephemeral_dir == None`) are
/// never removed here. Without this, a failed launch leaks both
/// the process tree and its scratch dir (T28 F3).
pub(crate) fn reap_launched_child(child: &mut Child, ephemeral_dir: &Option<PathBuf>) {
    kill_tree(child.id() as i32);
    let _ = child.kill();
    let _ = child.wait();
    if let Some(dir) = ephemeral_dir {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Shared isolated-session launch for `browser.open` (ephemeral) and
/// `browser.open_profile` (persistent): spawn Chromium on `profile_path`,
/// attach with Fetch SSRF guard, register under `key`, return the
/// session summary. `profile_name` is `Some` only for persistent profiles.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn launch_isolated_session(
    ctx: &ToolContext,
    key: &str,
    stealth: bool,
    profile_path: PathBuf,
    ephemeral_dir: Option<PathBuf>,
    initial_url: Option<String>,
    profile_name: Option<&str>,
    private_allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<ToolOutput> {
    let port = free_port().await?;
    let chromium = find_chromium_binary()?;
    let profile_path = std::fs::canonicalize(&profile_path).unwrap_or(profile_path);
    let chromium_str = chromium.to_string_lossy().into_owned();
    let allow_private_fetch = allow_private_fetch_flag(false);
    let (proxy_addr, proxy_handle) = BrowserProxy::start(
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
    )?;
    let mut argv = chromium_argv(&chromium_str, port, &profile_path, Some(proxy_addr));
    let tail_url = argv.pop();
    if stealth {
        argv.push("--disable-blink-features=AutomationControlled".to_owned());
        argv.push("--window-size=1280,800".to_owned());
    }
    if let Some(u) = tail_url {
        argv.push(u);
    }
    let mut cmd = Command::new(&chromium);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(chromium_env(&profile_path))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_process_group(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            if let Some(dir) = &ephemeral_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(PrimeCortexError::Tool(format!(
                "browser session failed to spawn {}: {e}",
                chromium.display()
            )));
        }
    };
    let capture = StderrCapture::attach(&mut child);
    let ws_url = match discover_page_diag(
        &mut child,
        &capture,
        port,
        Duration::from_secs(12),
        "browser session",
    )
    .await
    {
        Ok(w) => w,
        Err(e) => {
            reap_launched_child(&mut child, &ephemeral_dir);
            return Err(e);
        }
    };
    let (ws, _) = match tokio_tungstenite::connect_async(&ws_url).await {
        Ok(v) => v,
        Err(e) => {
            reap_launched_child(&mut child, &ephemeral_dir);
            return Err(PrimeCortexError::Tool(format!(
                "browser session ws connect: {e}"
            )));
        }
    };
    let initial_target_id = ws_url.rsplit('/').next().unwrap_or_default().to_owned();
    let (cursor_tx, _) = tokio::sync::broadcast::channel(256);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: initial_url.clone().unwrap_or_default(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let conn = CdpConn::spawn(
        ws,
        frame_tx.clone(),
        meta_tx.clone(),
        Arc::clone(&diagnostics),
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
    );
    let mut sess = BrowserSession {
        proxy: Some(proxy_handle),
        owner: ctx.session_id.clone(),
        last_used_ms: now_ms(),
        child,
        conn,
        debug_port: port,
        active_target_id: initial_target_id,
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
    if stealth {
        apply_authentic_browser_identity(&mut sess).await;
        let _ = sess
            .cdp(
                "Page.addScriptToEvaluateOnNewDocument",
                serde_json::json!({ "source": STEALTH_INIT_SCRIPT }),
            )
            .await;
    }
    if let Some(ref u) = initial_url {
        sess.cdp("Page.navigate", serde_json::json!({ "url": u }))
            .await?;
        tokio::time::sleep(Duration::from_millis(900)).await;
    }
    let title = eval_string(&mut sess, "document.title")
        .await
        .unwrap_or_default();
    let current_url = eval_string(&mut sess, "location.href")
        .await
        .unwrap_or_else(|| initial_url.unwrap_or_default());
    let arc = Arc::new(tokio::sync::Mutex::new(sess));
    insert_browser_session(key, Arc::clone(&arc))?;
    let mut payload = serde_json::json!({
        "session": key,
        "url": current_url,
        "title": title,
        "stealth": stealth,
        "persistent_profile": profile_name.is_some(),
    });
    {
        let mut sess = arc.lock().await;
        if let Some(digest) = build_page_digest(&mut sess).await {
            payload["digest"] = digest;
        }
    }
    if let Some(name) = profile_name {
        payload["profile"] = serde_json::json!(name);
    }
    Ok(ToolOutput::ok(payload))
}
