//! Daemon-side proactive inventory & due-check summary (#2).
//!
//! Lets `primecortex daemon` inspect `proactive.json` directly even when the
//! web server is not running.

use crate::proactive::triggers::effective_interval_secs;
use crate::proactive::{ProactiveState, ProactiveStore};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Snapshot of proactive responsibilities visible to the daemon loop.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonProactiveSummary {
    pub enabled: bool,
    pub total: usize,
    pub due_ids: Vec<String>,
    pub paused_ids: Vec<String>,
}

/// Inspect `<data_dir>/proactive.json` and classify due vs paused responsibilities.
#[must_use]
pub fn inspect_daemon_proactive(data_dir: &Path, now_unix: i64) -> DaemonProactiveSummary {
    let Ok(store) = ProactiveStore::open(data_dir) else {
        return DaemonProactiveSummary::default();
    };
    let snap = store.snapshot();
    summarize_proactive_state(&snap, now_unix)
}

#[must_use]
pub fn summarize_proactive_state(state: &ProactiveState, now_unix: i64) -> DaemonProactiveSummary {
    let mut due_ids = Vec::new();
    let mut paused_ids = Vec::new();
    for r in &state.responsibilities {
        if r.paused_reason.is_some() {
            paused_ids.push(r.id.clone());
            continue;
        }
        if !state.enabled || !r.enabled {
            continue;
        }
        let interval = effective_interval_secs(state, r) as i64;
        let due = r
            .last_checked_unix
            .is_none_or(|last| now_unix.saturating_sub(last) >= interval);
        if due {
            due_ids.push(r.id.clone());
        }
    }
    DaemonProactiveSummary {
        enabled: state.enabled,
        total: state.responsibilities.len(),
        due_ids,
        paused_ids,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proactive::StandingResponsibility;

    #[test]
    fn summarizes_due_and_paused_responsibilities() {
        let mk = |id: &str, title: &str, last: Option<i64>, paused: Option<&str>| {
            StandingResponsibility {
                id: id.into(),
                title: title.into(),
                instructions: "check".into(),
                enabled: true,
                last_state_hash: None,
                last_checked_unix: last,
                cron: None,
                zone: String::new(),
                interval_secs: 300,
                tier: "scan".into(),
                daily_token_cap: None,
                tags: Vec::new(),
                quiet_hours: None,
                paused_reason: paused.map(ToOwned::to_owned),
                consecutive_no_accept: 0,
                daily_tokens_used: 0,
                daily_tokens_day: String::new(),
            }
        };
        let state = ProactiveState {
            enabled: true,
            responsibilities: vec![
                mk("due-one", "Watch", Some(100), None),
                mk("paused-one", "Old", None, Some("auto_paused")),
            ],
            ..Default::default()
        };
        let sum = summarize_proactive_state(&state, 500);
        assert!(sum.enabled);
        assert_eq!(sum.due_ids, vec!["due-one"]);
        assert_eq!(sum.paused_ids, vec!["paused-one"]);
    }
}
