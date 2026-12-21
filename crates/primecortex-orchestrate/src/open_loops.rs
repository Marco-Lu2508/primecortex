//! Persistent `OpenLoop` state machine and `L0..L3` [`AutonomyTier`] model.
//!
//! Tracks ongoing multi-step threads across days/weeks (e.g. open email
//! replies, CI regressions, upcoming deadlines, external tickets) with bounded
//! event history, deadline/next-check scheduling, and explicit autonomy policy.
//! Persisted atomically (`0o600` on Unix) at `<data_dir>/open-loops.json`.

use crate::store_json::{load_json_file, save_json_file_atomic};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name under `<data_dir>` storing persistent open loops.
pub const OPEN_LOOPS_FILE_NAME: &str = "open-loops.json";
/// Hard cap on retained events per loop (oldest evicted first).
pub const MAX_LOOP_EVENTS: usize = 50;

/// Graduated autonomy tier (`L0..L3`) for a responsibility, workflow, or loop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyTier {
    /// L0: Wait for user prompt; execute approved tools only.
    Reactive,
    /// L1: Watch events/loops, research read-only, surface drafts/cards.
    #[default]
    Proactive,
    /// L2: Execute end-to-end autonomously inside policy/budget/sandbox guardrails.
    BoundedActive,
    /// L3: Hierarchical departments claim queued work, verify, and self-improve via evals.
    AutonomousTeam,
}

impl AutonomyTier {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reactive => "reactive",
            Self::Proactive => "proactive",
            Self::BoundedActive => "bounded_active",
            Self::AutonomousTeam => "autonomous_team",
        }
    }

    #[must_use]
    pub fn parse_lossy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "l0" | "reactive" => Some(Self::Reactive),
            "l1" | "proactive" => Some(Self::Proactive),
            "l2" | "bounded_active" | "full_active" | "active" => Some(Self::BoundedActive),
            "l3" | "autonomous_team" | "team" => Some(Self::AutonomousTeam),
            _ => None,
        }
    }
}

/// Lifecycle state of one [`OpenLoop`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenLoopStatus {
    #[default]
    Open,
    Waiting,
    NeedsUser,
    Resolved,
    Dismissed,
}

impl OpenLoopStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Waiting => "waiting",
            Self::NeedsUser => "needs_user",
            Self::Resolved => "resolved",
            Self::Dismissed => "dismissed",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "waiting" => Some(Self::Waiting),
            "needs_user" => Some(Self::NeedsUser),
            "resolved" | "done" => Some(Self::Resolved),
            "dismissed" | "ignored" => Some(Self::Dismissed),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Resolved | Self::Dismissed)
    }
}

/// One timestamped update appended to an [`OpenLoop`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopEvent {
    pub at_unix: i64,
    pub source: String,
    pub summary: String,
}

/// One ongoing multi-turn/multi-day thread tracked across sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenLoop {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub status: OpenLoopStatus,
    #[serde(default)]
    pub autonomy_tier: AutonomyTier,
    #[serde(default)]
    pub source_kind: String,
    #[serde(default)]
    pub source_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_check_at: Option<i64>,
    #[serde(default)]
    pub last_event_at: i64,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub events: Vec<LoopEvent>,
}

/// Persistent or in-memory store for [`OpenLoop`] items.
#[derive(Debug)]
pub struct OpenLoopStore {
    path: Option<PathBuf>,
    loops: Mutex<BTreeMap<String, OpenLoop>>,
}

impl OpenLoopStore {
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            loops: Mutex::new(BTreeMap::new()),
        }
    }

    /// Open or create `<data_dir>/open-loops.json`.
    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(OPEN_LOOPS_FILE_NAME);
        let mut map = BTreeMap::new();
        if let Some(items) = load_json_file::<Vec<OpenLoop>>(&path)? {
            for item in items {
                map.insert(item.id.clone(), item);
            }
        }
        Ok(Self {
            path: Some(path),
            loops: Mutex::new(map),
        })
    }

    fn persist_locked(&self, map: &BTreeMap<String, OpenLoop>) -> Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let list: Vec<&OpenLoop> = map.values().collect();
        save_json_file_atomic(path, &list)
    }

    #[must_use]
    pub fn list(&self, status_filter: Option<OpenLoopStatus>) -> Vec<OpenLoop> {
        let guard = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<OpenLoop> = guard
            .values()
            .filter(|l| status_filter.is_none_or(|st| l.status == st))
            .cloned()
            .collect();
        // NeedsUser first, then earliest deadline, then newest event.
        out.sort_by_key(|l| {
            (
                if l.status == OpenLoopStatus::NeedsUser {
                    0u8
                } else if !l.status.is_terminal() {
                    1u8
                } else {
                    2u8
                },
                l.deadline_at.unwrap_or(i64::MAX),
                std::cmp::Reverse(l.last_event_at),
            )
        });
        out
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<OpenLoop> {
        self.loops
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub fn upsert(&self, mut item: OpenLoop) -> Result<OpenLoop> {
        item.title = item.title.trim().to_owned();
        if item.title.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "open loop requires a non-empty title".into(),
            ));
        }
        if item.id.trim().is_empty() {
            item.id = format!("loop-{}", uuid::Uuid::new_v4().simple());
        } else {
            item.id = item.id.trim().to_owned();
        }
        if item.events.len() > MAX_LOOP_EVENTS {
            let drop_n = item.events.len() - MAX_LOOP_EVENTS;
            item.events.drain(..drop_n);
        }
        let mut guard = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(item.id.clone(), item.clone());
        self.persist_locked(&guard)?;
        Ok(item)
    }

    /// Append one event, optionally advancing status, and trim history to [`MAX_LOOP_EVENTS`].
    pub fn append_event(
        &self,
        id: &str,
        source: impl Into<String>,
        summary: impl Into<String>,
        next_status: Option<OpenLoopStatus>,
        now_unix: i64,
    ) -> Result<OpenLoop> {
        let mut guard = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item) = guard.get_mut(id) else {
            return Err(PrimeCortexError::NotFound(format!("open loop `{id}`")));
        };
        let summary = summary.into().trim().to_owned();
        if summary.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "loop event requires a non-empty summary".into(),
            ));
        }
        item.events.push(LoopEvent {
            at_unix: now_unix,
            source: source.into().trim().to_owned(),
            summary: summary.clone(),
        });
        if item.events.len() > MAX_LOOP_EVENTS {
            let drop_n = item.events.len() - MAX_LOOP_EVENTS;
            item.events.drain(..drop_n);
        }
        item.last_event_at = now_unix;
        item.summary = summary;
        if let Some(st) = next_status {
            item.status = st;
        }
        let out = item.clone();
        self.persist_locked(&guard)?;
        Ok(out)
    }

    pub fn set_status(&self, id: &str, status: OpenLoopStatus, now_unix: i64) -> Result<OpenLoop> {
        let mut guard = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        let Some(item) = guard.get_mut(id) else {
            return Err(PrimeCortexError::NotFound(format!("open loop `{id}`")));
        };
        item.status = status;
        item.last_event_at = now_unix;
        let out = item.clone();
        self.persist_locked(&guard)?;
        Ok(out)
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut guard = self.loops.lock().unwrap_or_else(|e| e.into_inner());
        let existed = guard.remove(id).is_some();
        if existed {
            self.persist_locked(&guard)?;
        }
        Ok(existed)
    }

    /// Non-terminal loops whose `next_check_at` or `deadline_at` is `<= now_unix`.
    #[must_use]
    pub fn due_loops(&self, now_unix: i64) -> Vec<OpenLoop> {
        self.list(None)
            .into_iter()
            .filter(|l| {
                !l.status.is_terminal()
                    && (l.next_check_at.is_some_and(|t| t <= now_unix)
                        || l.deadline_at.is_some_and(|t| t <= now_unix))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, status: OpenLoopStatus, deadline: Option<i64>) -> OpenLoop {
        OpenLoop {
            id: id.to_owned(),
            title: format!("Loop {id}"),
            status,
            autonomy_tier: AutonomyTier::BoundedActive,
            source_kind: "email".to_owned(),
            source_ref: "thread-1".to_owned(),
            waiting_on: Some("vendor".to_owned()),
            deadline_at: deadline,
            next_check_at: Some(100),
            last_event_at: 50,
            summary: "awaiting reply".to_owned(),
            tags: vec!["support".to_owned()],
            events: Vec::new(),
        }
    }

    #[test]
    fn persists_atomically_orders_urgent_and_caps_events() {
        let dir = std::env::temp_dir().join(format!("pc-open-loops-{}", uuid::Uuid::new_v4()));
        let store = OpenLoopStore::open(&dir).expect("open");
        store
            .upsert(sample("a", OpenLoopStatus::Waiting, Some(500)))
            .expect("a");
        store
            .upsert(sample("b", OpenLoopStatus::NeedsUser, Some(900)))
            .expect("b");
        store
            .upsert(sample("c", OpenLoopStatus::Resolved, Some(10)))
            .expect("c");

        let due: Vec<String> = store.due_loops(200).into_iter().map(|l| l.id).collect();
        assert_eq!(due, vec!["b", "a"]);

        for i in 0..(MAX_LOOP_EVENTS + 5) {
            store
                .append_event(
                    "a",
                    "webhook",
                    format!("ev-{i}"),
                    Some(OpenLoopStatus::NeedsUser),
                    1_000 + i as i64,
                )
                .expect("append");
        }
        let reloaded = OpenLoopStore::open(&dir).expect("reopen");
        let a = reloaded.get("a").expect("a exists");
        assert_eq!(a.status, OpenLoopStatus::NeedsUser);
        assert_eq!(a.events.len(), MAX_LOOP_EVENTS);
        assert_eq!(a.events[0].summary, "ev-5");
        assert_eq!(a.events.last().map(|e| e.summary.as_str()), Some("ev-54"));
        assert!(reloaded.delete("b").expect("del"));
        assert!(reloaded.get("b").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autonomy_tier_roundtrips_and_parses_aliases() {
        assert_eq!(
            AutonomyTier::parse_lossy("L0"),
            Some(AutonomyTier::Reactive)
        );
        assert_eq!(
            AutonomyTier::parse_lossy("l1"),
            Some(AutonomyTier::Proactive)
        );
        assert_eq!(
            AutonomyTier::parse_lossy("full_active"),
            Some(AutonomyTier::BoundedActive)
        );
        assert_eq!(
            AutonomyTier::parse_lossy("L3"),
            Some(AutonomyTier::AutonomousTeam)
        );
    }
}
