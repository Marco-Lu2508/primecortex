//! Proactive Always-On Agent HTTP endpoints (strictly opt-in, behind `token_gate`).
//!
//! - `GET    /api/proactive` — config, standing responsibilities, daily budget, active Action-Cards
//! - `POST   /api/proactive/config` — toggle opt-in enabled, interval, daily token budget, gateways
//! - `POST   /api/proactive/responsibilities` — create/update a standing responsibility
//! - `DELETE /api/proactive/responsibilities/{id}` — delete a standing responsibility
//! - `POST   /api/proactive/cards/{id}/action` — 1-click Approve & Execute / Snooze / Ignore (persists ignore preference in Vault)
//! - `POST   /api/proactive/run-now` — trigger one bounded read-only proactive check

use super::{AgentTurnRunner, ApprovalHub, TurnRunner, TurnUiEvent, WebState, err_json};
use axum::Json;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use primecortex_orchestrate::{
    ProactiveGatewayTarget, ProactivePriority, ProactiveRunRecord, ProactiveRunRequest,
    ProactiveRunTrigger, ProactiveRunner, ProactiveRunnerOutcome, deliver_card_to_gateways,
    due_responsibilities, next_due_unix, run_responsibility_check,
};
use primecortex_provider::Provider;
use primecortex_types::{Message, PrimeCortexError, Result, SessionId};
use serde::Deserialize;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn usage_tokens(usage: &primecortex_provider::Usage) -> Option<u64> {
    if usage.turns_reported > 0 {
        Some(usage.total())
    } else {
        None
    }
}

/// Rebuild the active catalog provider for a requested tier model
/// when a data dir is configured (same resolution the normal turn
/// path uses); falls back to the attached provider otherwise.
fn provider_for_requested_model(
    state: &WebState,
    requested: &str,
    fallback: Arc<dyn Provider>,
) -> Arc<dyn Provider> {
    if fallback.slug() == "fake" {
        return fallback;
    }
    let Some(dir) = &state.data_dir else {
        return fallback;
    };
    let Ok(pcfg) = primecortex_provider::catalog::ProvidersConfig::load(dir) else {
        return fallback;
    };
    let Some(r) = pcfg.resolve_active_any(Some(requested)) else {
        return fallback;
    };
    let oauth_store = primecortex_provider::oauth::OAuthTokenStore::load(dir).unwrap_or_default();
    let effective_key = if r.api_key.is_empty() {
        oauth_store
            .get(&r.id)
            .map(|t| t.access_token.clone())
            .unwrap_or_default()
    } else {
        r.api_key.clone()
    };
    primecortex_provider::catalog::build_provider_for_wire(
        &r.id,
        r.wire,
        effective_key,
        r.base_url,
        r.model,
        r.region.as_deref(),
    )
}

/// Adapts the web [`super::TurnRunner`] seam to the proactive
/// loop's [`ProactiveRunner`]. When a delegation provider is
/// attached (production wiring), the turn runs on a fresh
/// [`AgentTurnRunner`] carrying only the loop's read-only registry
/// and fence system prompt, without a data dir (so plugins/vault/
/// A2A tools are not re-registered). Without an attached provider
/// (test embeddings) it falls back to the state's runner with the
/// fence prompt embedded in the turn text — that embedding cannot
/// swap registries, so the mechanical fence relies on the runner.
struct WebProactiveRunner {
    state: Arc<WebState>,
}

impl ProactiveRunner for WebProactiveRunner {
    fn run_proactive_turn<'a>(
        &'a self,
        request: ProactiveRunRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProactiveRunnerOutcome>> + Send + 'a>> {
        Box::pin(async move {
            let state = &self.state;
            if let Some(provider) = &state.provider {
                let provider_used = match &request.model {
                    Some(m) if m != provider.default_model() => {
                        provider_for_requested_model(state, m, provider.clone())
                    }
                    _ => provider.clone(),
                };
                let model_used = provider_used.default_model().to_owned();
                let mut cfg = state.agent_cfg.clone();
                cfg.system = request.system_prompt.clone();
                cfg.budget.max_turn_tokens = Some(request.max_tokens);
                cfg.budget.max_session_tokens = None;
                let runner = AgentTurnRunner::new(provider_used, Arc::new(request.tools), cfg);
                let mut history: Vec<Message> = Vec::new();
                let (tx, _rx) = tokio::sync::mpsc::channel::<TurnUiEvent>(64);
                let outcome = runner
                    .run_turn(
                        SessionId::new_v4(),
                        &mut history,
                        request.user_prompt.clone(),
                        tx,
                        Arc::new(ApprovalHub::default()),
                        &state.cwd,
                        false,
                    )
                    .await
                    .map_err(|e| PrimeCortexError::Storage(format!("proactive turn: {e}")))?;
                return Ok(ProactiveRunnerOutcome {
                    text: outcome.text,
                    tokens_actual: usage_tokens(&outcome.usage),
                    model_used,
                });
            }
            let prompt = format!("{}\n\n{}", request.system_prompt, request.user_prompt);
            let mut history: Vec<Message> = Vec::new();
            let (tx, _rx) = tokio::sync::mpsc::channel::<TurnUiEvent>(64);
            let outcome = state
                .runner
                .run_turn(
                    SessionId::new_v4(),
                    &mut history,
                    prompt,
                    tx,
                    Arc::new(ApprovalHub::default()),
                    &state.cwd,
                    false,
                )
                .await
                .map_err(|e| PrimeCortexError::Storage(format!("proactive turn: {e}")))?;
            Ok(ProactiveRunnerOutcome {
                text: outcome.text,
                tokens_actual: usage_tokens(&outcome.usage),
                model_used: state.model.clone(),
            })
        })
    }
}

/// Session ids with a live turn right now (running or attached
/// live streams) — the reaper's keep-set.
async fn live_execution_session_ids(state: &WebState) -> HashSet<String> {
    let mut out = HashSet::new();
    {
        let running = state.running_turns.lock().await;
        out.extend(running.iter().map(|sid| sid.to_string()));
    }
    {
        let live = state.live_turns.lock().await;
        out.extend(live.keys().map(|sid| sid.to_string()));
    }
    out
}

/// Fail `Executing` cards whose execution session has no live turn.
async fn reap_interrupted_cards(state: &WebState) {
    let live = live_execution_session_ids(state).await;
    let _ = state.proactive.reap_interrupted_cards(&live);
}

/// Spawn the single 60 s proactive ticker when a persistent store
/// is attached and proactive mode is enabled. Idempotent; called
/// from `router::serve` at server start and re-checked on
/// proactive API calls (enabling starts it without a restart;
/// disabling makes the loop skip checks). The ticker reaps
/// interrupted `Executing` cards at start and on every tick.
pub(super) fn ensure_proactive_ticker(state: &Arc<WebState>) {
    use std::sync::atomic::Ordering;
    if state.proactive_ticker_started.swap(true, Ordering::SeqCst) {
        return;
    }
    let snap = state.proactive.snapshot();
    if !state.proactive.is_persistent() || !snap.enabled {
        state
            .proactive_ticker_started
            .store(false, Ordering::SeqCst);
        return;
    }
    if tokio::runtime::Handle::try_current().is_err() {
        state
            .proactive_ticker_started
            .store(false, Ordering::SeqCst);
        return;
    }
    let bg = Arc::clone(state);
    tokio::spawn(async move {
        reap_interrupted_cards(&bg).await;
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;
            reap_interrupted_cards(&bg).await;
            let snap = bg.proactive.snapshot();
            if !snap.enabled {
                continue;
            }
            let now = now_unix();
            let due = due_responsibilities(&snap, now);
            let events = bg.proactive.drain_event_checks();
            let runner = WebProactiveRunner {
                state: Arc::clone(&bg),
            };
            let mut seen: HashSet<String> = HashSet::new();
            for id in due {
                if seen.insert(id.clone()) {
                    let has_cron = snap
                        .responsibilities
                        .iter()
                        .find(|r| r.id == id)
                        .is_some_and(|r| r.cron.is_some());
                    let trigger = if has_cron {
                        ProactiveRunTrigger::Cron
                    } else {
                        ProactiveRunTrigger::Ticker
                    };
                    let _ = run_responsibility_check(
                        &bg.proactive,
                        &id,
                        &runner,
                        Some(&bg.inbox),
                        trigger,
                    )
                    .await;
                }
            }
            for id in events {
                if seen.insert(id.clone()) {
                    let _ = run_responsibility_check(
                        &bg.proactive,
                        &id,
                        &runner,
                        Some(&bg.inbox),
                        ProactiveRunTrigger::Event,
                    )
                    .await;
                }
            }
        }
    });
}

fn run_entry(record: &ProactiveRunRecord) -> serde_json::Value {
    serde_json::json!({
        "run_id": record.run_id,
        "responsibility_id": record.responsibility_id,
        "cards_created": record.cards_created,
        "tokens_reserved": record.tokens_reserved,
        "tokens_actual": record.tokens_actual,
        "outcome": serde_json::to_value(record.outcome).unwrap_or_else(|_| serde_json::json!("none")),
        "model": record.model,
    })
}

pub(super) async fn get_proactive_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    ensure_proactive_ticker(&state);
    let _ = state.proactive.expire_cards();
    let snap = state.proactive.snapshot();
    let active_cards = state.proactive.list_active_cards();
    let now = now_unix();
    let mut responsibilities =
        serde_json::to_value(&snap.responsibilities).unwrap_or_else(|_| serde_json::json!([]));
    if let Some(arr) = responsibilities.as_array_mut() {
        for (i, item) in arr.iter_mut().enumerate() {
            if let Some(resp) = snap.responsibilities.get(i) {
                item["next_due_unix"] = serde_json::json!(next_due_unix(&snap, resp, now));
            }
        }
    }
    let recent_runs: Vec<&primecortex_orchestrate::ProactiveRunRecord> =
        snap.runs.iter().rev().take(50).collect();
    Json(serde_json::json!({
        "enabled": snap.enabled,
        "interval_secs": snap.interval_secs,
        "daily_token_budget": snap.daily_token_budget,
        "tokens_used_today": snap.tokens_used_today,
        "tokens_reserved_today": snap.tokens_reserved_today,
        "budget_day": snap.budget_day,
        "default_zone": snap.default_zone,
        "scan_model": snap.scan_model,
        "deep_model": snap.deep_model,
        "responsibilities": responsibilities,
        "cards": active_cards,
        "runs": recent_runs,
        "ignored_patterns": snap.ignored_patterns.iter().map(|row| row.pattern.clone()).collect::<Vec<_>>(),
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
    /// Scan-tier model name (`""` clears to the runner default).
    #[serde(default)]
    pub scan_model: Option<String>,
    /// Deep-tier model name (`""` clears to the runner default).
    #[serde(default)]
    pub deep_model: Option<String>,
}

pub(super) async fn set_proactive_config_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ProactiveConfigBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut st = state
        .proactive
        .update_config(
            body.enabled,
            body.interval_secs,
            body.daily_token_budget,
            body.gateway_targets,
        )
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    if body.scan_model.is_some() || body.deep_model.is_some() {
        st = state
            .proactive
            .set_tier_models(body.scan_model.clone(), body.deep_model.clone())
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    }
    ensure_proactive_ticker(&state);
    Ok(Json(serde_json::json!({
        "ok": true,
        "enabled": st.enabled,
        "interval_secs": st.interval_secs,
        "daily_token_budget": st.daily_token_budget,
        "scan_model": st.scan_model,
        "deep_model": st.deep_model,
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
    #[serde(default)]
    pub cron: Option<String>,
    #[serde(default)]
    pub zone: Option<String>,
    #[serde(default)]
    pub interval_secs: u64,
    #[serde(default = "default_tier_scan")]
    pub tier: String,
    #[serde(default)]
    pub daily_token_cap: Option<u64>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub quiet_hours: Option<(u8, u8)>,
}

fn default_enabled_true() -> bool {
    true
}

fn default_tier_scan() -> String {
    "scan".to_owned()
}

pub(super) async fn upsert_responsibility_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<UpsertResponsibilityBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let rec = state
        .proactive
        .upsert_responsibility_ex(
            body.id,
            body.title,
            body.instructions,
            body.enabled,
            body.cron,
            body.zone,
            body.interval_secs,
            body.tier,
            body.daily_token_cap,
            body.tags,
            body.quiet_hours,
        )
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
    let act_low = body.action.trim().to_ascii_lowercase();
    // WEB-9: approve is one-shot. A replayed approve (double-click,
    // retried POST) on a non-actionable card is a 409 and never
    // spawns a second execution.
    if act_low == "approve" || act_low == "execute" {
        let snap = state.proactive.snapshot();
        match snap.cards.iter().find(|c| c.id == id) {
            None => {
                return Err(err_json(StatusCode::NOT_FOUND, "action card not found"));
            }
            Some(card)
                if !matches!(
                    card.status,
                    primecortex_orchestrate::ActionCardStatus::Pending
                        | primecortex_orchestrate::ActionCardStatus::Snoozed
                ) =>
            {
                return Err(err_json(
                    StatusCode::CONFLICT,
                    "action card is not actionable (already approved, executing, or finished)",
                ));
            }
            Some(_) => {}
        }
    }
    let updated = state
        .proactive
        .apply_card_action(
            &id,
            &body.action,
            body.snooze_minutes,
            body.ignore_pattern.as_deref(),
        )
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("not actionable") {
                err_json(StatusCode::CONFLICT, &msg)
            } else {
                err_json(StatusCode::BAD_REQUEST, &msg)
            }
        })?
        .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "action card not found"))?;

    let mut response_card = updated.clone();
    let mut launched_session: Option<String> = None;
    if act_low == "approve" || act_low == "execute" {
        // Execute the prepared draft_action as a real session turn
        // in the background — only when THIS call wins the
        // Approved -> Executing transition (atomic in the store).
        let sid = SessionId::new_v4();
        let executing = state
            .proactive
            .mark_card_executing(&id, &sid.to_string())
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
            .ok_or_else(|| {
                err_json(
                    StatusCode::CONFLICT,
                    "action card execution was already claimed",
                )
            })?;
        response_card = executing;
        launched_session = Some(sid.to_string());
        state.running_turns.lock().await.insert(sid);
        let state_bg = Arc::clone(&state);
        let prompt = updated.draft_action.clone();
        let card_id_bg = id.clone();
        tokio::spawn(async move {
            let mut history: Vec<Message> = Vec::new();
            let (tx, _rx) = tokio::sync::mpsc::channel::<TurnUiEvent>(64);
            let result = state_bg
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
            let status = match &result {
                Ok(outcome) if outcome.finished_cleanly => {
                    primecortex_orchestrate::ActionCardStatus::Done
                }
                _ => primecortex_orchestrate::ActionCardStatus::Failed,
            };
            let _ = state_bg
                .proactive
                .set_card_execution_status(&card_id_bg, status);
            state_bg.running_turns.lock().await.remove(&sid);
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
        "card": response_card,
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

/// `POST /api/proactive/run-now` — with `title`+`summary` push one manual card;
/// otherwise run the real read-only research loop (all enabled
/// responsibilities, or the one `responsibility_id`).
pub(super) async fn run_proactive_now_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<RunNowBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    ensure_proactive_ticker(&state);
    let snap = state.proactive.snapshot();
    if let (Some(title), Some(summary)) = (body.title, body.summary) {
        if !state.proactive.has_budget() {
            return Err(err_json(
                StatusCode::TOO_MANY_REQUESTS,
                "daily proactive token budget exhausted",
            ));
        }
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

    let ids: Vec<String> = match &body.responsibility_id {
        Some(id) => vec![id.clone()],
        None => snap
            .responsibilities
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.id.clone())
            .collect(),
    };
    if ids.is_empty() {
        return Ok(Json(serde_json::json!({
            "ok": true,
            "checked": 0,
            "runs": [],
            "message": "no active standing responsibilities configured",
        })));
    }
    let runner = WebProactiveRunner {
        state: Arc::clone(&state),
    };
    let mut runs = Vec::new();
    for id in &ids {
        match run_responsibility_check(
            &state.proactive,
            id,
            &runner,
            Some(&state.inbox),
            ProactiveRunTrigger::Manual,
        )
        .await
        {
            Ok(record) => runs.push(run_entry(&record)),
            Err(e) => runs.push(serde_json::json!({
                "run_id": "",
                "responsibility_id": id,
                "cards_created": 0,
                "tokens_reserved": 0,
                "tokens_actual": null,
                "outcome": "error",
                "model": "",
                "error": e.to_string(),
            })),
        }
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "checked": runs.len(),
        "read_only_enforced": true,
        "remaining_tokens": state.proactive.available_tokens(),
        "runs": runs,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_core::{SessionStore, TurnOutcome};
    use primecortex_provider::Usage;
    use primecortex_types::Message as TypesMessage;
    use std::time::Duration;
    use tokio::sync::mpsc;

    struct FakeTurnRunner {
        text: String,
        fail: bool,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl TurnRunner for FakeTurnRunner {
        fn run_turn<'a>(
            &'a self,
            _session_id: SessionId,
            _history: &'a mut Vec<TypesMessage>,
            _text: String,
            _events: mpsc::Sender<TurnUiEvent>,
            _approvals: Arc<ApprovalHub>,
            _cwd: &'a str,
            _persist: bool,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<TurnOutcome, String>> + Send + 'a>>
        {
            let text = self.text.clone();
            let fail = self.fail;
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    return Err("fake turn failure".to_owned());
                }
                Ok(TurnOutcome {
                    text,
                    tools_run: Vec::new(),
                    steps: 1,
                    finished_cleanly: true,
                    usage: Usage {
                        prompt_tokens: 10,
                        completion_tokens: 5,
                        turns_reported: 1,
                        ..Usage::default()
                    },
                    cancelled: false,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge: false,
                    stall_would_abort: false,
                    budget_exhausted: false,
                    persist_error: false,
                    output_truncated: false,
                    degenerate_output: false,
                    runaway: primecortex_core::RunawayTelemetry::default(),
                })
            })
        }
    }

    fn test_state(text: &str, fail: bool) -> Arc<WebState> {
        let runner: Arc<dyn TurnRunner> = Arc::new(FakeTurnRunner {
            text: text.to_owned(),
            fail,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        Arc::new(WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            runner,
            "fake",
            "fake-model",
            None,
            "/tmp",
        ))
    }

    async fn poll_card_status(
        store: &primecortex_orchestrate::ProactiveStore,
        card_id: &str,
        want: &str,
    ) -> bool {
        for _ in 0..200 {
            let snap = store.snapshot();
            if let Some(card) = snap.cards.iter().find(|c| c.id == card_id)
                && serde_json::to_value(card.status).expect("status").as_str() == Some(want)
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn run_now_without_title_runs_real_loop_and_records_run() {
        let text = r#"{"cards":[{"title":"CI failed","summary":"clippy failed","priority":"urgent","draft_action":"fix it","sources":[{"kind":"ci","ref":"run-9","excerpt":"log line"}]}]}"#;
        let state = test_state(text, false);
        let resp = state
            .proactive
            .upsert_responsibility(None, "CI Watcher", "watch ci", true)
            .expect("upsert");

        let Json(resp_json) =
            run_proactive_now_handler(State(Arc::clone(&state)), Json(RunNowBody::default()))
                .await
                .expect("run-now");
        assert_eq!(resp_json["checked"], 1);
        let runs = resp_json["runs"].as_array().expect("runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["outcome"], "cards");
        assert_eq!(runs[0]["cards_created"], 1);
        assert_eq!(runs[0]["tokens_actual"], 15);

        let snap = state.proactive.snapshot();
        assert_eq!(snap.cards.len(), 1);
        assert_eq!(snap.cards[0].run_id, runs[0]["run_id"]);
        assert_eq!(
            snap.cards[0].responsibility_id.as_deref(),
            Some(resp.id.as_str())
        );
        assert_eq!(snap.tokens_used_today, 15);
        assert_eq!(snap.runs.len(), 1);

        let Json(get_json) = get_proactive_handler(State(Arc::clone(&state))).await;
        assert_eq!(get_json["runs"].as_array().expect("runs").len(), 1);
        let resps = get_json["responsibilities"].as_array().expect("resps");
        assert!(resps[0]["next_due_unix"].is_number());
        assert!(resps[0]["paused_reason"].is_null());
    }

    #[tokio::test]
    async fn run_now_manual_title_summary_path_unchanged() {
        let state = test_state("unused", false);
        let Json(resp_json) = run_proactive_now_handler(
            State(Arc::clone(&state)),
            Json(RunNowBody {
                responsibility_id: None,
                title: Some("Manual finding".into()),
                summary: Some("from the UI".into()),
                priority: Some("action".into()),
                draft_action: None,
            }),
        )
        .await
        .expect("run-now");
        assert_eq!(resp_json["created"], true);
        assert_eq!(state.proactive.snapshot().cards.len(), 1);
    }

    #[tokio::test]
    async fn approve_closure_marks_executing_then_done() {
        let state = test_state("done text", false);
        let card = state
            .proactive
            .push_action_card(
                None,
                "Task",
                "summary",
                ProactivePriority::Action,
                "do the thing",
                None,
            )
            .expect("push")
            .expect("card");

        let Json(resp_json) = card_action_handler(
            State(Arc::clone(&state)),
            AxPath(card.id.clone()),
            Json(CardActionBody {
                action: "approve".into(),
                snooze_minutes: None,
                ignore_pattern: None,
            }),
        )
        .await
        .expect("approve");
        assert_eq!(resp_json["card"]["status"], "executing");
        let session_id = resp_json["session_id"].as_str().expect("session id");
        assert!(
            poll_card_status(&state.proactive, &card.id, "done").await,
            "card should reach done"
        );
        let snap = state.proactive.snapshot();
        let done = snap.cards.iter().find(|c| c.id == card.id).expect("card");
        assert_eq!(done.execution_session_id.as_deref(), Some(session_id));
    }

    #[tokio::test]
    async fn approve_closure_failed_turn_marks_failed() {
        let state = test_state("", true);
        let card = state
            .proactive
            .push_action_card(
                None,
                "Task",
                "summary",
                ProactivePriority::Action,
                "do the thing",
                None,
            )
            .expect("push")
            .expect("card");
        let Json(_) = card_action_handler(
            State(Arc::clone(&state)),
            AxPath(card.id.clone()),
            Json(CardActionBody {
                action: "approve".into(),
                snooze_minutes: None,
                ignore_pattern: None,
            }),
        )
        .await
        .expect("approve");
        assert!(
            poll_card_status(&state.proactive, &card.id, "failed").await,
            "card should reach failed"
        );
    }

    fn persistent_state(text: &str, enabled: bool) -> (Arc<WebState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("pc-proactive-ticker-{}", SessionId::new_v4()));
        let pstore =
            primecortex_orchestrate::ProactiveStore::open(&dir).expect("open proactive store");
        pstore
            .update_config(Some(enabled), None, None, None)
            .expect("config");
        let runner: Arc<dyn TurnRunner> = Arc::new(FakeTurnRunner {
            text: text.to_owned(),
            fail: false,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        });
        let mut ws = WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            runner,
            "fake",
            "fake-model",
            None,
            "/tmp",
        );
        ws.proactive = Arc::new(pstore);
        (Arc::new(ws), dir)
    }

    async fn poll_runs(store: &primecortex_orchestrate::ProactiveStore, at_least: usize) -> bool {
        for _ in 0..200 {
            if store.snapshot().runs.len() >= at_least {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn ticker_start_hook_runs_due_responsibility_without_api_call() {
        use std::sync::atomic::Ordering;
        let text = r#"{"cards":[{"title":"CI failed","summary":"clippy failed","priority":"urgent","draft_action":"fix it","sources":[]}]}"#;
        let (state, dir) = persistent_state(text, true);
        state
            .proactive
            .upsert_responsibility(None, "CI Watcher", "watch ci", true)
            .expect("upsert");
        // Exactly what router::serve calls at server start.
        ensure_proactive_ticker(&state);
        assert!(state.proactive_ticker_started.load(Ordering::SeqCst));
        assert!(
            poll_runs(&state.proactive, 1).await,
            "ticker should run a due responsibility with no API call"
        );
        let snap = state.proactive.snapshot();
        assert_eq!(snap.cards.len(), 1);
        assert_eq!(snap.tokens_used_today, 15);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ticker_not_spawned_when_disabled_and_starts_on_enable() {
        use std::sync::atomic::Ordering;
        let (state, dir) = persistent_state(r#"{"cards":[]}"#, false);
        state
            .proactive
            .upsert_responsibility(None, "CI Watcher", "watch ci", true)
            .expect("upsert");
        ensure_proactive_ticker(&state);
        assert!(!state.proactive_ticker_started.load(Ordering::SeqCst));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(state.proactive.snapshot().runs.is_empty());

        // Enabling (what the config handler does) starts the ticker.
        state
            .proactive
            .update_config(Some(true), None, None, None)
            .expect("enable");
        ensure_proactive_ticker(&state);
        assert!(state.proactive_ticker_started.load(Ordering::SeqCst));
        assert!(
            poll_runs(&state.proactive, 1).await,
            "ticker should run after enable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// WEB-9: card approve is one-shot — a replayed approve is 409
    /// and must not spawn a second execution turn.
    #[tokio::test]
    async fn approve_replay_is_conflict_and_runs_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let runner: Arc<dyn TurnRunner> = Arc::new(FakeTurnRunner {
            text: "done text".to_owned(),
            fail: false,
            calls: Arc::clone(&calls),
        });
        let state = Arc::new(WebState::new(
            Arc::new(SessionStore::in_memory().expect("store")),
            runner,
            "fake",
            "fake-model",
            None,
            "/tmp",
        ));
        let card = state
            .proactive
            .push_action_card(
                None,
                "Task",
                "summary",
                ProactivePriority::Action,
                "do the thing",
                None,
            )
            .expect("push")
            .expect("card");
        let approve = || CardActionBody {
            action: "approve".to_owned(),
            snooze_minutes: None,
            ignore_pattern: None,
        };
        let Json(first) = card_action_handler(
            State(Arc::clone(&state)),
            AxPath(card.id.clone()),
            Json(approve()),
        )
        .await
        .expect("first approve");
        assert_eq!(first["card"]["status"], "executing");
        assert!(
            poll_card_status(&state.proactive, &card.id, "done").await,
            "card should reach done"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let replay = card_action_handler(
            State(Arc::clone(&state)),
            AxPath(card.id.clone()),
            Json(approve()),
        )
        .await;
        let (status, _body) = replay.expect_err("replayed approve must be refused");
        assert_eq!(status, StatusCode::CONFLICT);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "replayed approve must not execute twice"
        );
        assert!(
            poll_card_status(&state.proactive, &card.id, "done").await,
            "card must stay done after replay"
        );
    }
}
