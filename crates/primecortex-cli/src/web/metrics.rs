//! Prometheus text-exposition endpoint (`GET /metrics`, behind `token_gate`).
//!
//! Pure Rust, zero new dependencies; emits `text/plain; version=0.0.4`.

use super::WebState;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use primecortex_orchestrate::{ActionCardStatus, OpenLoopStatus};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

fn card_status_label(status: ActionCardStatus) -> &'static str {
    match status {
        ActionCardStatus::Pending => "pending",
        ActionCardStatus::Approved => "approved",
        ActionCardStatus::Snoozed => "snoozed",
        ActionCardStatus::Ignored => "ignored",
        ActionCardStatus::Executing => "executing",
        ActionCardStatus::Done => "done",
        ActionCardStatus::Failed => "failed",
        ActionCardStatus::Expired => "expired",
    }
}

/// Render current daemon counters in Prometheus text format `0.0.4`.
#[must_use]
pub(super) fn render_metrics(state: &WebState) -> String {
    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "# HELP primecortex_up Daemon health indicator.");
    let _ = writeln!(out, "# TYPE primecortex_up gauge");
    let _ = writeln!(out, "primecortex_up 1");

    let sessions = state.store.list().map(|v| v.len()).unwrap_or(0);
    let _ = writeln!(out, "# HELP primecortex_sessions_total Stored sessions.");
    let _ = writeln!(out, "# TYPE primecortex_sessions_total gauge");
    let _ = writeln!(out, "primecortex_sessions_total {sessions}");

    let teams = state.teams.list().map(|v| v.len()).unwrap_or(0);
    let _ = writeln!(out, "# HELP primecortex_teams_total Configured teams.");
    let _ = writeln!(out, "# TYPE primecortex_teams_total gauge");
    let _ = writeln!(out, "primecortex_teams_total {teams}");

    let routines = state.routines.list().map(|v| v.len()).unwrap_or(0);
    let _ = writeln!(
        out,
        "# HELP primecortex_routines_total Configured routines."
    );
    let _ = writeln!(out, "# TYPE primecortex_routines_total gauge");
    let _ = writeln!(out, "primecortex_routines_total {routines}");

    let open_loops = state.open_loops.list(None).len();
    let _ = writeln!(
        out,
        "# HELP primecortex_open_loops_total Tracked open loops."
    );
    let _ = writeln!(out, "# TYPE primecortex_open_loops_total gauge");
    let _ = writeln!(out, "primecortex_open_loops_total {open_loops}");

    let dlq = state.action_ledger.dead_letters().len();
    let _ = writeln!(
        out,
        "# HELP primecortex_dlq_total Dead-letter queue entries."
    );
    let _ = writeln!(out, "# TYPE primecortex_dlq_total gauge");
    let _ = writeln!(out, "primecortex_dlq_total {dlq}");

    let snap = state.proactive.snapshot();
    let enabled = u8::from(snap.enabled);
    let _ = writeln!(
        out,
        "# HELP primecortex_proactive_enabled Whether proactive mode is enabled (0/1)."
    );
    let _ = writeln!(out, "# TYPE primecortex_proactive_enabled gauge");
    let _ = writeln!(out, "primecortex_proactive_enabled {enabled}");
    let _ = writeln!(
        out,
        "# HELP primecortex_proactive_responsibilities_total Standing responsibilities."
    );
    let _ = writeln!(
        out,
        "# TYPE primecortex_proactive_responsibilities_total gauge"
    );
    let _ = writeln!(
        out,
        "primecortex_proactive_responsibilities_total {}",
        snap.responsibilities.len()
    );
    let _ = writeln!(
        out,
        "# HELP primecortex_proactive_cards_total Action cards grouped by status."
    );
    let _ = writeln!(out, "# TYPE primecortex_proactive_cards_total gauge");
    let mut card_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for card in &snap.cards {
        *card_counts
            .entry(card_status_label(card.status))
            .or_default() += 1;
    }
    for (status, count) in card_counts {
        let _ = writeln!(
            out,
            "primecortex_proactive_cards_total{{status=\"{status}\"}} {count}"
        );
    }

    let _ = writeln!(
        out,
        "# HELP primecortex_open_loops_total Open loops grouped by status."
    );
    let _ = writeln!(out, "# TYPE primecortex_open_loops_total gauge");
    let mut loop_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for st in [
        OpenLoopStatus::Open,
        OpenLoopStatus::Waiting,
        OpenLoopStatus::NeedsUser,
        OpenLoopStatus::Resolved,
        OpenLoopStatus::Dismissed,
    ] {
        loop_counts.insert(st.as_str(), 0);
    }
    for item in state.open_loops.list(None) {
        *loop_counts.entry(item.status.as_str()).or_default() += 1;
    }
    for (status, count) in loop_counts {
        let _ = writeln!(
            out,
            "primecortex_open_loops_total{{status=\"{status}\"}} {count}"
        );
    }
    out
}

pub(super) async fn metrics_handler(State(state): State<Arc<WebState>>) -> Response {
    let body = render_metrics(&state);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{ApprovalHub, TurnOutcome, TurnRunner, TurnUiEvent};
    use primecortex_core::SessionStore;
    use primecortex_orchestrate::{AutonomyTier, OpenLoop};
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

    #[test]
    fn renders_prometheus_metrics_with_loop_and_proactive_counts() {
        let state = WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            Arc::new(NoopRunner),
            "fake",
            "fake-model",
            None,
            "/tmp",
        );
        state
            .open_loops
            .upsert(OpenLoop {
                id: "l1".into(),
                title: "Vendor reply".into(),
                status: OpenLoopStatus::NeedsUser,
                autonomy_tier: AutonomyTier::BoundedActive,
                source_kind: "email".into(),
                source_ref: "t1".into(),
                waiting_on: None,
                deadline_at: None,
                next_check_at: None,
                last_event_at: 1,
                summary: String::new(),
                tags: Vec::new(),
                events: Vec::new(),
            })
            .expect("loop");
        let text = render_metrics(&state);
        assert!(text.contains("primecortex_up 1"));
        assert!(text.contains("primecortex_open_loops_total{status=\"needs_user\"} 1"));
        assert!(text.contains("primecortex_open_loops_total{status=\"open\"} 0"));
        assert!(text.contains("primecortex_proactive_enabled 0"));
    }
}
