//! Memory handlers: memory graph, node linking, and memory
//! list/add/delete.

use super::*;

#[derive(Deserialize)]
pub(crate) struct MemoryGraphQuery {
    pub(crate) id: Option<String>,
}

pub(crate) async fn get_memory_graph(
    State(state): State<Arc<WebState>>,
    Query(q): Query<MemoryGraphQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Ok(Json(serde_json::json!({ "nodes": [], "relations": [] })));
    };
    let guard = mem
        .lock()
        .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
    let nodes = guard
        .recent_entries(40)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let mut relations = Vec::new();
    let targets: Vec<String> = if let Some(id) = q.id.filter(|s| !s.trim().is_empty()) {
        vec![id]
    } else {
        nodes.iter().take(15).map(|n| n.id.to_string()).collect()
    };
    for nid in targets {
        if let Ok(rels) = guard.relations_of(&nid) {
            for r in rels {
                relations.push(serde_json::json!({
                    "from_id": r.entry_id,
                    "to_id": r.target_id,
                    "kind": r.relation.as_str(),
                    "weight": r.weight,
                }));
            }
        }
    }
    let node_rows: Vec<serde_json::Value> = nodes
        .into_iter()
        .map(|n| {
            serde_json::json!({
                "id": n.id,
                "kind": format!("{:?}", n.kind).to_lowercase(),
                "text": n.text,
                "confidence": n.confidence,
            })
        })
        .collect();
    Ok(Json(
        serde_json::json!({ "nodes": node_rows, "relations": relations }),
    ))
}

#[derive(Deserialize)]
pub(crate) struct MemoryLinkBody {
    pub(crate) from_id: String,
    pub(crate) to_id: String,
    #[serde(default = "default_supports")]
    pub(crate) kind: String,
    #[serde(default = "default_weight")]
    pub(crate) weight: f32,
}

pub(crate) fn default_supports() -> String {
    "supports".to_owned()
}

pub(crate) const fn default_weight() -> f32 {
    1.0
}

pub(crate) async fn link_memory_nodes(
    State(state): State<Arc<WebState>>,
    Json(body): Json<MemoryLinkBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "memory store not attached",
        ));
    };
    let kind = primecortex_memory::RelationKind::from_str_lossy(&body.kind);
    let guard = mem
        .lock()
        .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
    guard
        .add_relation(&body.from_id, kind, &body.to_id, body.weight)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub(crate) struct MemoryQueryParams {
    pub(crate) q: Option<String>,
    pub(crate) limit: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct MemoryAddRequest {
    pub(crate) text: String,
    pub(crate) kind: Option<String>,
}

pub(crate) fn memory_kind_from_str(raw: Option<&str>) -> primecortex_types::MemoryKind {
    match raw
        .map(str::trim)
        .unwrap_or("fact")
        .to_ascii_lowercase()
        .as_str()
    {
        "preference" | "pref" => primecortex_types::MemoryKind::Preference,
        "lesson" => primecortex_types::MemoryKind::Lesson,
        "procedure" => primecortex_types::MemoryKind::Procedure,
        "insight" => primecortex_types::MemoryKind::Insight,
        _ => primecortex_types::MemoryKind::Fact,
    }
}

pub(crate) async fn list_memory(
    State(state): State<Arc<WebState>>,
    Query(params): Query<MemoryQueryParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Ok(Json(serde_json::json!({"memories": []})));
    };
    let now = chrono::Utc::now().timestamp();
    let q = primecortex_memory::RecallQuery::at(params.q.unwrap_or_default(), now);
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let hits = {
        let guard = mem
            .lock()
            .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
        guard
            .recall_scored(&q, limit)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };
    let rows: Vec<serde_json::Value> = hits
        .into_iter()
        .filter(|h| !primecortex_core::profile::preference_suppressed(&h.entry))
        .map(|h| {
            serde_json::json!({
                "id": h.entry.id,
                "kind": format!("{:?}", h.entry.kind).to_lowercase(),
                "text": h.entry.text,
                "confidence": h.entry.confidence,
                "score": h.score.total,
                "created_at": h.entry.created_at,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({"memories": rows})))
}

pub(crate) async fn add_memory(
    State(state): State<Arc<WebState>>,
    Json(req): Json<MemoryAddRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "memory store not attached",
        ));
    };
    if req.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "memory text must not be empty",
        ));
    }
    let kind = memory_kind_from_str(req.kind.as_deref());
    let entry = primecortex_types::MemoryEntry::new(kind, req.text.trim().to_owned());
    let id = {
        let guard = mem
            .lock()
            .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
        guard
            .upsert(&entry)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"id": id, "ok": true})),
    ))
}

pub(crate) async fn delete_memory(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "memory store not attached",
        ));
    };
    let removed = {
        let guard = mem
            .lock()
            .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
        guard
            .delete(&id)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };
    Ok(Json(serde_json::json!({"deleted": removed, "id": id})))
}
