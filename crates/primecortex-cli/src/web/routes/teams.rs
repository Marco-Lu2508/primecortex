//! Multi-container team collaboration and shared knowledge sync
//! handlers.

use super::*;

// ---------------------------------------------------------------------------
// Multi-Container Team Collaboration & Shared Knowledge Sync API
// ---------------------------------------------------------------------------

pub(crate) fn get_team_store(
    state: &WebState,
) -> Result<Arc<primecortex_vault::TeamSyncStore>, (StatusCode, Json<serde_json::Value>)> {
    if let Some(ref ts) = state.team_sync {
        return Ok(Arc::clone(ts));
    }
    let dir = state
        .data_dir
        .clone()
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "team sync requires data_dir"))?;
    let vault = primecortex_vault::SharedVault::open(dir.join("vault"), "local").ok();
    primecortex_vault::TeamSyncStore::open(&dir, vault)
        .map(Arc::new)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

pub(crate) async fn team_status_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let status = ts.status();
    let recent = ts.list_since(0, 30);
    Ok(Json(serde_json::json!({
        "status": status,
        "entries": recent,
    })))
}

#[derive(Deserialize)]
pub(crate) struct TeamConfigBody {
    pub(crate) author: Option<String>,
    pub(crate) node_id: Option<String>,
    pub(crate) hub_url: Option<String>,
    pub(crate) peers: Option<Vec<String>>,
    pub(crate) token: Option<String>,
    pub(crate) auto_sync: Option<bool>,
}

pub(crate) async fn team_config_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<TeamConfigBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let status = ts
        .update_config(
            body.author,
            body.node_id,
            body.hub_url,
            body.peers,
            body.token,
            body.auto_sync,
        )
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "status": status })))
}

#[derive(Deserialize)]
pub(crate) struct TeamSinceQuery {
    #[serde(default)]
    pub(crate) since: i64,
    #[serde(default)]
    pub(crate) after: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

/// Authenticate a team-sync request: resolves the presented bearer
/// token to its peer identity (per-peer tokens bind author/node;
/// the shared token resolves unbound). `None` (unknown token, or no
/// token configured = sync disabled) is 401.
pub(crate) fn check_team_auth(
    ts: &primecortex_vault::TeamSyncStore,
    headers: &axum::http::HeaderMap,
) -> Result<primecortex_vault::PeerIdentity, (StatusCode, Json<serde_json::Value>)> {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
        })
        .map(str::trim);
    ts.authenticate_token(presented).ok_or_else(|| {
        err_json(
            StatusCode::UNAUTHORIZED,
            "invalid or missing team sync bearer token",
        )
    })
}

pub(crate) async fn team_knowledge_get_handler(
    State(state): State<Arc<WebState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<TeamSinceQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    check_team_auth(&ts, &headers)?;
    let limit = q.limit.unwrap_or(100);
    // Cursor mode (sync paging): oldest-first page after the
    // `(since, after)` tuple. Without `after`, the legacy
    // newest-first listing is preserved for UI callers.
    let entries = if q.after.is_some() {
        ts.list_since_cursor(q.since, q.after.as_deref(), limit)
    } else {
        ts.list_since(q.since, limit)
    };
    Ok(Json(serde_json::json!({ "entries": entries })))
}

#[derive(Deserialize)]
pub(crate) struct TeamKnowledgePostBody {
    #[serde(default)]
    pub(crate) entries: Option<Vec<primecortex_vault::TeamKnowledgeEntry>>,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) topic: Option<String>,
    #[serde(default)]
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) tags: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) author: Option<String>,
}

pub(crate) async fn team_knowledge_post_handler(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: axum::http::HeaderMap,
    Json(req): Json<TeamKnowledgePostBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    // Bearer identity first (peer ingest + bound-author forcing);
    // the single-entry local publish additionally accepts an
    // already-authenticated web session (WEB-14) below.
    let bearer = check_team_auth(&ts, &headers);
    let my_node = ts.status().node_id;
    let accepted = if let Some(batch) = req.entries {
        // Authenticated ingest: a bound per-peer identity rejects
        // entries authored by anyone else (hash recomputed inside).
        // The batch path always requires the team bearer (never a
        // web session): it is the peer-sync surface.
        let identity = bearer?;
        ts.ingest_entries_as(&batch, Some(&identity))
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
    } else if let (Some(title), Some(body)) = (req.title, req.body) {
        let topic = req.topic.as_deref().unwrap_or("infra").to_owned();
        let tags = req.tags.unwrap_or_default();
        // Vault-side binding (EXT-3): every publish goes through
        // `publish_local_as`, so a bound per-peer identity pins
        // author/node in the vault layer itself. `None` identity
        // (shared token / local web session) leaves the author to
        // the caller-supplied value or the configured author.
        let publish = |author: Option<&str>, identity: Option<&primecortex_vault::PeerIdentity>| {
            ts.publish_local_as(&title, &topic, &body, tags.clone(), author, identity)
                .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))
        };
        let entry = match &bearer {
            Ok(identity) if identity.is_bound() => {
                // WEB-13: a bound per-peer identity may only publish
                // under its own author; a caller-supplied mismatching
                // author is refused (403) and a missing one is forced
                // by `publish_local_as` below.
                if let Some(bound_author) = identity.author.as_deref()
                    && let Some(given) = req.author.as_deref().filter(|s| !s.trim().is_empty())
                    && given.trim() != bound_author
                {
                    return Err(err_json(
                        StatusCode::FORBIDDEN,
                        "author does not match the authenticated peer identity",
                    ));
                }
                publish(identity.author.as_deref(), Some(identity))?
            }
            Ok(identity) => publish(req.author.as_deref(), Some(identity))?,
            Err(peer_err) => {
                // WEB-14: the browser UI share flow carries only the
                // web session (the token gate already authenticated
                // it) — accept that local identity for the
                // title/body publish; peer ingest above stays
                // bearer-only.
                let peer_ip = peer.0;
                let local_session = current_user_id(&state, &headers, peer_ip).await.is_some()
                    || !state.auth.is_auth_required(state.token.as_deref());
                if !local_session {
                    return Err((
                        peer_err.0,
                        Json(serde_json::json!({
                            "error": "invalid or missing team sync bearer token"
                        })),
                    ));
                }
                publish(req.author.as_deref(), None)?
            }
        };
        vec![entry]
    } else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "provide either `entries` array or `title` + `body`",
        ));
    };
    // Proactively notify local user in Inbox when a teammate on another node shared something new!
    for item in &accepted {
        if item.node_id != my_node {
            let _ = state.inbox.push(
                format!("[Team · {}] {}", item.author, item.title),
                item.body.clone(),
                "info",
                "team",
                Some(format!("Show team note details '{}'", item.title)),
                None,
            );
        }
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "accepted": accepted.len(),
        "entries": accepted,
    })))
}

pub(crate) async fn team_sync_now_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let report = ts.sync_with_peers().await;
    Ok(Json(serde_json::json!({ "ok": true, "report": report })))
}

#[derive(Deserialize)]
pub(crate) struct TeamSearchQuery {
    #[serde(default)]
    pub(crate) q: String,
    #[serde(default)]
    pub(crate) topic: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

pub(crate) async fn team_search_handler(
    State(state): State<Arc<WebState>>,
    Query(q): Query<TeamSearchQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let entries = ts.search(&q.q, q.topic.as_deref(), q.limit.unwrap_or(20));
    Ok(Json(serde_json::json!({ "entries": entries })))
}
