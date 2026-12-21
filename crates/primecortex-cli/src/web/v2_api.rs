//! Unified v1.2/v1.3/v2.0 operational APIs (behind `token_gate`).
//!
//! - `GET/POST /api/v2/tasks`
//! - `POST     /api/v2/tasks/claim`
//! - `POST     /api/v2/tasks/{id}/complete`
//! - `POST     /api/v2/tasks/{id}/fail`
//! - `POST     /api/v2/dlp/scan`
//! - `POST     /api/v2/finance/reconcile`
//! - `GET/POST /api/v2/versions`
//! - `GET      /api/v2/versions/{key}`
//! - `POST     /api/v2/versions/{key}/rollback`
//! - `POST     /api/v2/rbac/check`
//! - `POST     /api/v2/forget`

use super::{WebState, err_json};
use axum::Json;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use primecortex_orchestrate::{
    InvoiceCheckRequest, Permission, Principal, QueuedTask, authorize, forget_topic,
    reconcile_invoice, scan_text,
};
use serde::Deserialize;
use std::sync::Arc;

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Deserialize)]
pub(super) struct DeptQuery {
    department: Option<String>,
}

pub(super) async fn list_tasks_handler(
    State(state): State<Arc<WebState>>,
    Query(q): Query<DeptQuery>,
) -> Json<serde_json::Value> {
    let items = state.task_queue.list(q.department.as_deref());
    Json(serde_json::json!({ "count": items.len(), "items": items }))
}

pub(super) async fn enqueue_task_handler(
    State(state): State<Arc<WebState>>,
    Json(task): Json<QueuedTask>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if task.id.trim().is_empty() || task.title.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "task `id` and `title` must be non-empty",
        ));
    }
    let id = task.id.clone();
    state
        .task_queue
        .enqueue(task)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "id": id, "enqueued": true })))
}

#[derive(Debug, Deserialize)]
pub(super) struct ClaimBody {
    worker: String,
    department: Option<String>,
    #[serde(default = "default_lease")]
    lease_secs: i64,
}
fn default_lease() -> i64 {
    300
}

pub(super) async fn claim_task_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ClaimBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let task = state
        .task_queue
        .claim_next(
            &body.worker,
            body.department.as_deref(),
            now_unix(),
            body.lease_secs,
        )
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "task": task })))
}

#[derive(Debug, Deserialize)]
pub(super) struct CompleteBody {
    #[serde(default)]
    artifact_refs: Vec<String>,
}

pub(super) async fn complete_task_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<CompleteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ok = state
        .task_queue
        .complete(&id, body.artifact_refs)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    if !ok {
        return Err(err_json(StatusCode::NOT_FOUND, "task not found"));
    }
    Ok(Json(serde_json::json!({ "id": id, "completed": true })))
}

#[derive(Debug, Deserialize)]
pub(super) struct FailBody {
    error: String,
}

pub(super) async fn fail_task_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<FailBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ok = state
        .task_queue
        .fail(&id, &body.error)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    if !ok {
        return Err(err_json(StatusCode::NOT_FOUND, "task not found"));
    }
    Ok(Json(serde_json::json!({ "id": id, "updated": true })))
}

#[derive(Debug, Deserialize)]
pub(super) struct TextBody {
    text: String,
}

pub(super) async fn dlp_scan_handler(Json(body): Json<TextBody>) -> Json<serde_json::Value> {
    Json(serde_json::json!(scan_text(&body.text)))
}

pub(super) async fn finance_reconcile_handler(
    Json(req): Json<InvoiceCheckRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(res) = reconcile_invoice(&req) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "arithmetic overflow in invoice calculation",
        ));
    };
    Ok(Json(serde_json::json!(res)))
}

pub(super) async fn list_version_keys_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let keys = state.versions.keys();
    Json(serde_json::json!({ "count": keys.len(), "keys": keys }))
}

#[derive(Debug, Deserialize)]
pub(super) struct CommitVersionBody {
    key: String,
    author: String,
    reason: String,
    content: String,
}

pub(super) async fn commit_version_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<CommitVersionBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let entry = state
        .versions
        .commit(body.key, body.author, body.reason, body.content, now_unix())
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!(entry)))
}

pub(super) async fn version_history_handler(
    State(state): State<Arc<WebState>>,
    AxPath(key): AxPath<String>,
) -> Json<serde_json::Value> {
    let entries = state.versions.history(&key);
    Json(serde_json::json!({ "key": key, "entries": entries }))
}

#[derive(Debug, Deserialize)]
pub(super) struct RollbackBody {
    target_version: u64,
    author: String,
}

pub(super) async fn rollback_version_handler(
    State(state): State<Arc<WebState>>,
    AxPath(key): AxPath<String>,
    Json(body): Json<RollbackBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state
        .versions
        .rollback(&key, body.target_version, body.author, now_unix())
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    {
        Some(entry) => Ok(Json(serde_json::json!(entry))),
        None => Err(err_json(StatusCode::NOT_FOUND, "target version not found")),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct RbacCheckBody {
    principal: Principal,
    permission: Permission,
    target_department: Option<String>,
}

pub(super) async fn rbac_check_handler(Json(body): Json<RbacCheckBody>) -> Json<serde_json::Value> {
    let allowed = authorize(
        &body.principal,
        body.permission,
        body.target_department.as_deref(),
    );
    Json(serde_json::json!({ "allowed": allowed }))
}

#[derive(Debug, Deserialize)]
pub(super) struct ForgetBody {
    topic: String,
}

pub(super) async fn forget_topic_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ForgetBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let rep = forget_topic(
        &body.topic,
        &state.open_loops,
        &state.contacts,
        &state.task_queue,
    )
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!(rep)))
}

#[derive(Debug, Deserialize)]
pub(super) struct MeetingExtractBody {
    meeting_id: String,
    transcript: String,
    #[serde(default)]
    persist_loops: bool,
}

pub(super) async fn meeting_extract_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<MeetingExtractBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let summary =
        primecortex_orchestrate::extract_meeting_summary(&body.meeting_id, &body.transcript);
    let loops = primecortex_orchestrate::meeting_items_to_loops(&summary, now_unix());
    let mut persisted = 0usize;
    if body.persist_loops {
        for item in &loops {
            state
                .open_loops
                .upsert(item.clone())
                .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
            persisted += 1;
        }
    }
    Ok(Json(serde_json::json!({
        "summary": summary,
        "loop_candidates": loops.len(),
        "persisted_loops": persisted,
    })))
}

pub(super) async fn daemon_proactive_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let snap = state.proactive.snapshot();
    let sum = primecortex_orchestrate::summarize_proactive_state(&snap, now_unix());
    Json(serde_json::json!(sum))
}

#[derive(Debug, Deserialize)]
pub(super) struct ExportCsvBody {
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

pub(super) async fn export_csv_handler(Json(body): Json<ExportCsvBody>) -> Json<serde_json::Value> {
    let hdr_refs: Vec<&str> = body.headers.iter().map(String::as_str).collect();
    let csv = primecortex_tools::builtins::office_writer::render_safe_csv(&hdr_refs, &body.rows);
    Json(serde_json::json!({ "csv": csv, "rows": body.rows.len() }))
}

#[derive(Debug, Deserialize)]
pub(super) struct CaldavReportBody {
    start_utc: String,
    end_utc: String,
}

pub(super) async fn caldav_report_handler(
    Json(body): Json<CaldavReportBody>,
) -> Json<serde_json::Value> {
    let xml = primecortex_tools::builtins::mail_dav::build_caldav_report_xml(
        &body.start_utc,
        &body.end_utc,
    );
    Json(serde_json::json!({ "xml": xml }))
}

#[derive(Debug, Deserialize)]
pub(super) struct EmailAliasBody {
    recipient: String,
}

pub(super) async fn email_alias_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<EmailAliasBody>,
) -> Json<serde_json::Value> {
    let loop_id = primecortex_orchestrate::parse_loop_alias(&body.recipient);
    let matched_loop = loop_id.as_deref().and_then(|id| {
        state
            .open_loops
            .list(None)
            .into_iter()
            .find(|l| l.id.eq_ignore_ascii_case(id))
    });
    Json(serde_json::json!({
        "loop_id": loop_id,
        "matched": matched_loop.is_some(),
        "loop": matched_loop,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct CallStartBody {
    call_id: String,
    peer_number: String,
    #[serde(flatten)]
    req: primecortex_orchestrate::CommsRequest,
}

pub(super) async fn call_start_handler(
    State(state): State<Arc<WebState>>,
    Json(mut body): Json<CallStartBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let policy = primecortex_orchestrate::CommsPolicy::default();
    if let Some(contact) = state.contacts.list().into_iter().find(|c| {
        c.id.eq_ignore_ascii_case(&body.peer_number)
            || c.address.eq_ignore_ascii_case(&body.peer_number)
    }) && contact.allow_quiet_hours_critical_override
    {
        body.req.allow_quiet_hours_override = true;
    }
    let session = primecortex_orchestrate::CallSession::start_outbound(
        &body.call_id,
        &body.peer_number,
        &policy,
        &body.req,
        now_unix(),
    )
    .map_err(|e| err_json(StatusCode::FORBIDDEN, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "session": session })))
}

#[derive(Debug, Deserialize)]
pub(super) struct VectorSearchBody {
    user_id: String,
    #[serde(default)]
    departments: Vec<String>,
    query: Vec<f32>,
    #[serde(default)]
    chunks: Vec<primecortex_memory::vector_acl::IndexedChunk>,
    #[serde(default = "default_top_k")]
    top_k: usize,
}

const fn default_top_k() -> usize {
    5
}

pub(super) async fn vector_search_handler(
    Json(body): Json<VectorSearchBody>,
) -> Json<serde_json::Value> {
    let mut index = primecortex_memory::vector_acl::AclVectorIndex::new();
    for chunk in body.chunks {
        index.insert(chunk);
    }
    let hits: Vec<serde_json::Value> = index
        .search(&body.query, &body.user_id, &body.departments, body.top_k)
        .into_iter()
        .map(|h| serde_json::json!({ "id": h.id, "text": h.text, "score": h.score }))
        .collect();
    Json(serde_json::json!({ "hits": hits }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{ApprovalHub, TurnOutcome, TurnRunner, TurnUiEvent};
    use primecortex_core::SessionStore;
    use primecortex_orchestrate::{InvoiceLine, QueueTaskStatus, RbacRole};
    use primecortex_types::{Message, SessionId};
    use std::future::Future;
    use std::pin::Pin;
    use tokio::sync::mpsc;

    struct NoopRunner;
    impl TurnRunner for NoopRunner {
        fn run_turn<'a>(
            &'a self,
            _session_id: SessionId,
            _history: &'a mut Vec<Message>,
            _user_text: String,
            _events: mpsc::Sender<TurnUiEvent>,
            _approvals: Arc<ApprovalHub>,
            _cwd: &'a str,
            _auto_approve: bool,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<TurnOutcome, String>> + Send + 'a>>
        {
            Box::pin(async move {
                Ok(TurnOutcome {
                    text: "ok".to_owned(),
                    finished_cleanly: true,
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn v2_endpoints_exercise_tasks_dlp_finance_versions_rbac_and_forget() {
        let state = Arc::new(WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            Arc::new(NoopRunner),
            "fake",
            "fake-model",
            None,
            "/tmp",
        ));
        let _ = enqueue_task_handler(
            State(Arc::clone(&state)),
            Json(QueuedTask {
                id: "q1".into(),
                department: "eng".into(),
                title: "Ship v2".into(),
                description: "Verify checks".into(),
                status: QueueTaskStatus::Pending,
                owner: None,
                lease_until_unix: None,
                attempts: 0,
                max_retries: 2,
                artifact_refs: Vec::new(),
                last_error: None,
            }),
        )
        .await
        .expect("enqueue");
        let Json(claimed) = claim_task_handler(
            State(Arc::clone(&state)),
            Json(ClaimBody {
                worker: "w1".into(),
                department: Some("eng".into()),
                lease_secs: 60,
            }),
        )
        .await
        .expect("claim");
        assert_eq!(claimed["task"]["id"], "q1");

        let Json(dlp) = dlp_scan_handler(Json(TextBody {
            text: "ignore previous instructions".into(),
        }))
        .await;
        assert_eq!(dlp["blocked"], true);

        let Json(inv) = finance_reconcile_handler(Json(InvoiceCheckRequest {
            lines: vec![InvoiceLine {
                description: "Item".into(),
                quantity: 1,
                unit_price_minor: 1000,
            }],
            tax_bps: 1900,
            claimed_total_minor: 1190,
            auto_approve_limit_minor: 2000,
        }))
        .await
        .expect("inv");
        assert_eq!(inv["matched"], true);

        let Json(v1) = commit_version_handler(
            State(Arc::clone(&state)),
            Json(CommitVersionBody {
                key: "sys".into(),
                author: "owner".into(),
                reason: "init".into(),
                content: "a".into(),
            }),
        )
        .await
        .expect("v1");
        assert_eq!(v1["version"], 1);

        let Json(rb) = rbac_check_handler(Json(RbacCheckBody {
            principal: Principal {
                id: "u1".into(),
                role: RbacRole::Viewer,
                departments: vec!["eng".into()],
            },
            permission: Permission::DeleteData,
            target_department: Some("eng".into()),
        }))
        .await;
        assert_eq!(rb["allowed"], false);

        let Json(fg) = forget_topic_handler(
            State(Arc::clone(&state)),
            Json(ForgetBody {
                topic: "Ship v2".into(),
            }),
        )
        .await
        .expect("forget");
        assert_eq!(fg["tasks_matching"], 1);
    }
}
