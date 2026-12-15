//! Tab list/new/switch/close surface for shared sessions.
use super::*;

/// List all open Chromium tabs inside a live shared browser session.
pub async fn web_browser_tabs(id: &str) -> Result<Vec<BrowserTabInfo>> {
    let arc = lookup_web_browser(id)?;
    let (port, active) = {
        let s = arc.lock().await;
        (s.debug_port, s.active_target_id.clone())
    };
    let targets = fetch_page_targets(port).await?;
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
    let port = { arc.lock().await.debug_port };
    let target_url = url
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .unwrap_or("https://www.google.com");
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
    let port = { arc.lock().await.debug_port };
    let targets = fetch_page_targets(port).await?;
    let (_, _, _, ws_url) = targets
        .into_iter()
        .find(|(tid, _, _, _)| tid == target_id)
        .ok_or_else(|| {
            PrimeCortexError::NotFound(format!("browser tab {target_id:?} not found"))
        })?;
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
    let (port, was_active) = {
        let s = arc.lock().await;
        (s.debug_port, s.active_target_id == target_id)
    };
    let targets = fetch_page_targets(port).await?;
    if targets.len() <= 1 {
        let _ = web_browser_close(id);
        return Ok(Vec::new());
    }
    let next = targets
        .iter()
        .find(|(tid, _, _, _)| tid != target_id)
        .cloned();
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
/// session's `Drop` performs the same shutdown once the last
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
    if let Some(arc) = &removed {
        shutdown_session_sync(arc);
    }
    Ok(removed.is_some())
}
