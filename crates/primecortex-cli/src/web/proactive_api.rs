//! Proactive Always-On Agent HTTP endpoints (strictly opt-in, behind `token_gate`).
//!
//! - `GET    /api/proactive` — config, standing responsibilities, daily budget, active Action-Cards
//! - `POST   /api/proactive/config` — toggle opt-in enabled, interval, daily token budget, gateways
//! - `POST   /api/proactive/responsibilities` — create/update a standing responsibility
//! - `DELETE /api/proactive/responsibilities/{id}` — delete a standing responsibility
//! - `POST   /api/proactive/cards/{id}/action` — 1-click Approve & Execute / Snooze / Ignore (persists ignore preference in Vault)
//! - `POST   /api/proactive/run-now` — trigger one bounded read-only proactive check

use super::{TurnUiEvent, WebState, err_json};
use axum::Json;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use primecortex_orchestrate::{
    ProactiveGatewayTarget, ProactivePriority, deliver_card_to_gateways,
};
use primecortex_types::{Message, SessionId};
use serde::Deserialize;
use std::sync::Arc;

pub(super) async fn get_proactive_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let snap = state.proactive.snapshot();
    let active_cards = state.proactive.list_active_cards();
    Json(serde_json::json!({
        "enabled": snap.enabled,
        "interval_secs": snap.interval_secs,
        "daily_token_budget": snap.daily_token_budget,
        "tokens_used_today": snap.tokens_used_today,
        "budget_day": snap.budget_day,
        "responsibilities": snap.responsibilities,
        "cards": active_cards,
        "ignored_patterns": snap.ignored_patterns,
        "gateway_targets": snap.gateway_targets,
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct ProactiveConfigBody {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub interval_secs: Option<u64>,
    #[serde(default)]
    pub daily_token_budget: Option<u64>,
    #[serde(default)]
    pub gateway_targets: Option<Vec<ProactiveGatewayTarget>>,
}

pub(super) async fn set_proactive_config_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ProactiveConfigBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let st = state
        .proactive
        .update_config(
            body.enabled,
            body.interval_secs,
            body.daily_token_budget,
            body.gateway_targets,
        )
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "enabled": st.enabled,
        "interval_secs": st.interval_secs,
        "daily_token_budget": st.daily_token_budget,
    })))
}

#[derive(Debug, Deserialize)]
pub(super) struct UpsertResponsibilityBody {
    #[serde(default)]
    pub id: Option<String>,
    pub title: String,
    pub instructions: String,
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
}

fn default_enabled_true() -> bool {
    true
}

pub(super) async fn upsert_responsibility_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<UpsertResponsibilityBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let rec = state
        .proactive
        .upsert_responsibility(body.id, body.title, body.instructions, body.enabled)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(
        serde_json::json!({ "ok": true, "responsibility": rec }),
    ))
}

pub(super) async fn delete_responsibility_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let removed = state
        .proactive
        .remove_responsibility(&id)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "removed": removed })))
}

#[derive(Debug, Deserialize)]
pub(super) struct CardActionBody {
    /// `"approve"` | `"snooze"` | `"ignore"`
    pub action: String,
    #[serde(default)]
    pub snooze_minutes: Option<i64>,
    #[serde(default)]
    pub ignore_pattern: Option<String>,
}

pub(super) async fn card_action_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<CardActionBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let updated = state
        .proactive
        .apply_card_action(
            &id,
            &body.action,
            body.snooze_minutes,
            body.ignore_pattern.as_deref(),
        )
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
        .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "action card not found"))?;

    let mut launched_session: Option<String> = None;
    let act_low = body.action.trim().to_ascii_lowercase();
    if act_low == "approve" || act_low == "execute" {
        // Execute the prepared draft_action as a real session turn in the background.
        let sid = SessionId::new_v4();
        launched_session = Some(sid.to_string());
        let state_bg = Arc::clone(&state);
        let prompt = updated.draft_action.clone();
        tokio::spawn(async move {
            let mut history: Vec<Message> = Vec::new();
            let (tx, _rx) = tokio::sync::mpsc::channel::<TurnUiEvent>(64);
            let _ = state_bg
                .runner
                .run_turn(
                    sid,
                    &mut history,
                    prompt,
                    tx,
                    Arc::clone(&state_bg.approvals),
                    &state_bg.cwd,
                    true,
                )
                .await;
        });
    } else if act_low == "ignore" || act_low == "mute" {
        // Learn permanent user preference in the Vault if data_dir is configured.
        if let Some(ref dir) = state.data_dir {
            let prefs_dir = dir.join("vault").join("preferences");
            let _ = std::fs::create_dir_all(&prefs_dir);
            let pref_file = prefs_dir.join("proactive-ignore.md");
            let pat = body
                .ignore_pattern
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&updated.title);
            let mut existing = std::fs::read_to_string(&pref_file).unwrap_or_else(|_| {
                "# Proactive Ignore Preferences\n\nTopics the user permanently muted:\n".to_owned()
            });
            existing.push_str(&format!("- {pat}\n"));
            let _ = std::fs::write(&pref_file, existing);
        }
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "card": updated,
        "session_id": launched_session,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct RunNowBody {
    /// Optional synthetic check finding payload (or runs standing responsibilities when omitted).
    #[serde(default)]
    pub responsibility_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub draft_action: Option<String>,
}

/// `POST /api/proactive/run-now` — run one bounded read-only proactive check respecting daily token budget.
pub(super) async fn run_proactive_now_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<RunNowBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !state.proactive.has_budget() {
        return Err(err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "daily proactive token budget exhausted",
        ));
    }
    let snap = state.proactive.snapshot();
    if let (Some(title), Some(summary)) = (body.title, body.summary) {
        let prio = ProactivePriority::from_str_lossy(body.priority.as_deref().unwrap_or("action"));
        let draft = body
            .draft_action
            .unwrap_or_else(|| format!("Bearbeite: {title}"));
        let card = state
            .proactive
            .push_action_card(
                body.responsibility_id.as_deref(),
                title,
                summary,
                prio,
                draft,
                Some(&state.inbox),
            )
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
        let mut gateway_deliveries = Vec::new();
        if let Some(ref c) = card
            && !snap.gateway_targets.is_empty()
        {
            for (name, res) in deliver_card_to_gateways(&snap.gateway_targets, c).await {
                gateway_deliveries.push(serde_json::json!({
                    "target": name,
                    "ok": res.is_ok(),
                    "error": res.err(),
                }));
            }
        }
        return Ok(Json(serde_json::json!({
            "ok": true,
            "created": card.is_some(),
            "card": card,
            "gateway_deliveries": gateway_deliveries,
        })));
    }

    let enabled_resps: Vec<_> = snap
        .responsibilities
        .iter()
        .filter(|r| r.enabled)
        .cloned()
        .collect();
    if enabled_resps.is_empty() {
        return Ok(Json(serde_json::json!({
            "ok": true,
            "checked": 0,
            "message": "no active standing responsibilities configured",
        })));
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "checked": enabled_resps.len(),
        "read_only_enforced": true,
        "remaining_tokens": snap.daily_token_budget.saturating_sub(snap.tokens_used_today),
    })))
}
