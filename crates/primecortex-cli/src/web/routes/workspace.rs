//! Workspace handlers: canvas artifacts, workspace file listing/
//! reading/diff, and the webhook trigger.

use super::*;

pub(crate) async fn list_canvas_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "artifacts": primecortex_tools::list_canvas_artifacts(),
    }))
}

#[derive(Deserialize)]
pub(crate) struct UpsertCanvasReq {
    pub(crate) title: String,
    #[serde(default = "default_canvas_kind")]
    pub(crate) kind: String,
    pub(crate) html: String,
}

pub(crate) fn default_canvas_kind() -> String {
    "page".to_owned()
}

pub(crate) async fn upsert_canvas_handler(
    Json(body): Json<UpsertCanvasReq>,
) -> Json<serde_json::Value> {
    let art = primecortex_tools::upsert_canvas_artifact(&body.title, &body.kind, &body.html);
    Json(serde_json::json!({ "ok": true, "artifact": art }))
}

pub(crate) async fn workspace_files_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let root = std::path::Path::new(&state.cwd);
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, ".git" | "target" | "node_modules" | ".venv" | "dist") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(root) {
                files.push(rel.to_string_lossy().into_owned());
                if files.len() >= 500 {
                    break;
                }
            }
        }
        if files.len() >= 500 {
            break;
        }
    }
    files.sort();
    let git_status = std::process::Command::new("git")
        .args(["status", "-s"])
        .current_dir(root)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    Json(serde_json::json!({ "cwd": state.cwd, "files": files, "git_status": git_status }))
}

#[derive(Deserialize)]
pub(crate) struct WorkspaceFileQuery {
    pub(crate) path: String,
}

pub(crate) async fn read_workspace_file(
    State(state): State<Arc<WebState>>,
    Query(q): Query<WorkspaceFileQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let root = std::fs::canonicalize(&state.cwd)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let target = std::fs::canonicalize(root.join(&q.path))
        .map_err(|_| err_json(StatusCode::NOT_FOUND, "file not found"))?;
    if !target.starts_with(&root) {
        return Err(err_json(StatusCode::FORBIDDEN, "path escapes workspace"));
    }
    let bytes = std::fs::read(&target)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let truncated = bytes.len() > 65_536;
    let content = String::from_utf8_lossy(&bytes[..bytes.len().min(65_536)]).into_owned();
    Ok(Json(serde_json::json!({
        "path": q.path,
        "content": content,
        "truncated": truncated,
    })))
}

pub(crate) async fn workspace_diff_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let root = std::path::Path::new(&state.cwd);
    let out = std::process::Command::new("git")
        .args(["diff", "HEAD"])
        .current_dir(root)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let capped: String = out.chars().take(65_536).collect();
    Json(serde_json::json!({ "diff": capped }))
}

pub(crate) async fn trigger_webhook(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(routine) = state.routines.get(&id).map_err(|e| store_err(&e))? else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown routine `{id}`"),
        ));
    };
    if !routine.enabled {
        return Err(err_json(StatusCode::CONFLICT, "routine is disabled"));
    }
    match &routine.trigger {
        RoutineTrigger::Webhook { secret_env, .. } => {
            if let Some(env_name) = secret_env.as_deref().filter(|s| !s.trim().is_empty()) {
                let secret = std::env::var(env_name).map_err(|_| {
                    err_json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &format!("webhook secret env `{env_name}` is not set"),
                    )
                })?;
                let sig = headers
                    .get("x-hub-signature-256")
                    .or_else(|| headers.get("x-primecortex-signature"))
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if !verify_webhook_hmac(&secret, &body, sig) {
                    return Err(err_json(
                        StatusCode::UNAUTHORIZED,
                        "invalid webhook HMAC signature",
                    ));
                }
            } else if let Some(expected) = &state.token
                && !token_matches(&headers, expected)
            {
                return Err(err_json(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized webhook call",
                ));
            }
        }
        _ => {
            if let Some(expected) = &state.token
                && !token_matches(&headers, expected)
            {
                return Err(err_json(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized routine call",
                ));
            }
        }
    }
    let payload_str = String::from_utf8_lossy(&body).to_string();
    let prompt = routine.render_prompt(&payload_str);
    let session = Session::new_draft(
        &state.provider_slug,
        &state.model,
        routine.cwd.clone().unwrap_or_else(|| state.cwd.clone()),
    );
    let mut history = Vec::new();
    let (tx, _rx) = mpsc::channel::<TurnUiEvent>(32);
    let outcome = state
        .runner
        .run_turn(
            session.id,
            &mut history,
            prompt,
            tx,
            state.approvals.clone(),
            &session.cwd,
            true,
        )
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    let _ = state.store.save(&session, &history);
    let _ = state.routines.mark_run(&id);
    Ok(Json(serde_json::json!({
        "routine": id,
        "session_id": session.id.to_string(),
        "text": outcome.text,
        "finished_cleanly": outcome.finished_cleanly,
    })))
}
