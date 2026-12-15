//! The read-only research loop (Phase A).
//!
//! Contract of [`run_responsibility_check`]:
//! - Inputs: store snapshot for the responsibility, a
//!   [`ProactiveRunner`], optional inbox, trigger kind.
//! - Skip paths first (paused, quiet hours, not due for
//!   ticker/cron triggers): a run record is written, 0 tokens held.
//! - Budget gate: reserve [`SCAN_RESERVE_TOKENS`] or
//!   [`DEEP_RESERVE_TOKENS`] against the global daily budget and
//!   the per-responsibility cap; denial ⇒ `SkippedBudget`, 0 spent.
//! - Phase A: fresh turn with the read-only registry and the fence
//!   system prompt, bounded by [`CHECK_TIMEOUT_ENV`] (default
//!   [`DEFAULT_CHECK_TIMEOUT_SECS`] s). Output parsed as strict
//!   JSON cards only; a timeout is an `Error` record reconciled
//!   as unreported (the reservation stands).
//! - Reconcile: when the runner reports usage, the hold is released
//!   and `record_token_usage(actual)` debits it (F4); otherwise the
//!   reservation stands as spent and `tokens_actual` stays `None`.
//! - Every path writes a [`ProactiveRunRecord`] (capped at 500).
//!   Completed checks (cards/none/error) stamp `last_checked_unix`.

use super::config::{ProactiveState, current_utc_day, roll_budget_day};
use super::gateway::deliver_card_to_gateways;
use super::guard::build_proactive_readonly_registry;
use super::run::{ProactiveRunOutcome, ProactiveRunRecord, ProactiveRunTrigger};
use super::state::{CardSource, ProactivePriority, StandingResponsibility};
use super::store::ProactiveStore;
use super::triggers::{in_quiet_hours, responsibility_due};
use crate::inbox::InboxStore;
use primecortex_tools::{ToolRegistry, builtin_registry};
use primecortex_types::{PrimeCortexError, Result};
use serde::Deserialize;
use std::future::Future;
use std::pin::Pin;
use uuid::Uuid;

/// Tokens held for one scan-tier research run.
pub const SCAN_RESERVE_TOKENS: u64 = 4_000;
/// Tokens held for one deep-tier research run.
pub const DEEP_RESERVE_TOKENS: u64 = 16_000;
/// Consecutive completed runs without an accepted card before auto-pause.
pub const AUTO_PAUSE_NO_ACCEPT_RUNS: u32 = 30;
/// `paused_reason` written by the auto-pause.
pub const AUTO_PAUSE_REASON: &str = "no_accepts_30";
/// Env var overriding the per-check Phase-A timeout (seconds).
pub const CHECK_TIMEOUT_ENV: &str = "PRIMECORTEX_PROACTIVE_CHECK_TIMEOUT_SECS";
/// Default per-check Phase-A timeout (seconds).
pub const DEFAULT_CHECK_TIMEOUT_SECS: u64 = 600;

/// Parse a check-timeout value; missing/invalid/`0` ⇒ default.
#[must_use]
pub fn parse_check_timeout_secs(raw: Option<&str>) -> std::time::Duration {
    let secs = raw
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_CHECK_TIMEOUT_SECS);
    std::time::Duration::from_secs(secs)
}

/// Effective per-check timeout from [`CHECK_TIMEOUT_ENV`].
#[must_use]
pub fn check_timeout() -> std::time::Duration {
    parse_check_timeout_secs(std::env::var(CHECK_TIMEOUT_ENV).ok().as_deref())
}

/// One Phase-A turn request handed to a [`ProactiveRunner`].
pub struct ProactiveRunRequest {
    /// Fence system prompt (instructions + fixed fence text).
    pub system_prompt: String,
    /// User turn text for this responsibility.
    pub user_prompt: String,
    /// Mechanically read-only tool registry for this turn.
    pub tools: ToolRegistry,
    /// Resolved tier model name (`None` = runner/provider default).
    pub model: Option<String>,
    /// Token hold for this run (also the per-turn budget cap hint).
    pub max_tokens: u64,
}

/// Result of one Phase-A turn.
pub struct ProactiveRunnerOutcome {
    /// Full assistant text (strict JSON cards expected).
    pub text: String,
    /// Provider-reported tokens, when the runner knows them.
    pub tokens_actual: Option<u64>,
    /// Model actually used by the runner.
    pub model_used: String,
}

/// Phase-A turn seam. Production wraps the web `TurnRunner` with a
/// restricted registry; tests use a fake. Implementations must run
/// the turn with `request.tools`, never a broader registry.
pub trait ProactiveRunner: Send + Sync {
    fn run_proactive_turn<'a>(
        &'a self,
        request: ProactiveRunRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProactiveRunnerOutcome>> + Send + 'a>>;
}

#[derive(Debug, Deserialize)]
struct RawCardsPayload {
    cards: Vec<RawCard>,
}

#[derive(Debug, Deserialize)]
struct RawCard {
    title: String,
    summary: String,
    #[serde(default = "default_action_priority")]
    priority: String,
    #[serde(default)]
    draft_action: String,
    #[serde(default)]
    sources: Vec<RawSource>,
}

fn default_action_priority() -> String {
    "action".to_owned()
}

#[derive(Debug, Deserialize)]
struct RawSource {
    #[serde(default)]
    kind: String,
    #[serde(rename = "ref", default)]
    r#ref: String,
    #[serde(default)]
    excerpt: String,
}

impl ProactiveStore {
    /// Hold `reserve` tokens against global + per-responsibility budgets.
    /// Returns `false` (holding nothing) when either budget is insufficient.
    pub(crate) fn try_reserve_tokens(&self, responsibility_id: &str, reserve: u64) -> Result<bool> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let today = current_utc_day();
        roll_budget_day(&mut g, &today);
        let available = g
            .daily_token_budget
            .saturating_sub(g.tokens_used_today)
            .saturating_sub(g.tokens_reserved_today);
        if available < reserve {
            return Ok(false);
        }
        let Some(resp) = g
            .responsibilities
            .iter_mut()
            .find(|r| r.id == responsibility_id)
        else {
            return Ok(false);
        };
        if let Some(cap) = resp.daily_token_cap
            && resp.daily_tokens_used.saturating_add(reserve) > cap
        {
            return Ok(false);
        }
        resp.daily_tokens_used = resp.daily_tokens_used.saturating_add(reserve);
        g.tokens_reserved_today = g.tokens_reserved_today.saturating_add(reserve);
        self.persist_locked(&g)?;
        Ok(true)
    }

    /// Settle a previous hold. With `actual`, only the hold is
    /// released here (the caller debits `record_token_usage(actual)`);
    /// the per-responsibility counter is adjusted to `actual`. With
    /// `None`, the reservation converts to spent globally.
    pub(crate) fn settle_reservation(
        &self,
        responsibility_id: &str,
        reserve: u64,
        actual: Option<u64>,
    ) -> Result<()> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let today = current_utc_day();
        roll_budget_day(&mut g, &today);
        g.tokens_reserved_today = g.tokens_reserved_today.saturating_sub(reserve);
        if let Some(resp) = g
            .responsibilities
            .iter_mut()
            .find(|r| r.id == responsibility_id)
        {
            match actual {
                Some(a) => {
                    resp.daily_tokens_used = resp
                        .daily_tokens_used
                        .saturating_sub(reserve)
                        .saturating_add(a);
                }
                None => {
                    // Hold stands as spent in the per-responsibility counter.
                }
            }
        }
        if actual.is_none() {
            g.tokens_used_today = g.tokens_used_today.saturating_add(reserve);
        }
        self.persist_locked(&g)
    }

    /// Append a run record, dropping the oldest beyond the 500 cap.
    pub(crate) fn record_run(&self, record: ProactiveRunRecord) -> Result<()> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.runs.push(record);
        if g.runs.len() > 500 {
            let excess = g.runs.len() - 500;
            g.runs.drain(..excess);
        }
        self.persist_locked(&g)
    }

    /// Stamp `last_checked_unix` (and hash when given) after a completed check.
    pub(crate) fn touch_checked(
        &self,
        responsibility_id: &str,
        hash: Option<&str>,
        now_unix: i64,
    ) -> Result<()> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(resp) = g
            .responsibilities
            .iter_mut()
            .find(|r| r.id == responsibility_id)
        {
            resp.last_checked_unix = Some(now_unix);
            if let Some(h) = hash {
                resp.last_state_hash = Some(h.to_owned());
            }
        }
        self.persist_locked(&g)
    }

    /// Count one completed run without acceptance; auto-pauses at
    /// [`AUTO_PAUSE_NO_ACCEPT_RUNS`] with one inbox notice.
    /// Returns `true` when this call paused the responsibility.
    pub(crate) fn bump_no_accept(
        &self,
        responsibility_id: &str,
        inbox: Option<&InboxStore>,
    ) -> Result<bool> {
        let paused_now = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(resp) = g
                .responsibilities
                .iter_mut()
                .find(|r| r.id == responsibility_id)
            else {
                return Ok(false);
            };
            resp.consecutive_no_accept = resp.consecutive_no_accept.saturating_add(1);
            let mut paused = false;
            if resp.consecutive_no_accept >= AUTO_PAUSE_NO_ACCEPT_RUNS
                && resp.paused_reason.as_deref() != Some(AUTO_PAUSE_REASON)
            {
                resp.enabled = false;
                resp.paused_reason = Some(AUTO_PAUSE_REASON.to_owned());
                paused = true;
            }
            self.persist_locked(&g)?;
            paused
        };
        if paused_now && let Some(inb) = inbox {
            let _ = inb.push(
                "Proactive responsibility auto-paused",
                "30 consecutive research runs produced no accepted card. \
                 Re-enable the responsibility to resume proactive checks.",
                "warn",
                "proactive",
                None,
                None,
            );
        }
        Ok(paused_now)
    }
}

fn fence_system_prompt(state: &ProactiveState, resp: &StandingResponsibility) -> String {
    let mut prompt = resp.instructions.clone();
    prompt.push_str(
        "\n\nRead and note only; you cannot send, edit, run, or browse-control. \
         Output findings as JSON {\"cards\":[{\"title\":...,\"summary\":...,\
         \"priority\":...,\"draft_action\":...,\"sources\":[{\"kind\":...,\
         \"ref\":...,\"excerpt\":...}]}]}.",
    );
    if !state.ignored_patterns.is_empty() {
        let pats: Vec<String> = state
            .ignored_patterns
            .iter()
            .map(|row| row.pattern.clone())
            .collect();
        prompt.push_str(&format!(
            "\n\nThe user permanently muted these topics; do not report findings matching them: {}",
            pats.join(", ")
        ));
    }
    prompt
}

fn base_record(
    run_id: &str,
    resp: &StandingResponsibility,
    trigger: ProactiveRunTrigger,
    started_unix: i64,
) -> ProactiveRunRecord {
    ProactiveRunRecord {
        run_id: run_id.to_owned(),
        responsibility_id: resp.id.clone(),
        trigger,
        outcome: ProactiveRunOutcome::None,
        tokens_reserved: 0,
        tokens_actual: None,
        model: String::new(),
        started_unix,
        finished_unix: started_unix,
        cards_created: 0,
    }
}

/// Run one read-only research check for a responsibility, bounded
/// by [`check_timeout`].
///
/// Returns the persisted run record for every outcome except an
/// unknown responsibility id (error, no record). Runner,
/// malformed-output and timeout failures become `Error` records
/// (no retry).
pub async fn run_responsibility_check(
    store: &ProactiveStore,
    responsibility_id: &str,
    runner: &dyn ProactiveRunner,
    inbox: Option<&InboxStore>,
    trigger: ProactiveRunTrigger,
) -> Result<ProactiveRunRecord> {
    run_responsibility_check_timed(
        store,
        responsibility_id,
        runner,
        inbox,
        trigger,
        check_timeout(),
    )
    .await
}

/// [`run_responsibility_check`] with an explicit Phase-A timeout.
pub(crate) async fn run_responsibility_check_timed(
    store: &ProactiveStore,
    responsibility_id: &str,
    runner: &dyn ProactiveRunner,
    inbox: Option<&InboxStore>,
    trigger: ProactiveRunTrigger,
    timeout: std::time::Duration,
) -> Result<ProactiveRunRecord> {
    let started_unix = chrono::Utc::now().timestamp();
    let run_id = Uuid::new_v4().to_string();

    let snap = store.snapshot();
    let Some(resp) = snap
        .responsibilities
        .iter()
        .find(|r| r.id == responsibility_id)
        .cloned()
    else {
        return Err(PrimeCortexError::InvalidInput(format!(
            "unknown proactive responsibility: {responsibility_id}"
        )));
    };

    // (a) Skip paths first: paused / quiet / not due (ticker+cron
    // triggers only; manual and event checks are due by definition).
    let skip_outcome = if !resp.enabled || resp.paused_reason.is_some() {
        Some(ProactiveRunOutcome::SkippedPaused)
    } else if in_quiet_hours(&snap, &resp, started_unix) {
        Some(ProactiveRunOutcome::SkippedQuiet)
    } else if matches!(
        trigger,
        ProactiveRunTrigger::Ticker | ProactiveRunTrigger::Cron
    ) && !responsibility_due(&snap, &resp, started_unix)
    {
        // No dedicated outcome variant in v2; a not-due check ran nothing.
        Some(ProactiveRunOutcome::None)
    } else {
        None
    };
    if let Some(outcome) = skip_outcome {
        let mut record = base_record(&run_id, &resp, trigger, started_unix);
        record.outcome = outcome;
        record.finished_unix = chrono::Utc::now().timestamp();
        store.record_run(record.clone())?;
        return Ok(record);
    }

    // (b) Budget gate: hold the tier reserve before any model call.
    let reserve = if resp.is_deep() {
        DEEP_RESERVE_TOKENS
    } else {
        SCAN_RESERVE_TOKENS
    };
    if !store.try_reserve_tokens(responsibility_id, reserve)? {
        let mut record = base_record(&run_id, &resp, trigger, started_unix);
        record.outcome = ProactiveRunOutcome::SkippedBudget;
        record.finished_unix = chrono::Utc::now().timestamp();
        store.record_run(record.clone())?;
        return Ok(record);
    }

    // (c) Phase A: fresh session, read-only registry, fence prompt.
    let model = if resp.is_deep() {
        snap.deep_model.clone()
    } else {
        snap.scan_model.clone()
    };
    let request = ProactiveRunRequest {
        system_prompt: fence_system_prompt(&snap, &resp),
        user_prompt: format!(
            "Standing responsibility: {}\nResearch this responsibility now and \
             return only the JSON object described in the system prompt.",
            resp.title
        ),
        tools: build_proactive_readonly_registry(&builtin_registry()),
        model,
        max_tokens: reserve,
    };
    let turn = match tokio::time::timeout(timeout, runner.run_proactive_turn(request)).await {
        Ok(result) => result,
        Err(_) => Err(PrimeCortexError::Storage(format!(
            "proactive check timed out after {}s",
            timeout.as_secs()
        ))),
    };

    let mut record = base_record(&run_id, &resp, trigger, started_unix);
    record.tokens_reserved = reserve;

    let outcome = match turn {
        Err(_) => {
            store.settle_reservation(responsibility_id, reserve, None)?;
            record.outcome = ProactiveRunOutcome::Error;
            record
        }
        Ok(turn_out) => {
            record.model = turn_out.model_used.clone();
            record.tokens_actual = turn_out.tokens_actual;
            // (f) Reconcile before parsing: usage debited either way.
            match turn_out.tokens_actual {
                Some(actual) => {
                    store.settle_reservation(responsibility_id, reserve, Some(actual))?;
                    store.record_token_usage(actual)?;
                }
                None => {
                    store.settle_reservation(responsibility_id, reserve, None)?;
                }
            }
            // (d) Strict JSON only; malformed = error record, no retry.
            match serde_json::from_str::<RawCardsPayload>(&turn_out.text) {
                Err(_) => {
                    record.outcome = ProactiveRunOutcome::Error;
                    record
                }
                Ok(payload) => {
                    // (e) Dedup + ignore suppression inside push, inbox
                    // push there too; gateway only for priority >= action.
                    let mut created_cards = Vec::new();
                    for raw in &payload.cards {
                        let sources: Vec<CardSource> = raw
                            .sources
                            .iter()
                            .map(|s| CardSource {
                                kind: s.kind.clone(),
                                r#ref: s.r#ref.clone(),
                                excerpt: s.excerpt.clone(),
                            })
                            .collect();
                        if let Ok(Some(card)) = store.push_action_card_with_sources(
                            Some(responsibility_id),
                            raw.title.clone(),
                            raw.summary.clone(),
                            ProactivePriority::from_str_lossy(&raw.priority),
                            raw.draft_action.clone(),
                            sources,
                            &run_id,
                            inbox,
                        ) {
                            created_cards.push(card);
                        }
                    }
                    for card in &created_cards {
                        if matches!(
                            card.priority,
                            ProactivePriority::Urgent | ProactivePriority::Action
                        ) && !snap.gateway_targets.is_empty()
                        {
                            let _ = deliver_card_to_gateways(&snap.gateway_targets, card).await;
                        }
                    }
                    record.cards_created = created_cards.len();
                    record.outcome = if created_cards.is_empty() {
                        ProactiveRunOutcome::None
                    } else {
                        ProactiveRunOutcome::Cards
                    };
                    record
                }
            }
        }
    };

    let finished_unix = chrono::Utc::now().timestamp();
    let mut final_record = outcome;
    final_record.finished_unix = finished_unix;
    // Completed checks stamp last_checked (hash already maintained
    // per pushed card); Cards/None runs count toward auto-pause.
    store.touch_checked(responsibility_id, None, finished_unix)?;
    if matches!(
        final_record.outcome,
        ProactiveRunOutcome::Cards | ProactiveRunOutcome::None
    ) {
        store.bump_no_accept(responsibility_id, inbox)?;
    }
    store.record_run(final_record.clone())?;
    Ok(final_record)
}
