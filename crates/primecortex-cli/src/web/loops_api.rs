//! REST endpoints for persistent `OpenLoop` threads & `L0..L3` autonomy tiers.
//!
//! - `GET    /api/loops` (`?status=...`)
//! - `POST   /api/loops`
//! - `POST   /api/loops/{id}/event`
//! - `POST   /api/loops/{id}/status`
//! - `DELETE /api/loops/{id}`

use super::{WebState, err_json};
use axum::Json;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use primecortex_orchestrate::{AutonomyTier, OpenLoop, OpenLoopStatus};
use primecortex_types::PrimeCortexError;
use serde::Deserialize;
use std::sync::Arc;

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

fn map_err(e: PrimeCortexError) -> (StatusCode, Json<serde_json::Value>) {
    match e {
        PrimeCortexError::NotFound(m) => err_json(StatusCode::NOT_FOUND, &m),
        PrimeCortexError::InvalidInput(m) => err_json(StatusCode::BAD_REQUEST, &m),
        other => err_json(StatusCode::INTERNAL_SERVER_ERROR, &other.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct ListLoopsQuery {
    status: Option<String>,
}

pub(super) async fn list_loops_handler(
    State(state): State<Arc<WebState>>,
    Query(q): Query<ListLoopsQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let filter = match q.status.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(
            OpenLoopStatus::parse(raw)
                .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "invalid status filter"))?,
        ),
        _ => None,
    };
    let items = state.open_loops.list(filter);
    Ok(Json(serde_json::json!({ "loops": items })))
}

#[derive(Debug, Deserialize)]
pub(super) struct UpsertLoopBody {
    #[serde(default)]
    id: String,
    title: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    autonomy_tier: Option<String>,
    #[serde(default)]
    source_kind: String,
    #[serde(default)]
    source_ref: String,
    #[serde(default)]
    waiting_on: Option<String>,
    #[serde(default)]
    deadline_at: Option<i64>,
    #[serde(default)]
    next_check_at: Option<i64>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    tags: Vec<String>,
}

pub(super) async fn upsert_loop_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<UpsertLoopBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let status = match body.status.as_deref() {
        Some(raw) => OpenLoopStatus::parse(raw)
            .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "invalid status"))?,
        None => OpenLoopStatus::Open,
    };
    let autonomy_tier = match body.autonomy_tier.as_deref() {
        Some(raw) => AutonomyTier::parse_lossy(raw)
            .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "invalid autonomy_tier"))?,
        None => AutonomyTier::Proactive,
    };
    let existing_events = if body.id.trim().is_empty() {
        Vec::new()
    } else {
        state
            .open_loops
            .get(body.id.trim())
            .map(|l| l.events)
            .unwrap_or_default()
    };
    let saved = state
        .open_loops
        .upsert(OpenLoop {
            id: body.id,
            title: body.title,
            status,
            autonomy_tier,
            source_kind: body.source_kind,
            source_ref: body.source_ref,
            waiting_on: body.waiting_on,
            deadline_at: body.deadline_at,
            next_check_at: body.next_check_at,
            last_event_at: now_unix(),
            summary: body.summary,
            tags: body.tags,
            events: existing_events,
        })
        .map_err(map_err)?;
    Ok(Json(serde_json::json!({ "loop": saved })))
}

#[derive(Debug, Deserialize)]
pub(super) struct LoopEventBody {
    #[serde(default = "default_source")]
    source: String,
    summary: String,
    #[serde(default)]
    status: Option<String>,
}

fn default_source() -> String {
    "api".to_owned()
}

pub(super) async fn append_loop_event_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<LoopEventBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let next = match body.status.as_deref() {
        Some(raw) => Some(
            OpenLoopStatus::parse(raw)
                .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "invalid status"))?,
        ),
        None => None,
    };
    let saved = state
        .open_loops
        .append_event(&id, body.source, body.summary, next, now_unix())
        .map_err(map_err)?;
    Ok(Json(serde_json::json!({ "loop": saved })))
}

#[derive(Debug, Deserialize)]
pub(super) struct LoopStatusBody {
    status: String,
}

pub(super) async fn set_loop_status_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<LoopStatusBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let status = OpenLoopStatus::parse(&body.status)
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "invalid status"))?;
    let saved = state
        .open_loops
        .set_status(&id, status, now_unix())
        .map_err(map_err)?;
    Ok(Json(serde_json::json!({ "loop": saved })))
}

pub(super) async fn delete_loop_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let deleted = state.open_loops.delete(&id).map_err(map_err)?;
    if !deleted {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("open loop `{id}` not found"),
        ));
    }
    Ok(Json(serde_json::json!({ "deleted": true, "id": id })))
}
