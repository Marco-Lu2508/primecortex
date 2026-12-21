//! Meta-Supervisor: deterministic bottleneck & governance analyzer.
//!
//! Reads aggregated runtime state (`open_loops`, `proactive_runs`,
//! `dead_letters`, `teams`) and surfaces concrete findings + eval-gated
//! recommendations without mutating production prompts or permissions.

use crate::action_ledger::ActionRecord;
use crate::open_loops::{OpenLoop, OpenLoopStatus};
use crate::proactive::{ProactiveRunOutcome, ProactiveRunRecord};
use crate::teams::BotTeam;
use crate::teams_policy::ResourceMode;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Snapshot fed into [`analyze_bottlenecks`].
#[derive(Debug, Clone, Default)]
pub struct SupervisorInput {
    pub open_loops: Vec<OpenLoop>,
    pub proactive_runs: Vec<ProactiveRunRecord>,
    pub dead_letters: Vec<ActionRecord>,
    pub teams: Vec<BotTeam>,
}

/// One actionable bottleneck or governance finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BottleneckFinding {
    pub severity: String,
    pub category: String,
    pub subject: String,
    pub evidence: String,
    pub recommendation: String,
}

/// Analyze runtime signals and return deterministic, prioritized findings.
#[must_use]
pub fn analyze_bottlenecks(input: &SupervisorInput, now_unix: i64) -> Vec<BottleneckFinding> {
    let mut findings = Vec::new();

    // 1. Repeated proactive errors / budget skips per responsibility.
    let mut errors_by_resp: BTreeMap<&str, usize> = BTreeMap::new();
    let mut budget_by_resp: BTreeMap<&str, usize> = BTreeMap::new();
    for run in &input.proactive_runs {
        match run.outcome {
            ProactiveRunOutcome::Error => {
                *errors_by_resp
                    .entry(run.responsibility_id.as_str())
                    .or_default() += 1;
            }
            ProactiveRunOutcome::SkippedBudget => {
                *budget_by_resp
                    .entry(run.responsibility_id.as_str())
                    .or_default() += 1;
            }
            _ => {}
        }
    }
    for (resp_id, count) in errors_by_resp {
        if count >= 2 {
            findings.push(BottleneckFinding {
                severity: "high".into(),
                category: "proactive_errors".into(),
                subject: resp_id.into(),
                evidence: format!("{count} error runs recorded"),
                recommendation: "Inspect connector/prompt failures and verify against eval suite before re-enabling higher autonomy.".into(),
            });
        }
    }
    for (resp_id, count) in budget_by_resp {
        if count >= 2 {
            findings.push(BottleneckFinding {
                severity: "medium".into(),
                category: "budget_throttle".into(),
                subject: resp_id.into(),
                evidence: format!("{count} runs skipped by token budget"),
                recommendation: "Switch bulk checks to a local/cheaper model (Hybrid/CapacityBased) or increase daily cap.".into(),
            });
        }
    }

    // 2. Dead-letter accumulation grouped by action_kind.
    let mut dlq_by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    for rec in &input.dead_letters {
        *dlq_by_kind.entry(rec.action_kind.as_str()).or_default() += 1;
    }
    for (kind, count) in dlq_by_kind {
        findings.push(BottleneckFinding {
            severity: if count >= 3 { "high" } else { "medium" }.into(),
            category: "dead_letters".into(),
            subject: kind.into(),
            evidence: format!("{count} failed action(s) in DLQ"),
            recommendation:
                "Review `/api/dlq` errors and retry only after verifying upstream health.".into(),
        });
    }

    // 3. Stale or overdue open loops.
    for item in &input.open_loops {
        if item.status.is_terminal() {
            continue;
        }
        if let Some(deadline) = item.deadline_at
            && deadline < now_unix
        {
            findings.push(BottleneckFinding {
                severity: "high".into(),
                category: "overdue_loop".into(),
                subject: item.id.clone(),
                evidence: format!(
                    "`{}` passed deadline by {}s",
                    item.title,
                    now_unix - deadline
                ),
                recommendation: "Escalate loop to user or resolve/reschedule explicitly.".into(),
            });
        } else if item.status == OpenLoopStatus::NeedsUser
            && item.last_event_at > 0
            && now_unix.saturating_sub(item.last_event_at) > 86_400
        {
            findings.push(BottleneckFinding {
                severity: "medium".into(),
                category: "stale_approval".into(),
                subject: item.id.clone(),
                evidence: format!("`{}` awaiting user input >24h", item.title),
                recommendation: "Re-surface approval card via configured notification channel."
                    .into(),
            });
        }
    }

    // 4. Team governance checks (separation of duties + cost guardrails).
    for team in &input.teams {
        if team.members.len() >= 3 && !team.members.iter().any(|m| m.read_only) {
            findings.push(BottleneckFinding {
                severity: "medium".into(),
                category: "missing_readonly_reviewer".into(),
                subject: team.name.clone(),
                evidence: format!("{} members, none marked read_only", team.members.len()),
                recommendation:
                    "Add at least one `read_only: true` QA/reviewer role to prevent self-grading."
                        .into(),
            });
        }
        if team.resource_mode == ResourceMode::CostBased
            && team.members.len() >= 3
            && team.daily_budget_usd.is_none()
        {
            findings.push(BottleneckFinding {
                severity: "low".into(),
                category: "unbounded_cost_team".into(),
                subject: team.name.clone(),
                evidence: "CostBased team with >=3 members has no daily_budget_usd".into(),
                recommendation:
                    "Set `daily_budget_usd` or switch bulk roles to `CapacityBased`/`Hybrid`."
                        .into(),
            });
        }
    }

    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_ledger::{ActionRecord, ActionState};
    use crate::open_loops::AutonomyTier;
    use crate::proactive::ProactiveRunTrigger;
    use crate::teams::TeamMember;

    #[test]
    fn flags_proactive_errors_dlq_overdue_loops_and_missing_reviewer() {
        let now = 200_000;
        let run = |outcome| ProactiveRunRecord {
            run_id: "r".into(),
            responsibility_id: "ci-watch".into(),
            trigger: ProactiveRunTrigger::Ticker,
            outcome,
            tokens_reserved: 0,
            tokens_actual: None,
            model: "m".into(),
            started_unix: now - 10,
            finished_unix: now - 5,
            cards_created: 0,
        };
        let input = SupervisorInput {
            open_loops: vec![OpenLoop {
                id: "l1".into(),
                title: "Vendor confirmation".into(),
                status: OpenLoopStatus::Waiting,
                autonomy_tier: AutonomyTier::Proactive,
                source_kind: "email".into(),
                source_ref: "t1".into(),
                waiting_on: None,
                deadline_at: Some(now - 300),
                next_check_at: None,
                last_event_at: now - 1000,
                summary: String::new(),
                tags: Vec::new(),
                events: Vec::new(),
            }],
            proactive_runs: vec![
                run(ProactiveRunOutcome::Error),
                run(ProactiveRunOutcome::Error),
            ],
            dead_letters: vec![ActionRecord {
                key: "k1".into(),
                action_kind: "email.send".into(),
                state: ActionState::DeadLetter {
                    failed_unix: now - 50,
                    error: "503".into(),
                    attempts: 2,
                },
            }],
            teams: vec![BotTeam {
                name: "eng".into(),
                description: "d".into(),
                members: (0..3)
                    .map(|i| TeamMember {
                        name: format!("m{i}"),
                        role: "dev".into(),
                        system_prompt: String::new(),
                        model: None,
                        read_only: false,
                        tool_allowlist: Vec::new(),
                        autonomy_tier: AutonomyTier::BoundedActive,
                    })
                    .collect(),
                coordinator_prompt: String::new(),
                created_at: 0,
                department: "engineering".into(),
                resource_mode: ResourceMode::CostBased,
                max_concurrent_slots: None,
                daily_budget_usd: None,
            }],
        };
        let findings = analyze_bottlenecks(&input, now);
        let cats: Vec<&str> = findings.iter().map(|f| f.category.as_str()).collect();
        assert!(cats.contains(&"proactive_errors"));
        assert!(cats.contains(&"dead_letters"));
        assert!(cats.contains(&"overdue_loop"));
        assert!(cats.contains(&"missing_readonly_reviewer"));
        assert!(cats.contains(&"unbounded_cost_team"));
    }
}
