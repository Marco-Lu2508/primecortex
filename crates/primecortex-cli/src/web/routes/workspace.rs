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

/// Serve one canvas artifact as a standalone document
/// (`GET /ui/canvas/{id}`) under [`ARTIFACT_CSP`]: the artifact's
/// inline script/style is allowed only on this route, `sandbox
/// allow-scripts` keeps it in an opaque origin (no same-origin
/// access, `connect-src 'none'` blocks `/api`), and the parent
/// page embeds it with an iframe `sandbox="allow-scripts"` attr.
/// Behind the token gate like the rest of the API (WEB-4 — the
/// iframe rides on the authenticated page and sends the session
/// cookie); an unknown id is a 404.
pub(crate) async fn get_canvas_artifact_handler(AxPath(id): AxPath<String>) -> Response {
    match primecortex_tools::list_canvas_artifacts()
        .iter()
        .find(|art| art.id == id)
    {
        Some(art) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CONTENT_SECURITY_POLICY, ARTIFACT_CSP),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            art.html.clone(),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "unknown canvas artifact"})),
        )
            .into_response(),
    }
}

/// Walk `root` collecting relative file paths (WEB-11): symlinks
/// are never followed or listed (`DirEntry::file_type` does not
/// traverse links, so a symlink cycle cannot spin the handler),
/// and a total-entries cap bounds the synchronous walk.
pub(crate) fn collect_workspace_files(root: &std::path::Path) -> Vec<String> {
    const MAX_FILES: usize = 500;
    const MAX_ENTRIES: usize = 10_000;
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                break;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, ".git" | "target" | "node_modules" | ".venv" | "dist") {
                continue;
            }
            if file_type.is_dir() {
                stack.push(p);
            } else if file_type.is_file()
                && let Ok(rel) = p.strip_prefix(root)
            {
                files.push(rel.to_string_lossy().into_owned());
                if files.len() >= MAX_FILES {
                    break;
                }
            }
        }
        if files.len() >= MAX_FILES || visited > MAX_ENTRIES {
            break;
        }
    }
    files.sort();
    files
}

pub(crate) async fn workspace_files_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let root = std::path::Path::new(&state.cwd);
    let files = collect_workspace_files(root);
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
            let configured_env = secret_env.as_deref().filter(|s| !s.trim().is_empty());
            let secret: Option<String> = match configured_env {
                Some(env_name) => Some(std::env::var(env_name).map_err(|_| {
                    err_json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &format!("webhook secret env `{env_name}` is not set"),
                    )
                })?),
                None => None,
            };
            match secret {
                Some(secret) => {
                    // Shared verifier (orchestrate): signature must
                    // cover `timestamp.body` within ±300 s, unless the
                    // routine opted into the legacy body-only form via
                    // `legacy_signature = true` on the RoutineSpec.
                    let ts_header = headers
                        .get("x-primecortex-timestamp")
                        .and_then(|v| v.to_str().ok());
                    let sig = headers
                        .get("x-primecortex-signature")
                        .or_else(|| headers.get("x-hub-signature-256"))
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let now = chrono::Utc::now().timestamp();
                    if !verify_webhook_hmac_at(
                        &secret,
                        &body,
                        sig,
                        ts_header,
                        now,
                        routine.legacy_signature,
                    ) {
                        return Err(err_json(
                            StatusCode::UNAUTHORIZED,
                            "invalid webhook HMAC signature",
                        ));
                    }
                }
                None => match state.token.as_deref() {
                    Some(expected) => {
                        if !token_matches(&headers, expected) {
                            return Err(err_json(
                                StatusCode::UNAUTHORIZED,
                                "unauthorized webhook call",
                            ));
                        }
                    }
                    // Fail closed: no secret and no token configured
                    // must never run an unauthenticated agent turn.
                    None => {
                        return Err(err_json(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "webhook authentication is not configured (set a routine secret env or PRIMECORTEX_WEB_TOKEN)",
                        ));
                    }
                },
            }
        }
        _ => match state.token.as_deref() {
            Some(expected) => {
                if !token_matches(&headers, expected) {
                    return Err(err_json(
                        StatusCode::UNAUTHORIZED,
                        "unauthorized routine call",
                    ));
                }
            }
            None => {
                return Err(err_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "routine authentication is not configured (set PRIMECORTEX_WEB_TOKEN)",
                ));
            }
        },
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
    let turn_fut = state.runner.run_turn(
        session.id,
        &mut history,
        prompt,
        tx,
        state.approvals.clone(),
        &session.cwd,
        true,
    );
    let outcome = match tokio::time::timeout(
        std::time::Duration::from_secs(web_turn_timeout_secs()),
        turn_fut,
    )
    .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return Err(err_json(StatusCode::INTERNAL_SERVER_ERROR, &e)),
        Err(_) => {
            return Err(err_json(
                StatusCode::REQUEST_TIMEOUT,
                "webhook turn exceeded the web budget and was stopped",
            ));
        }
    };
    let _ = state.store.save(&session, &history);
    let _ = state.routines.mark_run(&id);
    let proactive_queued =
        super::super::proactive_events::queue_matching_webhook_events(&state.proactive, &id);
    Ok(Json(serde_json::json!({
        "routine": id,
        "session_id": session.id.to_string(),
        "text": outcome.text,
        "finished_cleanly": outcome.finished_cleanly,
        "proactive_queued": proactive_queued,
    })))
}
