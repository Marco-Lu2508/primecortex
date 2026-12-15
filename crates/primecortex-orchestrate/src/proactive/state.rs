//! Proactive state types (storage v2, additive over v1 `proactive.json`).
//!
//! All new fields carry `#[serde(default)]` so a v1 file loads
//! losslessly; the next persist writes only the v2 shape.

use serde::{Deserialize, Deserializer, Serialize};

use super::config::ProactiveState;

/// File name under `<data_dir>` for persisted proactive state (written with `0o600` on Unix).
pub const PROACTIVE_FILE_NAME: &str = "proactive.json";

/// Priority tier for a proactive Action-Card.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProactivePriority {
    Urgent,
    Action,
    Digest,
}

impl ProactivePriority {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Urgent => "urgent",
            Self::Action => "action",
            Self::Digest => "digest",
        }
    }

    #[must_use]
    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "urgent" | "high" | "critical" => Self::Urgent,
            "action" | "warn" | "medium" => Self::Action,
            _ => Self::Digest,
        }
    }
}

/// Lifecycle state of one proactive Action-Card.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ActionCardStatus {
    Pending,
    Approved,
    Snoozed,
    Ignored,
    Executing,
    Done,
    Failed,
    Expired,
}

/// One source citation attached to a card by the research loop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CardSource {
    pub kind: String,
    #[serde(rename = "ref")]
    pub r#ref: String,
    pub excerpt: String,
}

/// Max excerpt length kept on a card (chars, after redaction).
pub const MAX_EXCERPT_CHARS: usize = 500;

/// Redact credential-shaped substrings and truncate to
/// [`MAX_EXCERPT_CHARS`] chars (char-boundary safe).
#[must_use]
pub fn sanitize_excerpt(raw: &str) -> String {
    primecortex_core::redact_str(raw)
        .chars()
        .take(MAX_EXCERPT_CHARS)
        .collect()
}

/// How an ignore pattern matches a candidate card.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IgnoredPatternKind {
    #[default]
    Substring,
    TitlePrefix,
}

fn one_hit() -> u32 {
    1
}

/// One learned ignore preference (replaces bare v1 strings).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IgnoredPatternRow {
    pub pattern: String,
    #[serde(default)]
    pub kind: IgnoredPatternKind,
    #[serde(default)]
    pub created_unix: i64,
    #[serde(default = "one_hit")]
    pub hits: u32,
}

impl IgnoredPatternRow {
    /// Whether this pattern suppresses a card with the given title/summary.
    #[must_use]
    pub fn matches(&self, title: &str, summary: &str) -> bool {
        let pat = self.pattern.trim().to_ascii_lowercase();
        if pat.is_empty() {
            return false;
        }
        match self.kind {
            IgnoredPatternKind::Substring => {
                let combined = format!(
                    "{} {}",
                    title.to_ascii_lowercase(),
                    summary.to_ascii_lowercase()
                );
                combined.contains(&pat)
            }
            IgnoredPatternKind::TitlePrefix => title.to_ascii_lowercase().starts_with(&pat),
        }
    }
}

/// Deserialize `ignored_patterns` accepting both v1 bare strings
/// (merged as substring rows with `hits = 1`, `created_unix = 0`)
/// and v2 row objects.
pub(crate) fn deserialize_ignored_patterns<'de, D>(
    deserializer: D,
) -> Result<Vec<IgnoredPatternRow>, D::Error>
where
    D: Deserializer<'de>,
{
    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;
    let mut rows = Vec::new();
    for value in values {
        match value {
            serde_json::Value::String(s) => rows.push(IgnoredPatternRow {
                pattern: s,
                kind: IgnoredPatternKind::Substring,
                created_unix: 0,
                hits: 1,
            }),
            other => {
                if let Ok(row) = serde_json::from_value::<IgnoredPatternRow>(other) {
                    rows.push(row);
                }
            }
        }
    }
    Ok(rows)
}

/// One standing responsibility monitored periodically when proactive mode is opted in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StandingResponsibility {
    pub id: String,
    pub title: String,
    pub instructions: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub last_state_hash: Option<String>,
    #[serde(default)]
    pub last_checked_unix: Option<i64>,
    /// Optional cron expression (5/6-field) in [`Self::zone`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// IANA zone; empty means "use `ProactiveState::default_zone`".
    #[serde(default)]
    pub zone: String,
    /// Per-responsibility interval seconds; `0` = use the global interval.
    #[serde(default)]
    pub interval_secs: u64,
    /// `"scan"` (default) or `"deep"` research tier.
    #[serde(default = "default_tier")]
    pub tier: String,
    /// Optional per-responsibility daily token cap (incl. holds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_token_cap: Option<u64>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Quiet hours `(start_hour, end_hour)` local in the effective
    /// zone, half-open `[start, end)`; may wrap midnight. `None` = off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<(u8, u8)>,
    /// Set by auto-pause (`"no_accepts_30"`); manual re-enable clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
    /// Completed runs since the last accepted card (approve/open).
    #[serde(default)]
    pub consecutive_no_accept: u32,
    /// Settled + held tokens today for the daily cap (additive).
    #[serde(default)]
    pub daily_tokens_used: u64,
    /// UTC day (`YYYY-MM-DD`) `daily_tokens_used` belongs to (additive).
    #[serde(default)]
    pub daily_tokens_day: String,
}

fn default_true() -> bool {
    true
}

fn default_tier() -> String {
    "scan".to_owned()
}

impl StandingResponsibility {
    /// Effective IANA zone: own zone, else the state's default zone.
    #[must_use]
    pub fn effective_zone<'a>(&'a self, state: &'a ProactiveState) -> &'a str {
        if self.zone.trim().is_empty() {
            &state.default_zone
        } else {
            &self.zone
        }
    }

    /// Whether this responsibility runs the deep tier.
    #[must_use]
    pub fn is_deep(&self) -> bool {
        self.tier.trim().eq_ignore_ascii_case("deep")
    }
}

/// Optional outbound gateway webhook for delivering `urgent`/`action` cards (Nextcloud Talk, Slack, Discord).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProactiveGatewayTarget {
    pub name: String,
    /// `"nextcloud_talk"` | `"slack"` | `"discord"` | `"webhook"`
    pub kind: String,
    /// Target URL (supports `${ENV_VAR}` expansion at dispatch time; never stored as plaintext secret).
    pub url: String,
    /// Optional Bearer/Auth header template (e.g. `"Bearer ${TALK_BOT_TOKEN}"`).
    #[serde(default)]
    pub auth_header: Option<String>,
    /// Minimum priority (`"urgent"` or `"action"`, default `"action"`).
    #[serde(default = "default_min_priority")]
    pub min_priority: String,
}

fn default_min_priority() -> String {
    "action".to_owned()
}

/// One structured proactive Action-Card shown in the Web Inbox UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionCard {
    pub id: String,
    pub responsibility_id: Option<String>,
    pub title: String,
    pub summary: String,
    pub priority: ProactivePriority,
    /// Concrete prepared draft prompt executed when the user clicks "Freigeben & Ausführen" or "Im Chat öffnen".
    pub draft_action: String,
    pub state_hash: String,
    pub status: ActionCardStatus,
    #[serde(default)]
    pub snooze_until_unix: Option<i64>,
    pub created_at_unix: i64,
    #[serde(default)]
    pub sources: Vec<CardSource>,
    /// Research run that produced this card; `""` for v1/manual cards.
    #[serde(default)]
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_session_id: Option<String>,
    /// Terminal execution failure reason (reaper: `"interrupted"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_error: Option<String>,
}
