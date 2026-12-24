//! Tab list/new/switch/close surface for shared sessions.
use super::*;

type SharedSession = Arc<tokio::sync::Mutex<BrowserSession>>;

/// The shell binding of a session, when it lives in the desktop app.
async fn native_tab_of(arc: &SharedSession) -> Option<NativeTab> {
    arc.lock().await.native.clone()
}

/// Tabs of the session's own profile (never those of another one).
async fn native_tab_list(arc: &SharedSession, tab: &NativeTab) -> Result<Vec<BrowserTabInfo>> {
    let active = arc.lock().await.active_target_id.clone();
    let tabs = tab.shell.tabs(&tab.profile).await?;
    Ok(tabs
        .into_iter()
        .map(|t| BrowserTabInfo {
            active: t.target_id == active,
            target_id: t.target_id,
            title: t.title,
            url: t.url,
        })
        .collect())
}

async fn native_attach(arc: &SharedSession, tab: &NativeTab, target_id: &str) -> Result<()> {
    let mut s = arc.lock().await;
    let ws_url = tab.shell.ws_url(target_id);
    attach_session_to_target(&mut s, target_id, &ws_url).await
}

/// Require that `target_id` is a tab of the session's profile.
async fn native_require_tab(tab: &NativeTab, target_id: &str) -> Result<usize> {
    let tabs = tab.shell.tabs(&tab.profile).await?;
    if tabs.iter().any(|t| t.target_id == target_id) {
        Ok(tabs.len())
    } else {
        Err(PrimeCortexError::NotFound(format!(
            "browser tab {target_id:?} not found"
        )))
    }
}

/// List all open Chromium tabs inside a live shared browser session.
pub async fn web_browser_tabs(id: &str) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    if let Some(tab) = native_tab_of(&arc).await {
        return native_tab_list(&arc, &tab).await;
    }
    let (conn, pipe, port, active) = {
        let s = arc.lock().await;
        (
            Arc::clone(&s.conn),
            s.pipe_transport,
            s.debug_port,
            s.active_target_id.clone(),
        )
    };
    let targets = list_page_targets_for(&conn, pipe, port).await?;
    Ok(targets
        .into_iter()
        .map(|(tid, title, url, _)| BrowserTabInfo {
            active: tid == active,
            target_id: tid,
            title,
            url,
        })
        .collect())
}

/// Open a new tab inside the same persistent Chromium session and switch to it.
pub async fn web_browser_new_tab(id: &str, url: Option<&str>) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    if let Some(tab) = native_tab_of(&arc).await {
        let owner = arc.lock().await.owner.clone();
        let chat = Some(owner.as_str()).filter(|o| *o != SHARED_BROWSER_SESSION);
        let target_id = tab
            .shell
            .open_tab(&tab.profile, !tab.persistent, chat.unwrap_or_default())
            .await?;
        native_attach(&arc, &tab, &target_id).await?;
        if let Some(u) = url.map(str::trim).filter(|u| !u.is_empty()) {
            let mut s = arc.lock().await;
            s.cdp("Page.navigate", serde_json::json!({ "url": u }))
                .await?;
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
        return native_tab_list(&arc, &tab).await;
    }
    let (conn, pipe, port) = {
        let s = arc.lock().await;
        (Arc::clone(&s.conn), s.pipe_transport, s.debug_port)
    };
    let target_url = url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or("https://www.google.com");
    if pipe {
        let created = conn
            .call_browser(
                "Target.createTarget",
                serde_json::json!({ "url": target_url }),
            )
            .await?;
        let tid = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::Tool("browser new_tab missing target id".into()))?
            .to_owned();
        {
            let mut s = arc.lock().await;
            attach_session_to_target_pipe(&mut s, &tid).await?;
        }
        tokio::time::sleep(Duration::from_millis(350)).await;
        return web_browser_tabs(id).await;
    }
    let target_url = target_url.to_owned();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("browser new_tab client: {e}")))?;
    let endpoint = format!("http://127.0.0.1:{port}/json/new?{target_url}");
    let created: serde_json::Value = client
        .put(&endpoint)
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser new_tab request: {e}")))?
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("browser new_tab json: {e}")))?;
    let tid = created
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| PrimeCortexError::Tool("browser new_tab missing target id".into()))?
        .to_owned();
    let ws_url = created
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| PrimeCortexError::Tool("browser new_tab missing ws url".into()))?
        .to_owned();
    {
        let mut s = arc.lock().await;
        attach_session_to_target(&mut s, &tid, &ws_url).await?;
    }
    tokio::time::sleep(Duration::from_millis(350)).await;
    web_browser_tabs(id).await
}

/// Switch the active tab of a shared Chromium session (both UI stream and agent tools switch).
pub async fn web_browser_switch_tab(id: &str, target_id: &str) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    if let Some(tab) = native_tab_of(&arc).await {
        native_require_tab(&tab, target_id).await?;
        native_attach(&arc, &tab, target_id).await?;
        tab.shell
            .request(serde_json::json!({ "op": "activate", "target_id": target_id }))
            .await?;
        return native_tab_list(&arc, &tab).await;
    }
    let (conn, pipe, port) = {
        let s = arc.lock().await;
        (Arc::clone(&s.conn), s.pipe_transport, s.debug_port)
    };
    let targets = list_page_targets_for(&conn, pipe, port).await?;
    let (_, _, _, ws_url) = targets
        .iter()
        .find(|(tid, _, _, _)| tid == target_id)
        .cloned()
        .ok_or_else(|| {
            PrimeCortexError::NotFound(format!("browser tab {target_id:?} not found"))
        })?;
    if pipe {
        let mut s = arc.lock().await;
        attach_session_to_target_pipe(&mut s, target_id).await?;
        let _ = s.cdp("Page.bringToFront", serde_json::json!({})).await;
        drop(s);
        return web_browser_tabs(id).await;
    }
    let client = reqwest::Client::new();
    let _ = client
        .get(format!("http://127.0.0.1:{port}/json/activate/{target_id}"))
        .send()
        .await;
    {
        let mut s = arc.lock().await;
        attach_session_to_target(&mut s, target_id, &ws_url).await?;
    }
    web_browser_tabs(id).await
}

/// Close one tab inside a shared Chromium session; closes the browser if it was the last tab.
pub async fn web_browser_close_tab(id: &str, target_id: &str) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    if let Some(tab) = native_tab_of(&arc).await {
        if native_require_tab(&tab, target_id).await? <= 1 && !tab.persistent {
            let _ = web_browser_close(id);
            return Ok(Vec::new());
        }
        let was_active = arc.lock().await.active_target_id == target_id;
        tab.shell
            .request(serde_json::json!({ "op": "close", "target_id": target_id }))
            .await?;
        if was_active {
            match tab.shell.tabs(&tab.profile).await?.first() {
                Some(next) => native_attach(&arc, &tab, &next.target_id).await?,
                None => {
                    let _ = web_browser_close(id);
                    return Ok(Vec::new());
                }
            }
        }
        return native_tab_list(&arc, &tab).await;
    }
    let (conn, pipe, port, was_active) = {
        let s = arc.lock().await;
        (
            Arc::clone(&s.conn),
            s.pipe_transport,
            s.debug_port,
            s.active_target_id == target_id,
        )
    };
    let targets = list_page_targets_for(&conn, pipe, port).await?;
    if targets.len() <= 1 {
        let _ = web_browser_close(id);
        return Ok(Vec::new());
    }
    let next = targets
        .iter()
        .find(|(tid, _, _, _)| tid != target_id)
        .cloned();
    if pipe {
        if was_active && let Some((ntid, _, _, _)) = next {
            let mut s = arc.lock().await;
            let _ = attach_session_to_target_pipe(&mut s, &ntid).await;
        }
        let _ = conn
            .call_browser(
                "Target.closeTarget",
                serde_json::json!({ "targetId": target_id }),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        return web_browser_tabs(id).await;
    }
    if was_active && let Some((ntid, _, _, nws)) = next {
        let mut s = arc.lock().await;
        let _ = attach_session_to_target(&mut s, &ntid, &nws).await;
    }
    let _ = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}/json/close/{target_id}"))
        .send()
        .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    web_browser_tabs(id).await
}

/// Close and terminate a live shared browser session.
///
/// Removes the registry entry and shuts the session down
/// immediately when its lock is free (the common case: the caller
/// just released it); when a tool still holds the lock, the
/// session's `Drop` performs the same stop once the last
/// clone is released. Either way the Chromium process tree is
/// killed and the ephemeral profile dir removed — never left for
/// process exit, which would orphan the tree on init.
pub fn web_browser_close(id: &str) -> Result<bool> {
    let removed = {
        let mut table = sessions_table()
            .lock()
            .map_err(|_| PrimeCortexError::Tool("browser sessions lock poisoned".into()))?;
        table.remove(id)
    };
    forget_last_browser_session(id);
    if let Some(arc) = &removed {
        stop_session_sync(arc);
    }
    Ok(removed.is_some())
}
