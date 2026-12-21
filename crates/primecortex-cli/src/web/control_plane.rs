//! Unified Control-Plane, Meta-Supervisor, Watchdog, Perception & Audit-Verify
//! API endpoints (behind `token_gate`).
//!
//! - `GET /api/control-plane` — unified live overview for Desktop/Web Control-Plane UI
//! - `GET /api/supervisor/bottlenecks` — live Meta-Supervisor findings
//! - `GET /api/health/watchdog` — live self-health watchdog report
//! - `GET /api/perception` (`?model=...`) — resolved `PerceptionMode` + residency defaults
//! - `GET /api/audit/verify` — builds & verifies SHA-256 `AuditChain` over recent audit rows

use super::WebState;
use axum::Json;
use axum::extract::{Query, State};
use primecortex_orchestrate::{AuditChain, SupervisorInput, analyze_bottlenecks, run_watchdog};
use primecortex_provider::{DataResidencyPolicy, resolve_perception_mode};
use serde::Deserialize;
use std::sync::Arc;

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Debug, Deserialize)]
pub(super) struct PerceptionQuery {
    model: Option<String>,
    #[serde(default)]
    supports_video_input: bool,
}

pub(super) async fn tools_list_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let reg = primecortex_tools::builtin_registry();
    let names: Vec<String> = reg.definitions().into_iter().map(|d| d.name).collect();
    Json(serde_json::json!({
        "provider": primecortex_provider::canonical_provider_slug(&state.provider_slug),
        "count": names.len(),
        "tools": names,
    }))
}

pub(super) async fn perception_handler(
    State(state): State<Arc<WebState>>,
    Query(q): Query<PerceptionQuery>,
) -> Json<serde_json::Value> {
    let model = q
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&state.model);
    let mode = resolve_perception_mode(model, q.supports_video_input);
    let policy = DataResidencyPolicy::strict_default();
    Json(serde_json::json!({
        "model": model,
        "perception_mode": mode.as_str(),
        "supports_video_input": q.supports_video_input,
        "residency_policy": policy,
    }))
}

pub(super) async fn watchdog_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let snap = state.proactive.snapshot();
    let report = run_watchdog(&snap, &state.open_loops, &state.action_ledger, now_unix());
    Json(serde_json::json!(report))
}

pub(super) async fn supervisor_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let snap = state.proactive.snapshot();
    let input = SupervisorInput {
        open_loops: state.open_loops.list(None),
        proactive_runs: snap.runs,
        dead_letters: state.action_ledger.dead_letters(),
        teams: state.teams.list().unwrap_or_default(),
    };
    let findings = analyze_bottlenecks(&input, now_unix());
    Json(serde_json::json!({
        "count": findings.len(),
        "findings": findings,
    }))
}

pub(super) async fn audit_verify_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let since = now_unix() - 90 * 86_400;
    let Ok(mut rows) = state.store.query_action_audit(since, 500) else {
        return Json(serde_json::json!({
            "verified": false,
            "chain_mode": "ephemeral_snapshot",
            "error": "failed to query action audit log",
            "entries": 0,
            "head_hash": null,
        }));
    };
    rows.sort_by_key(|r| r.created_at);
    let mut chain = AuditChain::new();
    for r in &rows {
        chain.append(
            r.created_at,
            &r.tool,
            &r.status,
            r.session_id.to_string(),
            &r.detail,
        );
    }
    let ok = chain.verify().is_ok();
    Json(serde_json::json!({
        "verified": ok,
        "chain_mode": "ephemeral_snapshot",
        "entries": chain.entries().len(),
        "head_hash": chain.entries().last().map(|e| e.hash.as_str()),
    }))
}

pub(super) async fn control_plane_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let now = now_unix();
    let snap = state.proactive.snapshot();
    let loops = state.open_loops.list(None);
    let dlq = state.action_ledger.dead_letters();
    let teams = state.teams.list().unwrap_or_default();
    let watchdog = run_watchdog(&snap, &state.open_loops, &state.action_ledger, now);
    let bottlenecks = analyze_bottlenecks(
        &SupervisorInput {
            open_loops: loops.clone(),
            proactive_runs: snap.runs,
            dead_letters: dlq.clone(),
            teams: teams.clone(),
        },
        now,
    );
    let perception_mode = resolve_perception_mode(&state.model, false);
    Json(serde_json::json!({
        "model": state.model,
        "perception_mode": perception_mode.as_str(),
        "residency_policy": DataResidencyPolicy::strict_default(),
        "proactive": {
            "enabled": snap.enabled,
            "responsibilities": snap.responsibilities.len(),
            "cards": snap.cards.len(),
        },
        "open_loops_count": loops.len(),
        "dlq_count": dlq.len(),
        "teams": teams,
        "watchdog": watchdog,
        "bottlenecks": bottlenecks,
    }))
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
    async fn control_plane_perception_watchdog_supervisor_and_audit_verify_work() {
        let state = Arc::new(WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            Arc::new(NoopRunner),
            "google",
            "gemini-4-helium",
            None,
            "/tmp",
        ));
        let Json(cp) = control_plane_handler(State(Arc::clone(&state))).await;
        assert_eq!(cp["perception_mode"], "video_clip");
        assert_eq!(cp["watchdog"]["overall"], "ok");

        let Json(p) = perception_handler(
            State(Arc::clone(&state)),
            Query(PerceptionQuery {
                model: Some("gemini-4-live".into()),
                supports_video_input: false,
            }),
        )
        .await;
        assert_eq!(p["perception_mode"], "realtime_live");

        let Json(av) = audit_verify_handler(State(Arc::clone(&state))).await;
        assert_eq!(av["verified"], true);
    }
}
