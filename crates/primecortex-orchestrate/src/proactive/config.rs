//! Persisted proactive configuration/state container.

use super::run::ProactiveRunRecord;
use super::state::{
    ActionCard, IgnoredPatternRow, ProactiveGatewayTarget, StandingResponsibility,
    deserialize_ignored_patterns,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Default IANA zone when a state file carries none.
fn default_zone() -> String {
    "UTC".to_owned()
}

/// Persisted configuration and state for the opt-in proactive agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProactiveState {
    /// Strictly opt-in: `false` by default for zero solo overhead & zero background calls.
    #[serde(default)]
    pub enabled: bool,
    /// Check interval in seconds (default 900s = 15 minutes).
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    /// Hard daily token budget across all background research runs (default 50,000).
    #[serde(default = "default_daily_budget")]
    pub daily_token_budget: u64,
    /// Settled tokens today (reservations live in `tokens_reserved_today`).
    #[serde(default)]
    pub tokens_used_today: u64,
    /// Outstanding budget holds today (pre-run reservations not yet settled).
    #[serde(default)]
    pub tokens_reserved_today: u64,
    #[serde(default)]
    pub budget_day: String,
    /// IANA zone for responsibilities without their own zone.
    #[serde(default = "default_zone")]
    pub default_zone: String,
    /// Configured scan-tier model name; `None` = runner/provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_model: Option<String>,
    /// Configured deep-tier model name; `None` = runner/provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deep_model: Option<String>,
    #[serde(default)]
    pub responsibilities: Vec<StandingResponsibility>,
    #[serde(default)]
    pub cards: Vec<ActionCard>,
    #[serde(default, deserialize_with = "deserialize_ignored_patterns")]
    pub ignored_patterns: Vec<IgnoredPatternRow>,
    #[serde(default)]
    pub gateway_targets: Vec<ProactiveGatewayTarget>,
    /// Recent run records (oldest first, capped at 500 on write).
    #[serde(default)]
    pub runs: Vec<ProactiveRunRecord>,
}

fn default_interval_secs() -> u64 {
    900
}

fn default_daily_budget() -> u64 {
    50_000
}

impl Default for ProactiveState {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: default_interval_secs(),
            daily_token_budget: default_daily_budget(),
            tokens_used_today: 0,
            tokens_reserved_today: 0,
            budget_day: current_utc_day(),
            default_zone: default_zone(),
            scan_model: None,
            deep_model: None,
            responsibilities: Vec::new(),
            cards: Vec::new(),
            ignored_patterns: Vec::new(),
            gateway_targets: Vec::new(),
            runs: Vec::new(),
        }
    }
}

/// Current UTC day as `YYYY-MM-DD` (budget rollover key).
#[must_use]
pub fn current_utc_day() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Roll daily counters on `state` forward when `today` differs.
pub(crate) fn roll_budget_day(state: &mut ProactiveState, today: &str) {
    if state.budget_day != today {
        state.budget_day = today.to_owned();
        state.tokens_used_today = 0;
        state.tokens_reserved_today = 0;
    }
    for resp in &mut state.responsibilities {
        if resp.daily_tokens_day != today {
            resp.daily_tokens_day = today.to_owned();
            resp.daily_tokens_used = 0;
        }
    }
}

/// Compute a deterministic SHA-256 state hash for deduplicating Action-Cards.
#[must_use]
pub fn compute_state_hash(responsibility_id: Option<&str>, title: &str, summary: &str) -> String {
    let mut h = Sha256::new();
    h.update(responsibility_id.unwrap_or("global").as_bytes());
    h.update(b"\n");
    h.update(title.trim().to_ascii_lowercase().as_bytes());
    h.update(b"\n");
    h.update(summary.trim().to_ascii_lowercase().as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}
