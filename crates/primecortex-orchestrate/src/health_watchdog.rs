//! Self-health watchdog: surfaces paused/stale responsibilities, dead letters,
//! and overdue open loops so background work never fails silently.

use crate::action_ledger::ActionLedger;
use crate::open_loops::{OpenLoopStatus, OpenLoopStore};
use crate::proactive::ProactiveState;
use crate::proactive::triggers::effective_interval_secs;
use serde::{Deserialize, Serialize};

/// Health severity level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    Warn,
    Critical,
}

/// One named health check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthCheck {
    pub name: String,
    pub status: HealthStatus,
    pub detail: String,
}

/// Aggregate watchdog report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    pub overall: HealthStatus,
    pub checked_at_unix: i64,
    pub checks: Vec<HealthCheck>,
}

fn worst(a: HealthStatus, b: HealthStatus) -> HealthStatus {
    match (a, b) {
        (HealthStatus::Critical, _) | (_, HealthStatus::Critical) => HealthStatus::Critical,
        (HealthStatus::Warn, _) | (_, HealthStatus::Warn) => HealthStatus::Warn,
        _ => HealthStatus::Ok,
    }
}

/// Evaluate proactive responsibilities, open loops, and DLQ health.
#[must_use]
pub fn run_watchdog(
    proactive: &ProactiveState,
    open_loops: &OpenLoopStore,
    ledger: &ActionLedger,
    now_unix: i64,
) -> HealthReport {
    let mut checks = Vec::new();
    let mut overall = HealthStatus::Ok;

    let paused: Vec<&str> = proactive
        .responsibilities
        .iter()
        .filter(|r| r.paused_reason.is_some())
        .map(|r| r.id.as_str())
        .collect();
    let paused_status = if paused.is_empty() {
        HealthStatus::Ok
    } else {
        HealthStatus::Warn
    };
    overall = worst(overall, paused_status);
    checks.push(HealthCheck {
        name: "proactive_paused".into(),
        status: paused_status,
        detail: if paused.is_empty() {
            "0 paused responsibilities".into()
        } else {
            format!("paused: {}", paused.join(", "))
        },
    });

    let stale: Vec<&str> = if proactive.enabled {
        proactive
            .responsibilities
            .iter()
            .filter(|r| r.enabled && r.paused_reason.is_none())
            .filter(|r| {
                let interval = effective_interval_secs(proactive, r) as i64;
                r.last_checked_unix
                    .is_some_and(|last| now_unix - last > interval * 3)
            })
            .map(|r| r.id.as_str())
            .collect()
    } else {
        Vec::new()
    };
    let stale_status = if stale.is_empty() {
        HealthStatus::Ok
    } else {
        HealthStatus::Warn
    };
    overall = worst(overall, stale_status);
    checks.push(HealthCheck {
        name: "proactive_freshness".into(),
        status: stale_status,
        detail: if stale.is_empty() {
            "all enabled responsibilities fresh".into()
        } else {
            format!("stale (>3x interval): {}", stale.join(", "))
        },
    });

    let dlq_count = ledger.dead_letters().len();
    let dlq_status = if dlq_count == 0 {
        HealthStatus::Ok
    } else if dlq_count >= 3 {
        HealthStatus::Critical
    } else {
        HealthStatus::Warn
    };
    overall = worst(overall, dlq_status);
    checks.push(HealthCheck {
        name: "action_dlq".into(),
        status: dlq_status,
        detail: format!("{dlq_count} dead-letter action(s)"),
    });

    let loops = open_loops.list(None);
    let overdue = loops
        .iter()
        .filter(|l| !l.status.is_terminal() && l.deadline_at.is_some_and(|d| d < now_unix))
        .count();
    let needs_user = loops
        .iter()
        .filter(|l| l.status == OpenLoopStatus::NeedsUser)
        .count();
    let loop_status = if overdue > 0 {
        HealthStatus::Warn
    } else {
        HealthStatus::Ok
    };
    overall = worst(overall, loop_status);
    checks.push(HealthCheck {
        name: "open_loops".into(),
        status: loop_status,
        detail: format!("{overdue} overdue, {needs_user} needs_user"),
    });

    HealthReport {
        overall,
        checked_at_unix: now_unix,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_loops::{AutonomyTier, OpenLoop};

    #[test]
    fn watchdog_reports_ok_and_escalates_on_dlq_and_overdue_loops() {
        let proactive = ProactiveState::default();
        let loops = OpenLoopStore::in_memory();
        let ledger = ActionLedger::in_memory();
        let ok_rep = run_watchdog(&proactive, &loops, &ledger, 1_000);
        assert_eq!(ok_rep.overall, HealthStatus::Ok);

        loops
            .upsert(OpenLoop {
                id: "l-due".into(),
                title: "Deadline".into(),
                status: OpenLoopStatus::Waiting,
                autonomy_tier: AutonomyTier::Proactive,
                source_kind: "calendar".into(),
                source_ref: "c1".into(),
                waiting_on: None,
                deadline_at: Some(500),
                next_check_at: None,
                last_event_at: 400,
                summary: String::new(),
                tags: Vec::new(),
                events: Vec::new(),
            })
            .expect("loop");
        for i in 0..3 {
            let k = format!("k-{i}");
            ledger.try_reserve(&k, "webhook", 900, 60).expect("res");
            ledger.mark_failed_to_dlq(&k, "502", 950).expect("dlq");
        }
        let crit = run_watchdog(&proactive, &loops, &ledger, 1_000);
        assert_eq!(crit.overall, HealthStatus::Critical);
    }
}
