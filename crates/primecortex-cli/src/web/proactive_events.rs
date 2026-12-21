//! Event-driven webhook / API trigger bridge for the proactive always-on loop.
//!
//! Coalesces incoming events into `ProactiveStore::enqueue_event_check` so the
//! proactive ticker runs at most one immediate check per responsibility.

use super::{WebState, err_json};
use axum::Json;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use primecortex_orchestrate::{ProactiveStore, enqueue_event_check};
use std::sync::Arc;

/// Queue coalesced proactive checks for every enabled, unpaused standing
/// responsibility matching `event_id` (by exact `id`, or tag
/// `webhook:<event_id>` / `event:<event_id>`, case-insensitive).
/// Returns the IDs newly added to the queue.
pub(crate) fn queue_matching_webhook_events(store: &ProactiveStore, event_id: &str) -> Vec<String> {
    let needle = event_id.trim();
    if needle.is_empty() {
        return Vec::new();
    }
    let webhook_tag = format!("webhook:{needle}").to_ascii_lowercase();
    let event_tag = format!("event:{needle}").to_ascii_lowercase();
    let snap = store.snapshot();
    let mut queued = Vec::new();
    for resp in &snap.responsibilities {
        if !resp.enabled || resp.paused_reason.is_some() {
            continue;
        }
        let matches = resp.id == needle
            || resp.tags.iter().any(|t| {
                let low = t.trim().to_ascii_lowercase();
                low == webhook_tag || low == event_tag
            });
        if matches && enqueue_event_check(store, &resp.id) {
            queued.push(resp.id.clone());
        }
    }
    queued
}

/// `POST /api/proactive/event/{id}` — enqueue one coalesced event check for an
/// existing enabled standing responsibility (behind `token_gate`).
pub(super) async fn trigger_proactive_event_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let snap = state.proactive.snapshot();
    let Some(resp) = snap.responsibilities.iter().find(|r| r.id == id) else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown proactive responsibility `{id}`"),
        ));
    };
    if !resp.enabled || resp.paused_reason.is_some() {
        return Err(err_json(
            StatusCode::CONFLICT,
            &format!("proactive responsibility `{id}` is disabled or paused"),
        ));
    }
    super::proactive_api::ensure_proactive_ticker(&state);
    let queued = enqueue_event_check(&state.proactive, &id);
    Ok(Json(serde_json::json!({
        "responsibility_id": id,
        "queued": queued,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{ApprovalHub, TurnOutcome, TurnRunner, TurnUiEvent, WebState};
    use primecortex_core::SessionStore;
    use primecortex_orchestrate::StandingResponsibility;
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

    fn resp(
        id: &str,
        tags: &[&str],
        enabled: bool,
        paused: Option<&str>,
    ) -> StandingResponsibility {
        StandingResponsibility {
            id: id.to_owned(),
            title: id.to_owned(),
            instructions: "check".to_owned(),
            enabled,
            last_state_hash: None,
            last_checked_unix: None,
            cron: None,
            zone: String::new(),
            interval_secs: 0,
            tier: "scan".to_owned(),
            daily_token_cap: None,
            tags: tags.iter().map(|s| (*s).to_owned()).collect(),
            quiet_hours: None,
            paused_reason: paused.map(str::to_owned),
            consecutive_no_accept: 0,
            daily_tokens_used: 0,
            daily_tokens_day: String::new(),
        }
    }

    fn add_resp(store: &ProactiveStore, id: &str, tags: &[&str], enabled: bool) {
        store
            .upsert_responsibility_ex(
                Some(id.to_owned()),
                id,
                "check",
                enabled,
                None,
                None,
                0,
                "scan".to_owned(),
                None,
                tags.iter().map(|s| (*s).to_owned()).collect(),
                None,
            )
            .expect("upsert");
    }

    #[test]
    fn webhook_matching_selects_id_and_tags_skips_disabled_and_coalesces() {
        let store = ProactiveStore::in_memory();
        add_resp(&store, "ci-hook", &[], true);
        add_resp(&store, "alerts", &["webhook:ci-hook"], true);
        add_resp(&store, "events", &["event:CI-HOOK"], true);
        add_resp(&store, "off", &["webhook:ci-hook"], false);
        add_resp(&store, "other", &["webhook:deploy"], true);

        let mut first = queue_matching_webhook_events(&store, "ci-hook");
        first.sort();
        assert_eq!(first, vec!["alerts", "ci-hook", "events"]);
        // Duplicate deliveries coalesce until drained.
        assert!(queue_matching_webhook_events(&store, "ci-hook").is_empty());
        let mut drained = store.drain_event_checks();
        drained.sort();
        assert_eq!(drained, first);

        let paused = resp("p", &["webhook:ci-hook"], true, Some("manual"));
        assert!(paused.paused_reason.is_some());
    }

    #[tokio::test]
    async fn event_endpoint_validates_state_and_coalesces() {
        let state = Arc::new(WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            Arc::new(NoopRunner),
            "fake",
            "fake-model",
            None,
            "/tmp",
        ));
        add_resp(&state.proactive, "r-live", &[], true);
        add_resp(&state.proactive, "r-off", &[], false);

        let (st404, _) =
            trigger_proactive_event_handler(State(Arc::clone(&state)), AxPath("missing".into()))
                .await
                .expect_err("unknown must 404");
        assert_eq!(st404, StatusCode::NOT_FOUND);

        let (st409, _) =
            trigger_proactive_event_handler(State(Arc::clone(&state)), AxPath("r-off".into()))
                .await
                .expect_err("disabled must 409");
        assert_eq!(st409, StatusCode::CONFLICT);

        let Json(first) =
            trigger_proactive_event_handler(State(Arc::clone(&state)), AxPath("r-live".into()))
                .await
                .expect("first ok");
        assert_eq!(first["queued"], true);
        let Json(second) =
            trigger_proactive_event_handler(State(Arc::clone(&state)), AxPath("r-live".into()))
                .await
                .expect("second ok");
        assert_eq!(second["queued"], false);
        assert_eq!(state.proactive.drain_event_checks(), vec!["r-live"]);
    }
}
