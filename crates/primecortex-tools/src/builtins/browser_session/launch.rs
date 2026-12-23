//! Chromium binary discovery, stale-profile reclaim, Xvfb and session launch.
use super::*;

pub(crate) fn chromium_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(env_key)
                && !base.trim().is_empty()
            {
                let root = PathBuf::from(base.trim());
                out.push(root.join(r"Google\Chrome\Application\chrome.exe"));
                out.push(root.join(r"Microsoft\Edge\Application\msedge.exe"));
                out.push(root.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
                out.push(root.join(r"Chromium\Application\chrome.exe"));
            }
        }
        for fixed in [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
        ] {
            out.push(PathBuf::from(fixed));
        }
    }
    #[cfg(target_os = "macos")]
    {
        for app in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ] {
            out.push(PathBuf::from(app));
        }
    }
    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "microsoft-edge",
        "brave-browser",
        "/usr/bin/chromium",
        "/usr/bin/google-chrome",
        "/snap/bin/chromium",
    ] {
        out.push(PathBuf::from(name));
    }
    out
}

fn find_on_path(binary: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("where");
        c.arg(binary).creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("which");
        c.arg(binary);
        c
    };
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && PathBuf::from(l).is_file())
        .map(PathBuf::from)
}

pub(crate) fn find_chromium_binary() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("PRIMECORTEX_CHROMIUM")
        && !path.trim().is_empty()
    {
        return Ok(PathBuf::from(path.trim()));
    }
    for candidate in chromium_candidates() {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    #[cfg(windows)]
    let names = ["chrome.exe", "msedge.exe", "chromium.exe", "brave.exe"];
    #[cfg(not(windows))]
    let names = [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
        "microsoft-edge",
        "brave-browser",
    ];
    for name in names {
        if let Some(p) = find_on_path(name) {
            return Ok(p);
        }
    }
    Err(PrimeCortexError::Unsupported(
        "No Chromium browser found (checked Chrome, Edge, Brave, Chromium). \
         Install Chrome/Edge or set PRIMECORTEX_CHROMIUM."
            .into(),
    ))
}

/// Check if a local Chromium/Chrome binary is available for Live Browser sessions.
#[must_use]
pub fn web_browser_available() -> Option<String> {
    if native_browser().is_some() {
        return Some("desktop".to_owned());
    }
    find_chromium_binary()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

/// Absolute profile path for `--user-data-dir`. Windows canonical
/// paths carry a `\\\\?\\` prefix that Chromium does not accept as a
/// profile directory; it is removed for plain drive paths.
pub(crate) fn absolute_profile_path(path: PathBuf) -> PathBuf {
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    strip_verbatim_prefix(&canonical)
}

/// `\\\\?\\C:\\dir` -> `C:\\dir`; every other path is unchanged.
fn strip_verbatim_prefix(path: &std::path::Path) -> PathBuf {
    let text = path.to_string_lossy();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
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
    if let Some(shell) = native_browser() {
        let (profile, persistent) = match profile_name {
            Some(name) => (name.to_owned(), true),
            None => (isolated_profile(key), false),
        };
        // Re-opening replaces the session: drop the old one first so
        // its tabs do not linger next to the new one.
        close_browser_session(key).await;
        let sess = launch_native_session(
            shell,
            &ctx.session_id,
            &profile,
            persistent,
            initial_url.as_deref(),
            private_allowlist,
        )
        .await?;
        return register_isolated_session(key, sess, initial_url, stealth, profile_name).await;
    }
    let kind = preferred_cdp_transport();
    let port = if kind.is_pipe() {
        0
    } else {
        free_port().await?
    };
    let chromium = find_chromium_binary()?;
    let profile_path = absolute_profile_path(profile_path);
    let chromium_str = chromium.to_string_lossy().into_owned();
    let allow_private_fetch = allow_private_fetch_flag(false);
    let (proxy_addr, proxy_handle) = BrowserProxy::start(
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
    )?;
    let mut argv =
        chromium_argv_for_transport(kind, &chromium_str, port, &profile_path, Some(proxy_addr));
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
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
                "browser session failed to spawn {}: {e}",
                chromium.display()
            )));
        }
    };
    drop(pipe_child_ends);
    let capture = StderrCapture::attach(&mut child);
    let (cursor_tx, _) = tokio::sync::broadcast::channel(256);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: initial_url.clone().unwrap_or_default(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let fetch_policy = Arc::new(super::fetch_policy::FetchPolicy::for_session(
        &ctx.session_id,
        true,
    ));
    let launched = match connect_launched_cdp(
        kind,
        &mut child,
        &capture,
        port,
        Duration::from_secs(12),
        "browser session",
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
        owner: ctx.session_id.clone(),
        last_used_ms: now_ms(),
        child: Some(child),
        native: None,
        conn: launched.conn,
        debug_port: launched.debug_port,
        pipe_transport: launched.pipe,
        active_target_id: launched.target_id,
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
    register_isolated_session(key, sess, initial_url, stealth, profile_name).await
}

/// Register a freshly launched isolated session under `key` and build
/// the `browser.open` / `browser.open_profile` result.
async fn register_isolated_session(
    key: &str,
    mut sess: BrowserSession,
    initial_url: Option<String>,
    stealth: bool,
    profile_name: Option<&str>,
) -> Result<ToolOutput> {
    let title = eval_string(&mut sess, "document.title")
        .await
        .unwrap_or_default();
    let current_url = eval_string(&mut sess, "location.href")
        .await
        .unwrap_or_else(|| initial_url.unwrap_or_default());
    let arc = Arc::new(tokio::sync::Mutex::new(sess));
    if has_panel() {
        // The web UI shows it while the agent works.
        arc.lock().await.start_screencast().await;
    }
    insert_browser_session(key, Arc::clone(&arc))?;
    let mut payload = serde_json::json!({
        "session": key,
        "url": current_url,
        "title": title,
        "stealth": stealth,
        "persistent_profile": profile_name.is_some(),
    });
    let resolved_shape = current_result_shape();
    {
        let mut sess = arc.lock().await;
        match resolved_shape.shape {
            ResultShape::Outline => {
                let (outline, _digest) = build_page_outline_and_digest(&mut sess).await;
                payload["outline"] = serde_json::json!(outline);
                let text = payload["outline"].as_str().unwrap_or_default().to_owned();
                add_safety_fields(&mut payload, &text);
            }
            ResultShape::Lean => {
                if let Some(digest) = build_page_digest(&mut sess).await {
                    let text = digest
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_owned();
                    payload["digest"] = digest;
                    add_safety_fields(&mut payload, &text);
                }
            }
            ResultShape::Full => {
                if let Some(digest) = build_page_digest(&mut sess).await {
                    payload["digest"] = digest;
                }
            }
        }
    }
    add_shape_warning(&mut payload, &resolved_shape.warning);
    if let Some(name) = profile_name {
        payload["profile"] = serde_json::json!(name);
    }
    Ok(ToolOutput::ok(payload))
}

#[cfg(test)]
mod path_tests {
    use super::strip_verbatim_prefix;
    use std::path::Path;

    #[test]
    fn verbatim_drive_paths_lose_the_prefix_and_others_stay() {
        for (input, want) in [
            (r"\\?\C:\Users\a\profile", r"C:\Users\a\profile"),
            (r"\\?\UNC\server\share", r"\\?\UNC\server\share"),
            ("/home/a/profile", "/home/a/profile"),
        ] {
            assert_eq!(strip_verbatim_prefix(Path::new(input)), Path::new(want));
        }
    }
}
