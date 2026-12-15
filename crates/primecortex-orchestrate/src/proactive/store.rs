//! Thread-safe persistent store for responsibilities, cards and budgets.

use super::config::{ProactiveState, current_utc_day, roll_budget_day};
use super::state::{ProactiveGatewayTarget, StandingResponsibility};
use primecortex_types::{PrimeCortexError, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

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
    pub(crate) path: PathBuf,
    pub(crate) state: Arc<Mutex<ProactiveState>>,
    /// Coalesced event-check queue (in-memory only, never persisted).
    pub(crate) pending_event_checks: Arc<Mutex<HashSet<String>>>,
}

impl ProactiveStore {
    /// Open or create `<data_dir>/proactive.json` (defaults to `enabled: false`).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let path = data_dir.as_ref().join(super::state::PROACTIVE_FILE_NAME);
        let state: ProactiveState = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Ok(Self {
            path,
            state: Arc::new(Mutex::new(state)),
            pending_event_checks: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// In-memory store for tests / stateless runs.
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::new(),
            state: Arc::new(Mutex::new(ProactiveState::default())),
            pending_event_checks: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Whether this store is backed by a file (ticker hosts require this).
    #[must_use]
    pub fn is_persistent(&self) -> bool {
        !self.path.as_os_str().is_empty()
    }

    pub(crate) fn persist_locked(&self, st: &ProactiveState) -> Result<()> {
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
        roll_budget_day(&mut g, &today);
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

    /// Set scan/deep tier model names (`None` = leave unchanged; `""` clears).
    pub fn set_tier_models(
        &self,
        scan_model: Option<String>,
        deep_model: Option<String>,
    ) -> Result<ProactiveState> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(m) = scan_model {
            g.scan_model = if m.trim().is_empty() {
                None
            } else {
                Some(m.trim().to_owned())
            };
        }
        if let Some(m) = deep_model {
            g.deep_model = if m.trim().is_empty() {
                None
            } else {
                Some(m.trim().to_owned())
            };
        }
        self.persist_locked(&g)?;
        Ok(g.clone())
    }

    /// Add or update a Standing Responsibility (v1 signature, defaults for v2 fields).
    pub fn upsert_responsibility(
        &self,
        id: Option<String>,
        title: impl Into<String>,
        instructions: impl Into<String>,
        enabled: bool,
    ) -> Result<StandingResponsibility> {
        self.upsert_responsibility_ex(
            id,
            title,
            instructions,
            enabled,
            None,
            None,
            0,
            "scan".to_owned(),
            None,
            Vec::new(),
            None,
        )
    }

    /// Add or update a responsibility with v2 fields. Manual re-enable
    /// (`enabled = true` on a paused record) clears pause state.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_responsibility_ex(
        &self,
        id: Option<String>,
        title: impl Into<String>,
        instructions: impl Into<String>,
        enabled: bool,
        cron: Option<String>,
        zone: Option<String>,
        interval_secs: u64,
        tier: String,
        daily_token_cap: Option<u64>,
        tags: Vec<String>,
        quiet_hours: Option<(u8, u8)>,
    ) -> Result<StandingResponsibility> {
        let title = title.into().trim().to_owned();
        let instructions = instructions.into().trim().to_owned();
        if title.is_empty() || instructions.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "standing responsibility requires title and instructions".into(),
            ));
        }
        let tier = if tier.trim().eq_ignore_ascii_case("deep") {
            "deep".to_owned()
        } else {
            "scan".to_owned()
        };
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let rec = if let Some(ref rid) = id
            && let Some(existing) = g.responsibilities.iter_mut().find(|r| r.id == *rid)
        {
            existing.title = title;
            existing.instructions = instructions;
            existing.enabled = enabled;
            existing.cron = cron;
            if let Some(z) = zone {
                existing.zone = z.trim().to_owned();
            }
            existing.interval_secs = interval_secs;
            existing.tier = tier;
            existing.daily_token_cap = daily_token_cap;
            existing.tags = tags;
            existing.quiet_hours = quiet_hours;
            if enabled {
                existing.paused_reason = None;
                existing.consecutive_no_accept = 0;
            }
            existing.clone()
        } else {
            let zone = zone
                .map(|z| z.trim().to_owned())
                .filter(|z| !z.is_empty())
                .unwrap_or_else(|| g.default_zone.clone());
            let r = StandingResponsibility {
                id: id.unwrap_or_else(|| Uuid::new_v4().to_string()),
                title,
                instructions,
                enabled,
                last_state_hash: None,
                last_checked_unix: None,
                cron,
                zone,
                interval_secs,
                tier,
                daily_token_cap,
                tags,
                quiet_hours,
                paused_reason: None,
                consecutive_no_accept: 0,
                daily_tokens_used: 0,
                daily_tokens_day: current_utc_day(),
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

    /// Remaining daily tokens (budget minus settled minus held).
    #[must_use]
    pub fn available_tokens(&self) -> u64 {
        let st = self.snapshot();
        st.daily_token_budget
            .saturating_sub(st.tokens_used_today)
            .saturating_sub(st.tokens_reserved_today)
    }

    /// Check whether remaining daily token budget permits another background research tick.
    #[must_use]
    pub fn has_budget(&self) -> bool {
        self.available_tokens() > 0
    }

    /// Charge tokens consumed by one proactive research tick against the daily budget.
    pub fn record_token_usage(&self, tokens: u64) -> Result<u64> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let today = current_utc_day();
        roll_budget_day(&mut g, &today);
        g.tokens_used_today = g.tokens_used_today.saturating_add(tokens);
        self.persist_locked(&g)?;
        Ok(g.tokens_used_today)
    }
}
