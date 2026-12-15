//! A2A protocol handlers (agent card + JSON-RPC) and vault
//! notes/edges/sync handlers.

use super::*;

pub(crate) async fn a2a_agent_card(State(_state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let base = std::env::var("PRIMECORTEX_PUBLIC_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8765".to_owned());
    let card = primecortex_a2a::AgentCard::primecortex_default(&base);
    Json(serde_json::to_value(card).unwrap_or_default())
}

pub(crate) struct WebA2aExecutor {
    pub(crate) state: Arc<WebState>,
}

#[async_trait::async_trait]
impl primecortex_a2a::A2aTaskExecutor for WebA2aExecutor {
    async fn execute(&self, _task_id: &str, prompt: &str) -> primecortex_types::Result<String> {
        // WEB-6: same bounds as the OpenAI-compat surface —
        // concurrency cap, timed approval deny, watchdog.
        let _permit = self
            .state
            .stateless_turn_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                primecortex_types::PrimeCortexError::Tool(
                    "too many concurrent stateless turns".into(),
                )
            })?;
        let mut history = Vec::new();
        let approvals = ephemeral_approvals(&self.state);
        let (tx, mut rx) = mpsc::channel::<TurnUiEvent>(64);
        let (collect_tx, mut collect_rx) = mpsc::channel::<TurnUiEvent>(64);
        let (tap_tx, tap_rx) = mpsc::channel::<TurnUiEvent>(64);
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                let _ = tap_tx.try_send(ev.clone());
                let _ = collect_tx.send(ev).await;
            }
        });
        let sid = SessionId::new_v4();
        let runner = Arc::clone(&self.state.runner);
        let cwd = self.state.cwd.clone();
        let prompt_s = prompt.to_owned();
        let collect_handle = tokio::spawn(async move {
            let mut text = String::new();
            while let Some(ev) = collect_rx.recv().await {
                if let TurnUiEvent::TextDelta(t) = ev {
                    text.push_str(&t);
                }
            }
            text
        });
        let turn_fut = runner.run_turn(
            sid,
            &mut history,
            prompt_s,
            tx,
            Arc::clone(&approvals),
            &cwd,
            false,
        );
        let res = run_turn_watched(turn_fut, tap_rx, &approvals, sid).await;
        let streamed = collect_handle.await.unwrap_or_default();
        match res {
            Ok(_) => Ok(streamed),
            Err(TurnWatchdogError::Turn(e)) => {
                Err(primecortex_types::PrimeCortexError::Tool(e))
            }
            Err(TurnWatchdogError::Stopped(s)) => {
                Err(primecortex_types::PrimeCortexError::Tool(s.message()))
            }
        }
    }
}

pub(crate) async fn a2a_rpc_handler(
    State(state): State<Arc<WebState>>,
    Json(req): Json<primecortex_a2a::JsonRpcRequest>,
) -> Json<primecortex_a2a::JsonRpcResponse> {
    let exec = WebA2aExecutor {
        state: Arc::clone(&state),
    };
    Json(state.a2a.handle(req, &exec).await)
}

pub(crate) fn vault_dir_for(state: &WebState) -> std::path::PathBuf {
    std::env::var("PRIMECORTEX_VAULT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| web_data_dir(state).join("vault"))
}

pub(crate) async fn list_vault_notes_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let mut notes: Vec<serde_json::Value> = db
        .list_keys()
        .iter()
        .filter_map(|k| db.get(k))
        .map(|d| {
            serde_json::json!({
                "key": d.key,
                "title": d.title,
                "category": d.category,
                "tags": d.tags,
                "body": d.body,
                "updated_at": d.updated_at,
            })
        })
        .collect();
    notes.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
    Ok(Json(serde_json::json!({
        "root": vault_dir.to_string_lossy(),
        "doc_count": db.doc_count(),
        "edge_count": db.edge_count(),
        "keys": db.list_keys(),
        "notes": notes,
        "edges": db.all_edges(),
        "head": vcs.head(),
        "git_remote": vcs.git_remote_url(),
        "recent_commits": vcs.log(15),
    })))
}

#[derive(Deserialize)]
pub(crate) struct SaveVaultEdgeBody {
    pub(crate) from: String,
    pub(crate) relation: String,
    pub(crate) to: String,
}

pub(crate) async fn save_vault_edge_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SaveVaultEdgeBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if body.from.trim().is_empty() || body.relation.trim().is_empty() || body.to.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "from, relation, and to are required",
        ));
    }
    let vault_dir = vault_dir_for(&state);
    let mut db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let edge = db
        .add_edge(body.from.trim(), body.relation.trim(), body.to.trim())
        .map_err(|e| store_err(&e))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let instance =
        std::env::var("PRIMECORTEX_INSTANCE_ID").unwrap_or_else(|_| "primecortex-web".to_owned());
    let commit = vcs
        .commit(
            &instance,
            &format!("vault.link {} -{}-> {}", edge.from, edge.relation, edge.to),
        )
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "edge": edge,
        "commit": commit.sha,
    })))
}

#[derive(Deserialize)]
pub(crate) struct SaveVaultNoteBody {
    pub(crate) key: String,
    pub(crate) title: String,
    #[serde(default = "default_vault_cat")]
    pub(crate) category: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
}

pub(crate) fn default_vault_cat() -> String {
    "infra".to_owned()
}

pub(crate) async fn save_vault_note_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SaveVaultNoteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if body.key.trim().is_empty() || body.body.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "key and body are required",
        ));
    }
    let vault_dir = vault_dir_for(&state);
    let mut db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let instance =
        std::env::var("PRIMECORTEX_INSTANCE_ID").unwrap_or_else(|_| "primecortex-web".to_owned());
    let doc = db
        .put_note(
            body.key.trim(),
            body.title.trim(),
            body.category.trim(),
            &body.body,
            body.tags,
            &instance,
        )
        .map_err(|e| store_err(&e))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let commit = vcs
        .commit(&instance, &format!("vault.note {}", doc.key))
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "key": doc.key,
        "commit": commit.sha,
    })))
}

#[derive(Deserialize)]
pub(crate) struct VaultSearchQuery {
    #[serde(default)]
    pub(crate) q: String,
    #[serde(default)]
    pub(crate) category: Option<String>,
}

pub(crate) async fn search_vault_handler(
    State(state): State<Arc<WebState>>,
    Query(query): Query<VaultSearchQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let hits = db.search(&query.q, query.category.as_deref(), 20);
    let results: Vec<serde_json::Value> = hits
        .into_iter()
        .map(|h| {
            serde_json::json!({
                "key": h.doc.key,
                "title": h.doc.title,
                "category": h.doc.category,
                "tags": h.doc.tags,
                "body": h.doc.body,
                "score": h.score,
                "updated_at": h.doc.updated_at,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "hits": results })))
}

#[derive(Deserialize)]
pub(crate) struct AttachVaultRemoteBody {
    pub(crate) remote_url: String,
    #[serde(default)]
    pub(crate) branch: Option<String>,
}

pub(crate) async fn attach_vault_remote_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<AttachVaultRemoteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let url = vcs
        .attach_git_remote(&body.remote_url, body.branch.as_deref())
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "git_remote": url })))
}

pub(crate) async fn sync_vault_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let report = vcs
        .sync_with_git_remote("sync primecortex shared vault")
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::to_value(report).unwrap_or_default()))
}
