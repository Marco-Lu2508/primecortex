//! MCP server management handlers and GitHub connect/status handlers.

use super::*;

pub(crate) async fn list_mcp_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    let raw_servers = crate::integrations::list_mcp_summaries(&dir).unwrap_or_default();
    let servers: Vec<serde_json::Value> = raw_servers
        .into_iter()
        .map(|s| {
            let mut v = serde_json::to_value(&s).unwrap_or_else(|_| serde_json::json!({}));
            if let Some(obj) = v.as_object_mut() {
                let exposure = obj
                    .get("exposure")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("direct");
                let enabled = exposure != "hidden" && exposure != "codemode";
                let status = if exposure == "codemode" {
                    "unsupported"
                } else if enabled {
                    "configured"
                } else {
                    "disabled"
                };
                obj.entry("enabled")
                    .or_insert_with(|| serde_json::json!(enabled));
                obj.entry("status")
                    .or_insert_with(|| serde_json::json!(status));
            }
            v
        })
        .collect();
    let github = crate::integrations::github_status(&dir);
    Json(serde_json::json!({
        "servers": servers,
        "presets": crate::integrations::MCP_PRESETS,
        "github": github,
    }))
}

#[derive(Deserialize)]
pub(crate) struct InstallMcpBody {
    pub(crate) preset: String,
    #[serde(default)]
    pub(crate) token: Option<String>,
    #[serde(default)]
    pub(crate) direct: bool,
}

pub(crate) async fn install_mcp_preset_handler(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: HeaderMap,
    Json(body): Json<InstallMcpBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let peer_ip = peer.0;
    // Installing an MCP preset persists a stdio command the agent
    // will spawn: step-up re-auth, audited.
    if !step_up_satisfied(&state, &headers, peer_ip).await {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "installing an MCP server requires step-up authentication (POST /api/auth/step-up)",
        ));
    }
    let srv = crate::integrations::install_mcp_preset(
        &dir,
        &body.preset,
        body.token.as_deref(),
        if body.direct { Some(false) } else { None },
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let actor = current_user_id(&state, &headers, peer_ip)
        .await
        .unwrap_or_else(|| "-".to_owned());
    super::security::audit_web_event(&state, "mcp_install_preset", &actor, &body.preset);
    Ok(Json(serde_json::json!({
        "installed": srv.name,
        "transport": srv.transport.as_str(),
        "exposure": srv.exposure.as_str(),
    })))
}

#[derive(Deserialize)]
pub(crate) struct AddCustomMcpBody {
    pub(crate) name: String,
    pub(crate) target: String,
    #[serde(default)]
    pub(crate) args: Vec<String>,
    #[serde(default)]
    pub(crate) auth_header: Option<String>,
    #[serde(default)]
    pub(crate) deferred: bool,
}

pub(crate) async fn add_custom_mcp_handler(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: HeaderMap,
    Json(body): Json<AddCustomMcpBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let peer_ip = peer.0;
    // A custom MCP entry persists a stdio command + args the agent
    // will execute: step-up re-auth, audited.
    if !step_up_satisfied(&state, &headers, peer_ip).await {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "adding an MCP server requires step-up authentication (POST /api/auth/step-up)",
        ));
    }
    let srv = crate::integrations::add_custom_mcp(
        &dir,
        &body.name,
        &body.target,
        body.args,
        body.auth_header,
        body.deferred,
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let actor = current_user_id(&state, &headers, peer_ip)
        .await
        .unwrap_or_else(|| "-".to_owned());
    super::security::audit_web_event(&state, "mcp_add", &actor, &body.name);
    Ok(Json(serde_json::json!({
        "added": srv.name,
        "transport": srv.transport.as_str(),
        "exposure": srv.exposure.as_str(),
    })))
}

pub(crate) async fn remove_mcp_handler(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let removed = crate::integrations::remove_mcp_server(&dir, &name)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    super::security::audit_web_event(&state, "mcp_remove", "web", &name);
    Ok(Json(serde_json::json!({"removed": removed, "name": name})))
}

pub(crate) async fn get_github_status(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    Json(serde_json::json!(crate::integrations::github_status(&dir)))
}

#[derive(Deserialize)]
pub(crate) struct ConnectGitHubBody {
    #[serde(default)]
    pub(crate) token: String,
    #[serde(default)]
    pub(crate) direct: bool,
}

pub(crate) async fn connect_github_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ConnectGitHubBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let tok = if body.token.trim().is_empty() {
        crate::integrations::detect_ambient_github_token()
            .map(|(t, _)| t)
            .ok_or_else(|| {
                err_json(
                    StatusCode::BAD_REQUEST,
                    "paste a GitHub PAT or log in with `gh auth login`",
                )
            })?
    } else {
        body.token
    };
    let status = crate::integrations::connect_github(&dir, &tok, body.direct)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    super::security::audit_web_event(&state, "github_connect", "web", "github");
    Ok(Json(serde_json::json!(status)))
}

pub(crate) async fn disconnect_github_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    crate::integrations::disconnect_github(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    super::security::audit_web_event(&state, "github_disconnect", "web", "github");
    Ok(Json(serde_json::json!({"disconnected": true})))
}
