//! One browser per chat, so chats can work at the same time.
//!
//! `"shared"` belongs to the chat that uses it first. Another chat gets a
//! session under its own id: a private browser, or with full access its
//! own tab in the user's browser. In the desktop app every chat has its
//! own tab from the start.
use super::*;

/// The chat that works in `"shared"`.
static SHARED_CHAT: Mutex<Option<String>> = Mutex::new(None);

fn shared_chat() -> std::sync::MutexGuard<'static, Option<String>> {
    SHARED_CHAT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Nobody works in `"shared"` any more: it was closed or replaced.
pub(crate) fn release_shared() {
    *shared_chat() = None;
}

/// Remember that this chat works in `"shared"`, unless another one does.
pub(crate) fn claim_shared(ctx: &ToolContext) {
    if shared_is_free(ctx) {
        *shared_chat() = Some(ctx.session_id.clone());
    }
}

/// Whether this chat may work in `"shared"`.
pub(crate) fn shared_is_free(ctx: &ToolContext) -> bool {
    if native_browser().is_some() {
        return false;
    }
    let taken = shared_chat()
        .as_ref()
        .is_some_and(|chat| *chat != ctx.session_id);
    if !taken {
        return true;
    }
    let Ok(arc) = lookup_web_browser(SHARED_BROWSER_SESSION) else {
        return true;
    };
    // The panel of the user: looking at it is not bound to a chat.
    let users = stream_views()
        .get(SHARED_BROWSER_SESSION)
        .is_some_and(|v| v.persistent);
    if users && !has_full_access(ctx) {
        return true;
    }
    // Held while a tool runs, so a free lock with an old time is unused.
    arc.try_lock()
        .is_ok_and(|s| now_ms().saturating_sub(s.last_used_ms) > BROWSER_SESSION_IDLE_TTL_MS)
}

/// Session for a chat that has none yet.
pub(crate) fn new_session_key(ctx: &ToolContext) -> String {
    if shared_is_free(ctx) {
        SHARED_BROWSER_SESSION.to_owned()
    } else {
        ctx.session_id.clone()
    }
}

/// Show `url` in the chat's own tab of the user's browser, which runs as
/// `"shared"`. The tab has its own connection, so chats do not wait for
/// each other or type into each other's page.
pub(crate) async fn open_own_tab(ctx: &ToolContext, url: Option<&str>) -> Result<String> {
    let key = ctx.session_id.clone();
    if let Ok(arc) = lookup_web_browser(&key) {
        let mut s = arc.lock().await;
        if !s.tab_closed() {
            refresh_policy(&s, ctx);
            if let Some(u) = url {
                s.cdp("Page.navigate", serde_json::json!({ "url": u }))
                    .await?;
            }
            return Ok(key);
        }
    }
    close_browser_session(&key).await;
    let shared = lookup_web_browser(SHARED_BROWSER_SESSION)?;
    let mut sess = shared.lock().await.with_own_tab(&key).await?;
    refresh_policy(&sess, ctx);
    if let Some(u) = url {
        sess.cdp("Page.navigate", serde_json::json!({ "url": u }))
            .await?;
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
    insert_browser_session(&key, Arc::new(tokio::sync::Mutex::new(sess)))?;
    Ok(key)
}

impl BrowserSession {
    /// Whether this is a tab in a browser that something else started,
    /// and that tab is gone.
    pub(crate) fn tab_closed(&self) -> bool {
        self.child.is_none() && self.conn.is_closed()
    }

    /// A new tab of the same browser as a session of its own.
    async fn with_own_tab(&self, owner: &str) -> Result<Self> {
        let missing = |what: &str| PrimeCortexError::Tool(format!("browser new tab: no {what}"));
        let (cursor_tx, _) = tokio::sync::broadcast::channel(256);
        let (frame_tx, _) = watch::channel(None);
        let (meta_tx, _) = watch::channel(BrowserPageMeta {
            url: String::new(),
            title: String::new(),
            width: self.width,
            height: self.height,
        });
        let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let fetch_policy = Arc::new(super::fetch_policy::FetchPolicy::for_session(owner, false));
        let (conn, target_id) = if self.pipe_transport {
            // In a window of its own: a tab in the background is not drawn.
            let created = self
                .conn
                .call_browser(
                    "Target.createTarget",
                    serde_json::json!({ "url": "about:blank", "newWindow": true }),
                )
                .await?;
            let id = created["targetId"]
                .as_str()
                .ok_or_else(|| missing("target id"))?
                .to_owned();
            let conn = CdpConn::fork(
                &self.conn,
                frame_tx.clone(),
                meta_tx.clone(),
                Arc::clone(&diagnostics),
                Arc::clone(&self.allow_private_fetch),
                Arc::clone(&self.private_allowlist),
                (*fetch_policy).clone(),
            );
            pipe_attach_to_target(&conn, &id).await?;
            (conn, id)
        } else {
            let failed =
                |e: reqwest::Error| PrimeCortexError::Tool(format!("browser new tab: {e}"));
            let created: serde_json::Value = reqwest::Client::builder()
                .timeout(Duration::from_secs(8))
                .build()
                .map_err(failed)?
                .put(format!(
                    "http://127.0.0.1:{}/json/new?about:blank",
                    self.debug_port
                ))
                .send()
                .await
                .map_err(failed)?
                .json()
                .await
                .map_err(failed)?;
            let id = created["id"].as_str().ok_or_else(|| missing("target id"))?;
            let ws_url = created["webSocketDebuggerUrl"]
                .as_str()
                .ok_or_else(|| missing("address"))?;
            let (ws, _) = tokio_tungstenite::connect_async(ws_url)
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("browser new tab: {e}")))?;
            let conn = CdpConn::spawn_with_policy(
                ws,
                frame_tx.clone(),
                meta_tx.clone(),
                Arc::clone(&diagnostics),
                Arc::clone(&self.allow_private_fetch),
                Arc::clone(&self.private_allowlist),
                (*fetch_policy).clone(),
            );
            (conn, id.to_owned())
        };
        let mut sess = Self {
            proxy: None,
            owner: owner.to_owned(),
            last_used_ms: now_ms(),
            child: None,
            native: None,
            conn,
            debug_port: self.debug_port,
            pipe_transport: self.pipe_transport,
            active_target_id: target_id.clone(),
            ephemeral_dir: None,
            width: self.width,
            height: self.height,
            dpr: self.dpr,
            cursor_x: f64::from(self.width) / 2.0,
            cursor_y: f64::from(self.height) / 2.0,
            refs: HashMap::new(),
            last_ax_snapshot: None,
            last_consent_banner: None,
            last_screenshot_hash: None,
            digest_cache: HashMap::new(),
            diagnostics,
            diagnostics_seen_ts: 0,
            agent_created_tabs: std::collections::HashSet::new(),
            kept_tabs: std::collections::HashSet::new(),
            allow_private_fetch: Arc::clone(&self.allow_private_fetch),
            private_allowlist: Arc::clone(&self.private_allowlist),
            fetch_policy,
            cursor_tx,
            frame_tx,
            meta_tx,
        };
        super::view::enable_current_target(&mut sess, &target_id).await;
        // Pages behave as if the user were looking at them.
        let _ = sess
            .cdp(
                "Emulation.setFocusEmulationEnabled",
                serde_json::json!({ "enabled": true }),
            )
            .await;
        Ok(sess)
    }
}

#[cfg(test)]
#[path = "chat_session_tests.rs"]
mod tests;
