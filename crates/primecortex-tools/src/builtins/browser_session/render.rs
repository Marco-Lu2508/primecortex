//! One-shot rendered fetch through an isolated session.
use super::*;

/// Ephemeral one-shot render on the session core (`browser.fetch`):
/// spawn Chromium with a scrubbed env + ephemeral profile, attach a
/// `BrowserSession`, navigate with Fetch SSRF interception active,
/// extract `innerText` + title, then reap the process and profile
/// (via `BrowserSession` drop). Returns `(title, text)`.
pub(crate) async fn fetch_rendered_via_session(
    binary: &str,
    target: &str,
    allow_private: bool,
    budget: Duration,
    private_allowlist: Arc<PrivateOriginAllowlist>,
) -> Result<(Option<String>, String)> {
    let kind = preferred_cdp_transport();
    let port = if kind.is_pipe() {
        0
    } else {
        free_port().await?
    };
    let profile_dir = ephemeral_profile_dir();
    std::fs::create_dir_all(&profile_dir).map_err(|e| {
        PrimeCortexError::Tool(format!("browser.fetch: create ephemeral profile: {e}"))
    })?;
    let allow_private_fetch = allow_private_fetch_flag(allow_private);
    let (proxy_addr, proxy_handle) = BrowserProxy::start(
        Arc::clone(&allow_private_fetch),
        Arc::clone(&private_allowlist),
    )?;
    let argv = chromium_argv_for_transport(kind, binary, port, &profile_dir, Some(proxy_addr));
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .envs(chromium_env(&profile_dir))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (mut pipe_parent, pipe_child_ends) = if kind.is_pipe() {
        prepare_pipe_launch_std(&mut cmd)?
    } else {
        configure_process_group(&mut cmd);
        (None, None)
    };
    let mut child = cmd.spawn().map_err(|e| {
        let _ = std::fs::remove_dir_all(&profile_dir);
        PrimeCortexError::Tool(format!("browser.fetch: cannot spawn {binary:?}: {e}"))
    })?;
    // Bounded stderr capture + exit-aware discovery: a Chromium
    // that dies at launch (for example no usable sandbox) fails
    // fast with a classified hint instead of after the full budget.
    drop(pipe_child_ends);
    let capture = StderrCapture::attach(&mut child);
    let (cursor_tx, _) = tokio::sync::broadcast::channel(16);
    let (frame_tx, _) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: target.to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    // No chat to ask here: only blocked sites are refused.
    let fetch_policy = Arc::new(super::fetch_policy::FetchPolicy::for_session(
        "browser.fetch",
        false,
    ));
    let launched = match connect_launched_cdp(
        kind,
        &mut child,
        &capture,
        port,
        budget,
        "browser.fetch",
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
            reap_launched_child(&mut child, &Some(profile_dir.clone()));
            return Err(e);
        }
    };
    let mut sess = BrowserSession {
        proxy: Some(proxy_handle),
        owner: "browser.fetch".to_owned(),
        last_used_ms: now_ms(),
        child: Some(child),
        native: None,
        conn: launched.conn,
        debug_port: launched.debug_port,
        pipe_transport: launched.pipe,
        active_target_id: launched.target_id,
        ephemeral_dir: Some(profile_dir),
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
    let _ = sess.cdp("Page.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Runtime.enable", serde_json::json!({})).await;
    let _ = sess.cdp("Network.enable", serde_json::json!({})).await;
    sess.enable_fetch_guard().await;
    let _ = sess.cdp("DOM.enable", serde_json::json!({})).await;
    let nav = sess
        .cdp("Page.navigate", serde_json::json!({ "url": target }))
        .await?;
    if let Some(err_text) = nav.get("errorText").and_then(serde_json::Value::as_str)
        && !err_text.is_empty()
    {
        return Err(PrimeCortexError::Tool(format!(
            "browser.fetch: navigation failed: {err_text}"
        )));
    }
    // Settle-wait for document completion (bounded; mirrors the old
    // load-event wait): evaluate anyway on timeout, like before.
    let settle = Duration::from_secs(10).min(budget);
    let deadline = std::time::Instant::now() + settle;
    while std::time::Instant::now() < deadline {
        if eval_string(&mut sess, "document.readyState")
            .await
            .as_deref()
            == Some("complete")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let res = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({
                "expression": "(() => ({title: document.title || '', text: (document.body ? document.body.innerText : '')}))()",
                "returnByValue": true,
            }),
        )
        .await?;
    let value = res
        .pointer("/result/value")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let rendered = extract_rendered_text(&value).ok_or_else(|| {
        PrimeCortexError::Tool(
            "browser.fetch: Runtime.evaluate returned no rendered text".to_owned(),
        )
    })?;
    drop(sess); // kills Chromium + removes the ephemeral profile
    Ok(rendered)
}
