//! Session handlers: health/index shell, session CRUD, subagent
//! control, and turn cancellation.

use super::*;

// ---------------------------------------------------------------------------
// Handlers: health / index / sessions
// ---------------------------------------------------------------------------

pub(crate) async fn health(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let raw = state.provider_slug.as_str();
    let is_unconfigured = raw.trim().is_empty() || raw.eq_ignore_ascii_case("fake");
    let canonical = if is_unconfigured {
        "none"
    } else {
        primecortex_provider::canonical_provider_slug(raw)
    };
    let model = if is_unconfigured || state.model.eq_ignore_ascii_case("fake-model") {
        ""
    } else {
        state.model.as_str()
    };
    Json(serde_json::json!({
        "ok": true,
        "configured": !is_unconfigured,
        "provider": canonical,
        "provider_raw": if is_unconfigured { "none" } else { raw },
        "model": model,
        "token_required": state.token.is_some(),
        "auth": if state.token.is_some() { "token (Bearer or X-PrimeCortex-Token)" } else { "none (loopback only — set PRIMECORTEX_WEB_TOKEN)" },
    }))
}

pub(crate) async fn index() -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
        .into_response()
}

pub(crate) fn session_json(s: &Session) -> serde_json::Value {
    serde_json::json!({
        "id": s.id.to_string(),
        "title": s.title,
        "state": serde_json::to_value(s.state).unwrap_or(serde_json::Value::Null),
        "provider": s.provider,
        "model": s.model,
        "cwd": s.cwd,
        "created_at": s.created_at,
        "updated_at": s.updated_at,
    })
}

pub(crate) async fn list_sessions(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let sessions = state
        .store
        .list()
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let running = state.running_turns.lock().await;
    let items: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let mut v = session_json(s);
            v["running"] = serde_json::json!(running.contains(&s.id));
            let waiting = state.approvals.pending_count_for_session(&s.id.to_string());
            v["waiting"] = serde_json::json!(waiting > 0);
            v
        })
        .collect();
    Ok(Json(serde_json::json!({
        "sessions": items,
    })))
}

pub(crate) async fn create_session(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let session = Session::new_draft(
        state.provider_slug.clone(),
        state.model.clone(),
        state.cwd.clone(),
    );
    state
        .store
        .save(&session, &[])
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({"session": session_json(&session)})))
}

pub(crate) async fn get_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    // Without the turn lock: a running turn holds it until it is done, and
    // the chat must open meanwhile.
    let live = state.live_turns.lock().await.get(&id).cloned();
    let live = live.filter(|turn| !turn.is_finished());
    let (session, messages) = state.store.load(id).map_err(|e| store_err(&e))?;
    let live = live.map(|turn| {
        serde_json::json!({
            "from": turn.from.get().copied().unwrap_or(messages.len()),
            "text": turn.text,
        })
    });
    Ok(Json(serde_json::json!({
        "session": session_json(&session),
        "messages": messages,
        // A turn is running: what belongs to it comes from `/stream`.
        "live": live,
    })))
}

#[derive(Deserialize)]
pub(crate) struct RenameSessionBody {
    pub(crate) title: String,
}

pub(crate) async fn rename_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<RenameSessionBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    let trimmed = truncate_title(&body.title, 80);
    if trimmed.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "title must not be empty"));
    }
    // WEB-5: serialize with a running turn — load+save under the
    // per-session turn lock so a rename cannot overwrite the
    // running turn's persisted history with a stale snapshot.
    let lock = state.turn_lock(id).await;
    let _guard = lock.lock().await;
    let (mut session, messages) = state.store.load(id).map_err(|e| store_err(&e))?;
    session.title = Some(trimmed);
    session.updated_at = chrono::Utc::now().timestamp();
    state
        .store
        .save(&session, &messages)
        .map_err(|e| store_err(&e))?;
    Ok(Json(
        serde_json::json!({ "session": session_json(&session) }),
    ))
}

pub(crate) async fn delete_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    // WEB-5: serialize with a running turn so the next sink save
    // cannot resurrect a just-deleted session.
    let lock = state.turn_lock(id).await;
    let _guard = lock.lock().await;
    state.store.delete(id).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"deleted": id.to_string()})))
}

pub(crate) async fn fork_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    // WEB-5: copy under the turn lock so the fork cannot snapshot
    // a history mid-save from a running turn.
    let lock = state.turn_lock(id).await;
    let _guard = lock.lock().await;
    let (forked, _) = state.store.fork(id, None).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"session": session_json(&forked)})))
}

pub(crate) async fn compact_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    // WEB-5: load+compact+save under the turn lock.
    let lock = state.turn_lock(id).await;
    let _guard = lock.lock().await;
    let (session, history) = state.store.load(id).map_err(|e| store_err(&e))?;
    let before_messages = history.len();
    let before_tokens: usize = history
        .iter()
        .map(primecortex_core::estimate_message_tokens)
        .sum();
    let compacted = primecortex_core::compact(history, 8);
    let after_messages = compacted.len();
    let after_tokens: usize = compacted
        .iter()
        .map(primecortex_core::estimate_message_tokens)
        .sum();
    state
        .store
        .save(&session, &compacted)
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "session_id": id.to_string(),
        "before_messages": before_messages,
        "after_messages": after_messages,
        "saved_tokens": before_tokens.saturating_sub(after_tokens),
    })))
}

pub(crate) async fn list_subagents(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let items = state.subagents.list();
    Json(serde_json::json!({
        "count": items.len(),
        "active": state.subagents.active_count(),
        "max_depth": primecortex_core::DEFAULT_SUBAGENT_MAX_DEPTH,
        "subagents": items,
    }))
}

#[derive(Deserialize)]
pub(crate) struct SubagentMsgBody {
    pub(crate) message: String,
}

pub(crate) async fn steer_subagent(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<SubagentMsgBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.subagents.steer(&id, &body.message) {
        Ok(snap) => Ok(Json(serde_json::json!({"steered": true, "subagent": snap}))),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e)),
    }
}

pub(crate) async fn continue_subagent_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<SubagentMsgBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.subagents.continue_subagent(&id, &body.message) {
        Ok(sid) => Ok(Json(serde_json::json!({
            "continued": true,
            "subagent": state.subagents.get(&sid),
        }))),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e)),
    }
}

pub(crate) async fn stop_subagent_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.subagents.stop(&id) {
        Ok(snap) => Ok(Json(serde_json::json!({"stopped": true, "subagent": snap}))),
        Err(e) => Err(err_json(StatusCode::NOT_FOUND, &e)),
    }
}

pub(crate) async fn cancel_session_turn(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    let cancelled = state.remote.cancel_turn(id).await;
    Ok(Json(
        serde_json::json!({"cancelled": cancelled, "session_id": id.to_string()}),
    ))
}
