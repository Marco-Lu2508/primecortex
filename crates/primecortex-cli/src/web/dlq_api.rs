//! Dead-Letter Queue (DLQ) endpoints backed by `ActionLedger` (behind `token_gate`).
//!
//! - `GET  /api/dlq` — list failed external mutating actions
//! - `POST /api/dlq/{key}/retry` — re-reserve a dead-lettered action for safe retry

use super::{WebState, err_json};
use axum::Json;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use primecortex_orchestrate::ReserveVerdict;
use std::sync::Arc;

pub(super) async fn list_dlq_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let items = state.action_ledger.dead_letters();
    Json(serde_json::json!({
        "count": items.len(),
        "items": items,
    }))
}

pub(super) async fn retry_dlq_handler(
    State(state): State<Arc<WebState>>,
    AxPath(key): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(existing) = state
        .action_ledger
        .dead_letters()
        .into_iter()
        .find(|r| r.key == key)
    else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("dead-letter action `{key}` not found"),
        ));
    };
    let now = chrono::Utc::now().timestamp();
    match state
        .action_ledger
        .try_reserve(key.clone(), existing.action_kind, now, 300)
    {
        Ok(ReserveVerdict::Reserved) => Ok(Json(serde_json::json!({
            "key": key,
            "reserved": true,
        }))),
        Ok(ReserveVerdict::InFlight) => Err(err_json(StatusCode::CONFLICT, "action in flight")),
        Ok(ReserveVerdict::AlreadyCompleted(_)) => {
            Err(err_json(StatusCode::CONFLICT, "action already completed"))
        }
        Err(e) => Err(err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{ApprovalHub, TurnOutcome, TurnRunner, TurnUiEvent};
    use primecortex_core::SessionStore;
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
    async fn lists_and_reserves_dead_letter_entries() {
        let state = Arc::new(WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            Arc::new(NoopRunner),
            "fake",
            "fake-model",
            None,
            "/tmp",
        ));
        state
            .action_ledger
            .try_reserve("mail-1", "email.send", 10, 60)
            .expect("reserve");
        state
            .action_ledger
            .mark_failed_to_dlq("mail-1", "SMTP 421", 20)
            .expect("dlq");

        let Json(list) = list_dlq_handler(State(Arc::clone(&state))).await;
        assert_eq!(list["count"], 1);
        let Json(retried) = retry_dlq_handler(State(Arc::clone(&state)), AxPath("mail-1".into()))
            .await
            .expect("retry ok");
        assert_eq!(retried["reserved"], true);
        let (st, _) = retry_dlq_handler(State(Arc::clone(&state)), AxPath("mail-1".into()))
            .await
            .expect_err("already reserved must 404 from dlq");
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
}
