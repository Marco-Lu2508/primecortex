//! Pipe-transport connection handshake and target listing (B6):
//! `Target.getTargets` + flattened attach for launched browsers,
//! and the page/OOPIF target listings both transports share
//! (CDP `Target.*` on the pipe, HTTP `/json/list` on TCP).
use super::*;

/// First page target id in a `Target.getTargets` result, if any.
#[must_use]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn first_page_target_id(targets: &serde_json::Value) -> Option<String> {
    targets
        .get("targetInfos")?
        .as_array()?
        .iter()
        .filter(|t| t.get("type").and_then(serde_json::Value::as_str) == Some("page"))
        .find_map(|t| t.get("targetId").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
}

/// Attach (flattened) to `target_id` over the pipe and point the
/// connection's page session at it. Returns the session id.
pub(crate) async fn pipe_attach_to_target(conn: &CdpConn, target_id: &str) -> Result<String> {
    let attach = conn
        .call_browser(
            "Target.attachToTarget",
            serde_json::json!({ "targetId": target_id, "flatten": true }),
        )
        .await?;
    let session_id = attach
        .get("sessionId")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            PrimeCortexError::Tool("browser pipe attach returned no sessionId".into())
        })?;
    conn.set_session_id(Some(session_id.clone()));
    Ok(session_id)
}

/// A connected launched-browser CDP endpoint.
pub(crate) struct LaunchedCdp {
    pub(crate) conn: Arc<CdpConn>,
    pub(crate) target_id: String,
    pub(crate) debug_port: u16,
    pub(crate) pipe: bool,
}

/// Connect to a just-spawned Chromium over `kind`'s transport:
/// TCP discovers the page ws URL over the loopback HTTP endpoint
/// (exit-aware, stderr-classified); pipe spawns the pipe reader
/// and performs the `Target.getTargets` + flattened attach
/// handshake (a dead child surfaces immediately via pipe EOF).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn connect_launched_cdp(
    kind: CdpTransport,
    child: &mut Child,
    capture: &StderrCapture,
    port: u16,
    budget: Duration,
    context: &str,
    frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
    meta_tx: watch::Sender<BrowserPageMeta>,
    diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
    allow_private_fetch: AllowPrivateFetch,
    private_allowlist: Arc<PrivateOriginAllowlist>,
    pipe_parent: Option<PipeParent>,
    policy: &super::fetch_policy::FetchPolicy,
) -> Result<LaunchedCdp> {
    #[cfg(not(unix))]
    let _ = pipe_parent;
    match kind {
        CdpTransport::Tcp => {
            let ws_url = discover_page_diag(child, capture, port, budget, context).await?;
            let (ws, _) = tokio_tungstenite::connect_async(&ws_url)
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("{context}: ws connect: {e}")))?;
            let target_id = ws_url.rsplit('/').next().unwrap_or_default().to_owned();
            let conn = CdpConn::spawn_with_policy(
                ws,
                frame_tx,
                meta_tx,
                diagnostics,
                allow_private_fetch,
                private_allowlist,
                policy.clone(),
            );
            Ok(LaunchedCdp {
                conn,
                target_id,
                debug_port: port,
                pipe: false,
            })
        }
        #[cfg(unix)]
        CdpTransport::Pipe => {
            let Some(parent) = pipe_parent else {
                return Err(PrimeCortexError::Tool(format!(
                    "{context}: pipe transport was not prepared for this launch"
                )));
            };
            let conn = CdpConn::spawn_pipe(
                parent.read,
                parent.write,
                frame_tx,
                meta_tx,
                diagnostics,
                allow_private_fetch,
                private_allowlist,
                policy.clone(),
            );
            let targets = tokio::time::timeout(
                budget,
                conn.call_browser("Target.getTargets", serde_json::json!({})),
            )
            .await
            .map_err(|_| {
                PrimeCortexError::Tool(format!(
                    "{context}: pipe Target.getTargets timed out after {budget:?}"
                ))
            })??;
            let target_id = first_page_target_id(&targets).ok_or_else(|| {
                PrimeCortexError::Tool(format!(
                    "{context}: pipe Target.getTargets returned no page target"
                ))
            })?;
            pipe_attach_to_target(&conn, &target_id).await?;
            Ok(LaunchedCdp {
                conn,
                target_id,
                debug_port: 0,
                pipe: true,
            })
        }
        #[cfg(not(unix))]
        CdpTransport::Pipe => Err(PrimeCortexError::Tool(format!(
            "{context}: pipe transport is unavailable on this platform \
             (set {env}=tcp)",
            env = super::pipe::CDP_TRANSPORT_ENV
        ))),
    }
}

/// List page targets for either transport: HTTP `/json/list` on
/// TCP, CDP `Target.getTargets` on the pipe.
pub(crate) async fn list_page_targets_for(
    conn: &CdpConn,
    pipe: bool,
    port: u16,
) -> Result<Vec<(String, String, String, String)>> {
    if pipe {
        let value = conn
            .call_browser("Target.getTargets", serde_json::json!({}))
            .await?;
        Ok(parse_pipe_targets(&value))
    } else {
        super::view::fetch_page_targets(port).await
    }
}

/// Parse a `Target.getTargets` result into `(id, title, url, "")`
/// tuples (no ws URL exists on the pipe transport).
fn parse_pipe_targets(value: &serde_json::Value) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for item in value
        .get("targetInfos")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if item.get("type").and_then(|v| v.as_str()) != Some("page") {
            continue;
        }
        let Some(tid) = item.get("targetId").and_then(|v| v.as_str()) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("New Tab")
            .to_owned();
        let url = item
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        out.push((tid.to_owned(), title, url, String::new()));
    }
    out
}

/// List OOPIF (`iframe`-type) targets for either transport as
/// `(target_id, url, ws_url)` tuples (`ws_url` empty on the pipe,
/// where per-target connections do not exist).
pub(crate) async fn list_oopif_targets(
    conn: &CdpConn,
    pipe: bool,
    port: u16,
) -> Vec<(String, String, String)> {
    if pipe {
        let Ok(value) = conn
            .call_browser("Target.getTargets", serde_json::json!({}))
            .await
        else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in value
            .get("targetInfos")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            if item.get("type").and_then(|v| v.as_str()) != Some("iframe") {
                continue;
            }
            let Some(tid) = item.get("targetId").and_then(|v| v.as_str()) else {
                continue;
            };
            let url = item
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            out.push((tid.to_owned(), url, String::new()));
        }
        out
    } else {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
        else {
            return Vec::new();
        };
        let Ok(resp) = client
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .await
        else {
            return Vec::new();
        };
        let Ok(targets) = resp.json::<Vec<serde_json::Value>>().await else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for t in targets
            .into_iter()
            .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("iframe"))
        {
            let (Some(tid), Some(ws)) = (
                t.get("id").and_then(|v| v.as_str()),
                t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            let url = t
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            out.push((tid.to_owned(), url, ws.to_owned()));
        }
        out
    }
}
