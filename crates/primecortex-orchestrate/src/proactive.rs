//! Proactive Always-On Agent ("OpenAI Dots"-style, strictly opt-in — default OFF = 0 solo cost).
//!
//! Architecture:
//! - Users define **Standing Responsibilities** (tasks, deadlines, CI/repo health, connected
//!   plugins/MCPs, Team-Vault updates).
//! - Background research loop is strictly gated by [`is_proactive_read_only_tool`] &
//!   [`build_proactive_readonly_registry`]: it can NEVER mutate files, run shell commands,
//!   send external messages, or drive the browser.
//! - Findings become deduplicated **Action-Cards** (`urgent` | `action` | `digest`) using
//!   state-hash deduplication + persistent user ignore-preferences, with 1-click actions:
//!   Approve & Execute, Open in Chat, Snooze, or Ignore Permanently.

use crate::inbox::InboxStore;
use primecortex_tools::{Tool, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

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
}

fn default_true() -> bool {
    true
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
    #[serde(default)]
    pub tokens_used_today: u64,
    #[serde(default)]
    pub budget_day: String,
    #[serde(default)]
    pub responsibilities: Vec<StandingResponsibility>,
    #[serde(default)]
    pub cards: Vec<ActionCard>,
    #[serde(default)]
    pub ignored_patterns: Vec<String>,
    #[serde(default)]
    pub gateway_targets: Vec<ProactiveGatewayTarget>,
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
            budget_day: current_utc_day(),
            responsibilities: Vec::new(),
            cards: Vec::new(),
            ignored_patterns: Vec::new(),
            gateway_targets: Vec::new(),
        }
    }
}

fn current_utc_day() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Strict fail-closed Read-Only Guard for the background Proactive Research Loop.
///
/// Guarantees background research can NEVER send messages, modify files/repos,
/// run shell/code execution, generate paid media, or drive the live browser.
#[must_use]
pub fn is_proactive_read_only_tool(def: &ToolDefinition) -> bool {
    if def.mutates || def.requires_approval {
        return false;
    }
    let name = def.name.trim().to_ascii_lowercase();
    const BLOCKED_PREFIXES: &[&str] = &[
        "browser.",
        "computer.",
        "shell.",
        "code.",
        "programmatic",
        "video.",
        "image.generate",
        "image.edit",
        "music.",
        "voice.speak",
        "live.",
    ];
    if BLOCKED_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return false;
    }
    const BLOCKED_VERBS: &[&str] = &[
        ".write", ".edit", ".delete", ".remove", ".create", ".update", ".send", ".post", ".push",
        ".publish", ".share", ".exec", ".run", ".kill", ".open", ".close", ".commit", ".merge",
        ".trigger", ".deploy", ".forget", ".add",
    ];
    !BLOCKED_VERBS.iter().any(|v| name.ends_with(v))
}

/// Filter `base` into a strictly read-only [`ToolRegistry`] safe for background proactive runs.
#[must_use]
pub fn build_proactive_readonly_registry(base: &ToolRegistry) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    for def in base.all_catalog_definitions() {
        if is_proactive_read_only_tool(&def)
            && let Some(tool) = base.get(&def.name)
        {
            out.register(Arc::clone(&tool));
        }
    }
    out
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

/// Atomic file write with `0o600` permissions on Unix.
fn write_file_atomic_0600(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            PrimeCortexError::Storage(format!("proactive mkdir {}: {e}", parent.display()))
        })?;
    }
    let tmp = path.with_extension(format!("tmp.{}", Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| PrimeCortexError::Storage(format!("proactive write tmp: {e}")))?;
        f.write_all(content.as_bytes())
            .map_err(|e| PrimeCortexError::Storage(format!("proactive write bytes: {e}")))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, content)
            .map_err(|e| PrimeCortexError::Storage(format!("proactive write tmp: {e}")))?;
    }
    std::fs::rename(&tmp, path)
        .map_err(|e| PrimeCortexError::Storage(format!("proactive rename: {e}")))?;
    Ok(())
}

/// Thread-safe persistent store for Standing Responsibilities, Action-Cards, and daily budgets.
#[derive(Clone)]
pub struct ProactiveStore {
    path: PathBuf,
    state: Arc<Mutex<ProactiveState>>,
}

impl ProactiveStore {
    /// Open or create `<data_dir>/proactive.json` (defaults to `enabled: false`).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let path = data_dir.as_ref().join(PROACTIVE_FILE_NAME);
        let state: ProactiveState = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Ok(Self {
            path,
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// In-memory store for tests / stateless runs.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            state: Arc::new(Mutex::new(ProactiveState::default())),
        }
    }

    fn persist_locked(&self, st: &ProactiveState) -> Result<()> {
        if self.path.as_os_str().is_empty() {
            return Ok(());
        }
        let json = serde_json::to_string_pretty(st)
            .map_err(|e| PrimeCortexError::Storage(format!("proactive serialize: {e}")))?;
        write_file_atomic_0600(&self.path, &json)
    }

    /// Snapshot the full proactive state (auto-rolling the daily budget if date changed).
    #[must_use]
    pub fn snapshot(&self) -> ProactiveState {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let today = current_utc_day();
        if g.budget_day != today {
            g.budget_day = today;
            g.tokens_used_today = 0;
        }
        g.clone()
    }

    /// Update opt-in config knobs (`enabled`, `interval_secs`, `daily_token_budget`, `gateway_targets`).
    pub fn update_config(
        &self,
        enabled: Option<bool>,
        interval_secs: Option<u64>,
        daily_token_budget: Option<u64>,
        gateway_targets: Option<Vec<ProactiveGatewayTarget>>,
    ) -> Result<ProactiveState> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(en) = enabled {
            g.enabled = en;
        }
        if let Some(iv) = interval_secs {
            g.interval_secs = iv.clamp(60, 86_400);
        }
        if let Some(b) = daily_token_budget {
            g.daily_token_budget = b.clamp(1_000, 5_000_000);
        }
        if let Some(gt) = gateway_targets {
            g.gateway_targets = gt;
        }
        self.persist_locked(&g)?;
        Ok(g.clone())
    }

    /// Add or update a Standing Responsibility.
    pub fn upsert_responsibility(
        &self,
        id: Option<String>,
        title: impl Into<String>,
        instructions: impl Into<String>,
        enabled: bool,
    ) -> Result<StandingResponsibility> {
        let title = title.into().trim().to_owned();
        let instructions = instructions.into().trim().to_owned();
        if title.is_empty() || instructions.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "standing responsibility requires title and instructions".into(),
            ));
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let rec = if let Some(ref rid) = id
            && let Some(existing) = g.responsibilities.iter_mut().find(|r| r.id == *rid)
        {
            existing.title = title;
            existing.instructions = instructions;
            existing.enabled = enabled;
            existing.clone()
        } else {
            let r = StandingResponsibility {
                id: id.unwrap_or_else(|| Uuid::new_v4().to_string()),
                title,
                instructions,
                enabled,
                last_state_hash: None,
                last_checked_unix: None,
            };
            g.responsibilities.push(r.clone());
            r
        };
        self.persist_locked(&g)?;
        Ok(rec)
    }

    /// Delete a Standing Responsibility by ID.
    pub fn remove_responsibility(&self, id: &str) -> Result<bool> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let before = g.responsibilities.len();
        g.responsibilities.retain(|r| r.id != id);
        let removed = g.responsibilities.len() < before;
        if removed {
            self.persist_locked(&g)?;
        }
        Ok(removed)
    }

    /// Check whether remaining daily token budget permits another background research tick.
    #[must_use]
    pub fn has_budget(&self) -> bool {
        let st = self.snapshot();
        st.tokens_used_today < st.daily_token_budget
    }

    /// Charge tokens consumed by one proactive research tick against the daily budget.
    pub fn record_token_usage(&self, tokens: u64) -> Result<u64> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let today = current_utc_day();
        if g.budget_day != today {
            g.budget_day = today;
            g.tokens_used_today = 0;
        }
        g.tokens_used_today = g.tokens_used_today.saturating_add(tokens);
        self.persist_locked(&g)?;
        Ok(g.tokens_used_today)
    }

    /// Submit a candidate finding as a deduplicated Action-Card.
    ///
    /// Returns `Ok(None)` (no spam!) when:
    /// - the state hash matches the responsibility's `last_state_hash` or an existing card's `state_hash`, OR
    /// - title/summary matches any user `ignored_patterns`.
    pub fn push_action_card(
        &self,
        responsibility_id: Option<&str>,
        title: impl Into<String>,
        summary: impl Into<String>,
        priority: ProactivePriority,
        draft_action: impl Into<String>,
        inbox: Option<&InboxStore>,
    ) -> Result<Option<ActionCard>> {
        let title = title.into().trim().to_owned();
        let summary = summary.into().trim().to_owned();
        let draft_action = draft_action.into().trim().to_owned();
        if title.is_empty() || summary.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "action card requires title and summary".into(),
            ));
        }
        let state_hash = compute_state_hash(responsibility_id, &title, &summary);
        let now = chrono::Utc::now().timestamp();

        let card = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // 1. Respect learned permanent user ignore preferences
            let combined_low = format!(
                "{} {}",
                title.to_ascii_lowercase(),
                summary.to_ascii_lowercase()
            );
            if g.ignored_patterns.iter().any(|p| {
                !p.trim().is_empty() && combined_low.contains(&p.trim().to_ascii_lowercase())
            }) {
                return Ok(None);
            }
            // 2. State-hash deduplication against responsibility & existing cards
            if let Some(rid) = responsibility_id
                && let Some(resp) = g.responsibilities.iter_mut().find(|r| r.id == rid)
            {
                resp.last_checked_unix = Some(now);
                if resp.last_state_hash.as_deref() == Some(state_hash.as_str()) {
                    self.persist_locked(&g)?;
                    return Ok(None);
                }
                resp.last_state_hash = Some(state_hash.clone());
            }
            let seen_hashes: HashSet<&str> =
                g.cards.iter().map(|c| c.state_hash.as_str()).collect();
            if seen_hashes.contains(state_hash.as_str()) {
                return Ok(None);
            }
            let card = ActionCard {
                id: Uuid::new_v4().to_string(),
                responsibility_id: responsibility_id.map(ToOwned::to_owned),
                title: title.clone(),
                summary: summary.clone(),
                priority,
                draft_action: if draft_action.is_empty() {
                    format!("Bearbeite: {title} — {summary}")
                } else {
                    draft_action
                },
                state_hash,
                status: ActionCardStatus::Pending,
                snooze_until_unix: None,
                created_at_unix: now,
            };
            g.cards.insert(0, card.clone());
            if g.cards.len() > 200 {
                g.cards.truncate(200);
            }
            self.persist_locked(&g)?;
            card
        };

        if let Some(inb) = inbox {
            let inb_prio = match priority {
                ProactivePriority::Urgent => "urgent",
                ProactivePriority::Action => "warn",
                ProactivePriority::Digest => "info",
            };
            let _ = inb.push(
                &card.title,
                &card.summary,
                inb_prio,
                "proactive",
                Some(card.draft_action.clone()),
                None,
            );
        }

        Ok(Some(card))
    }

    /// List visible active Action-Cards (excludes ignored cards and currently snoozed cards).
    #[must_use]
    pub fn list_active_cards(&self) -> Vec<ActionCard> {
        let now = chrono::Utc::now().timestamp();
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.cards
            .iter()
            .filter(|c| match c.status {
                ActionCardStatus::Pending => true,
                ActionCardStatus::Snoozed => c.snooze_until_unix.is_none_or(|ts| ts <= now),
                ActionCardStatus::Approved | ActionCardStatus::Ignored => false,
            })
            .cloned()
            .collect()
    }

    /// Apply a 1-click user action (`approve` | `snooze` | `ignore`) to a card.
    pub fn apply_card_action(
        &self,
        card_id: &str,
        action: &str,
        snooze_minutes: Option<i64>,
        ignore_pattern: Option<&str>,
    ) -> Result<Option<ActionCard>> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(idx) = g.cards.iter().position(|c| c.id == card_id) else {
            return Ok(None);
        };
        let now = chrono::Utc::now().timestamp();
        match action.trim().to_ascii_lowercase().as_str() {
            "approve" | "execute" => {
                g.cards[idx].status = ActionCardStatus::Approved;
            }
            "snooze" | "later" => {
                let mins = snooze_minutes.unwrap_or(60).clamp(5, 10_080);
                g.cards[idx].status = ActionCardStatus::Snoozed;
                g.cards[idx].snooze_until_unix = Some(now + mins * 60);
            }
            "ignore" | "mute" => {
                g.cards[idx].status = ActionCardStatus::Ignored;
                let pat = ignore_pattern
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| g.cards[idx].title.clone());
                if !g
                    .ignored_patterns
                    .iter()
                    .any(|p| p.eq_ignore_ascii_case(&pat))
                {
                    g.ignored_patterns.push(pat);
                }
            }
            other => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "unknown proactive card action: {other:?}"
                )));
            }
        }
        let updated = g.cards[idx].clone();
        self.persist_locked(&g)?;
        Ok(Some(updated))
    }
}

/// Optional outbound delivery of an `Urgent` / `Action` card to configured gateways
/// (Nextcloud Talk, Slack, Discord, generic webhook). Expands `${ENV_VAR}` at send time.
pub async fn deliver_card_to_gateways(
    targets: &[ProactiveGatewayTarget],
    card: &ActionCard,
) -> Vec<(String, std::result::Result<(), String>)> {
    let mut results = Vec::new();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    for tgt in targets {
        let min_p = ProactivePriority::from_str_lossy(&tgt.min_priority);
        let should_send = matches!(
            (min_p, card.priority),
            (ProactivePriority::Urgent, ProactivePriority::Urgent)
                | (
                    ProactivePriority::Action,
                    ProactivePriority::Urgent | ProactivePriority::Action
                )
                | (ProactivePriority::Digest, _)
        );
        if !should_send {
            continue;
        }
        let url = primecortex_provider::expand_env_templates_lossy(&tgt.url);
        let text = format!(
            "[{}] {}\n{}\nEntwurf: {}",
            card.priority.as_str().to_uppercase(),
            card.title,
            card.summary,
            card.draft_action
        );
        let payload = match tgt.kind.to_ascii_lowercase().as_str() {
            "discord" => serde_json::json!({ "content": text }),
            "slack" => serde_json::json!({ "text": text }),
            "nextcloud_talk" => serde_json::json!({ "message": text }),
            _ => serde_json::json!({
                "id": card.id,
                "priority": card.priority.as_str(),
                "title": card.title,
                "summary": card.summary,
                "draft_action": card.draft_action,
            }),
        };
        let mut req = client.post(url.trim()).json(&payload);
        if let Some(ref auth) = tgt.auth_header {
            let expanded = primecortex_provider::expand_env_templates_lossy(auth);
            if !expanded.trim().is_empty() {
                req = req.header("Authorization", expanded.trim());
            }
        }
        let res = match req.send().await {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => Err(format!("HTTP {}", r.status().as_u16())),
            Err(e) => Err(e.to_string()),
        };
        results.push((tgt.name.clone(), res));
    }
    results
}

#[allow(dead_code)]
fn _ensure_tool_trait(_: &dyn Tool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_tools::builtin_registry;

    #[test]
    fn proactive_defaults_to_disabled_zero_solo_cost() {
        let store = ProactiveStore::in_memory();
        let snap = store.snapshot();
        assert!(!snap.enabled);
        assert!(snap.responsibilities.is_empty());
        assert!(snap.cards.is_empty());
    }

    #[test]
    fn proactive_read_only_guard_blocks_all_mutating_shell_browser_and_send_tools() {
        let full = builtin_registry();
        let ro = build_proactive_readonly_registry(&full);
        let ro_names: HashSet<String> = ro
            .all_catalog_definitions()
            .into_iter()
            .map(|d| d.name)
            .collect();

        // Allowed read-only tools stay available
        assert!(ro_names.contains("fs.read"));
        assert!(ro_names.contains("fs.ls"));
        assert!(ro_names.contains("fs.grep"));
        assert!(ro_names.contains("git.status"));

        // Mutating, shell, browser, media, and external-send tools are strictly excluded
        for forbidden in [
            "fs.write",
            "fs.edit",
            "shell.run",
            "shell.open",
            "browser.cua",
            "browser.open",
            "browser.fetch",
            "video.generate",
            "image.generate",
            "music.generate",
            "voice.speak",
        ] {
            assert!(
                !ro_names.contains(forbidden),
                "proactive read-only guard must block {forbidden}"
            );
        }

        // Also test synthetic external message-sending tool even if marked mutates=false
        let send_def = ToolDefinition {
            name: "slack.send".into(),
            description: "Send Slack message".into(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: false,
        };
        assert!(!is_proactive_read_only_tool(&send_def));
    }

    #[test]
    fn proactive_state_hash_deduplication_ignore_preferences_and_daily_budget() {
        let tmp = std::env::temp_dir().join(format!("pc-proactive-{}", Uuid::new_v4()));
        let store = ProactiveStore::open(&tmp).expect("open");
        let inbox = InboxStore::in_memory();

        let r = store
            .upsert_responsibility(None, "CI Watcher", "Check failed GitHub Actions", true)
            .expect("upsert");

        // 1. First finding creates an Action-Card + Inbox notification
        let c1 = store
            .push_action_card(
                Some(&r.id),
                "CI failed on main",
                "clippy lint failed in provider crate",
                ProactivePriority::Urgent,
                "Fix the clippy warning in provider crate",
                Some(&inbox),
            )
            .expect("push")
            .expect("first card created");
        assert_eq!(inbox.list(false).len(), 1);

        // 2. Identical state hash is deduplicated (no spam!)
        let dup = store
            .push_action_card(
                Some(&r.id),
                "CI failed on main",
                "clippy lint failed in provider crate",
                ProactivePriority::Urgent,
                "Fix the clippy warning",
                Some(&inbox),
            )
            .expect("push dup");
        assert!(dup.is_none());
        assert_eq!(inbox.list(false).len(), 1);

        // 3. Snooze hides the card from active list
        store
            .apply_card_action(&c1.id, "snooze", Some(120), None)
            .expect("snooze");
        assert!(store.list_active_cards().is_empty());

        // 4. Ignore permanently blocks future matching cards
        let c2 = store
            .push_action_card(
                Some(&r.id),
                "Dependabot bump available",
                "minor patch version available",
                ProactivePriority::Digest,
                "Review bump",
                None,
            )
            .expect("push c2")
            .expect("c2 created");
        store
            .apply_card_action(&c2.id, "ignore", None, Some("dependabot"))
            .expect("ignore");
        let c3 = store
            .push_action_card(
                Some(&r.id),
                "Dependabot bump available (v2)",
                "another minor patch",
                ProactivePriority::Digest,
                "Review bump",
                None,
            )
            .expect("push c3");
        assert!(c3.is_none());

        // 5. Daily token budget enforcement
        store
            .update_config(Some(true), None, Some(1_000), None)
            .expect("cfg");
        assert!(store.has_budget());
        store.record_token_usage(1_000).expect("usage");
        assert!(!store.has_budget());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
