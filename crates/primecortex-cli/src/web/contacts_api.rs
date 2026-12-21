//! Contacts & outbound communications policy API (behind `token_gate`).
//!
//! - `GET    /api/contacts`
//! - `POST   /api/contacts`
//! - `DELETE /api/contacts/{id}`
//! - `POST   /api/comms/evaluate`

use super::{WebState, err_json};
use axum::Json;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use primecortex_orchestrate::{CommsPolicy, CommsRequest, Contact, evaluate_outbound_comm};
use std::sync::Arc;

pub(super) async fn list_contacts_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let items = state.contacts.list();
    Json(serde_json::json!({
        "count": items.len(),
        "items": items,
    }))
}

pub(super) async fn upsert_contact_handler(
    State(state): State<Arc<WebState>>,
    Json(contact): Json<Contact>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if contact.id.trim().is_empty() || contact.name.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "contact `id` and `name` must be non-empty",
        ));
    }
    let id = contact.id.clone();
    state
        .contacts
        .upsert(contact)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "id": id, "saved": true })))
}

pub(super) async fn delete_contact_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let removed = state
        .contacts
        .delete(&id)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    if !removed {
        return Err(err_json(StatusCode::NOT_FOUND, "contact not found"));
    }
    Ok(Json(serde_json::json!({ "id": id, "deleted": true })))
}

#[derive(serde::Deserialize)]
pub(super) struct EvaluateCommsPayload {
    #[serde(default)]
    recipient: Option<String>,
    #[serde(flatten)]
    req: CommsRequest,
}

pub(super) async fn evaluate_comms_handler(
    State(state): State<Arc<WebState>>,
    Json(mut payload): Json<EvaluateCommsPayload>,
) -> Json<serde_json::Value> {
    let policy = CommsPolicy::default();
    if let Some(target) = payload
        .recipient
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(contact) = state.contacts.list().into_iter().find(|c| {
            c.id.eq_ignore_ascii_case(target)
                || c.name.eq_ignore_ascii_case(target)
                || c.address.eq_ignore_ascii_case(target)
        })
        && contact.allow_quiet_hours_critical_override
    {
        payload.req.allow_quiet_hours_override = true;
    }
    let verdict = evaluate_outbound_comm(&policy, &payload.req);
    Json(serde_json::json!(verdict))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{ApprovalHub, TurnOutcome, TurnRunner, TurnUiEvent};
    use primecortex_core::SessionStore;
    use primecortex_orchestrate::{ContactChannel, Urgency};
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
    async fn contacts_crud_and_comms_policy_evaluate_work() {
        let state = Arc::new(WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            Arc::new(NoopRunner),
            "fake",
            "fake-model",
            None,
            "/tmp",
        ));
        let c = Contact {
            id: "ops".into(),
            name: "On-call".into(),
            relationship: "team".into(),
            preferred_channel: ContactChannel::Telegram,
            fallback_channel: Some(ContactChannel::VoiceCall),
            address: "+15550001234".into(),
            persona_note: "concise".into(),
            min_urgency_to_call: Some(Urgency::Critical),
            allow_quiet_hours_critical_override: true,
        };
        let _ = upsert_contact_handler(State(Arc::clone(&state)), Json(c))
            .await
            .expect("upsert");
        let Json(list) = list_contacts_handler(State(Arc::clone(&state))).await;
        assert_eq!(list["count"], 1);
        let Json(v) = evaluate_comms_handler(
            State(state.clone()),
            Json(EvaluateCommsPayload {
                recipient: None,
                req: CommsRequest {
                    channel: ContactChannel::VoiceCall,
                    urgency: Urgency::Normal,
                    now_hour: 12,
                    sent_last_hour: 0,
                    human_approved: true,
                    recording_enabled: true,
                    allow_quiet_hours_override: false,
                },
            }),
        )
        .await;
        assert_eq!(v["verdict"], "allow");
        assert!(v["required_disclosure"].is_string());
        let _ = delete_contact_handler(State(Arc::clone(&state)), AxPath("ops".into()))
            .await
            .expect("delete");
    }
}
