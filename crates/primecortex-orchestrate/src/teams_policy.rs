//! Per-member RBAC/tool-scoping policies and team resource scheduling modes.
//!
//! - [`ResourceMode::CostBased`]: optimize cloud API spend (`daily_budget_usd`).
//! - [`ResourceMode::CapacityBased`]: local GPU infrastructure (vLLM, SGLang,
//!   llama.cpp, Ollama) where token cost is zero and `max_concurrent_slots`
//!   governs parallel throughput.
//! - [`ResourceMode::Hybrid`]: local capacity for bulk roles + cloud escalation.

use crate::delegation::{ChildTurnResult, spawn_child_turn};
use crate::teams::{BotTeam, TeamMember};
use crate::wave::{ChildOutcome, ChildStatus};
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_tools::ToolRegistry;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Resource/budget scheduling mode for a [`BotTeam`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceMode {
    /// Cloud APIs: enforce `daily_budget_usd` and keep team footprint minimal.
    #[default]
    CostBased,
    /// Owned local GPU servers: ignore token price, schedule by `max_concurrent_slots`.
    CapacityBased,
    /// Mix local unlimited workers with cloud escalation for hard tasks.
    Hybrid,
}

impl ResourceMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CostBased => "cost_based",
            Self::CapacityBased => "capacity_based",
            Self::Hybrid => "hybrid",
        }
    }

    #[must_use]
    pub fn is_cost_based(&self) -> bool {
        matches!(self, Self::CostBased)
    }

    #[must_use]
    pub fn parse_lossy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cost_based" | "cost" | "cloud" => Some(Self::CostBased),
            "capacity_based" | "capacity" | "local" | "gpu" => Some(Self::CapacityBased),
            "hybrid" => Some(Self::Hybrid),
            _ => None,
        }
    }
}

/// Build a scoped [`ToolRegistry`] honoring `member.read_only` and
/// `member.tool_allowlist`.
///
/// - When `member.read_only` is `true`, every tool marked `mutates = true` is
///   dropped so QA/reviewer agents cannot modify code or external state.
/// - When `member.tool_allowlist` is non-empty, only listed tools (case-insensitive)
///   are retained.
#[must_use]
pub fn filter_registry_for_member(base: &ToolRegistry, member: &TeamMember) -> ToolRegistry {
    let mut scoped = ToolRegistry::new();
    for def in base.definitions() {
        if member.read_only && def.mutates {
            continue;
        }
        if !member.tool_allowlist.is_empty()
            && !member
                .tool_allowlist
                .iter()
                .any(|allowed| allowed.trim().eq_ignore_ascii_case(&def.name))
        {
            continue;
        }
        if let Some(tool) = base.get(&def.name) {
            scoped.register(tool);
        }
    }
    scoped
}

/// Whether `team` requires per-member policy scoping or concurrency throttling.
#[must_use]
pub fn team_has_policy(team: &BotTeam) -> bool {
    team.max_concurrent_slots.is_some()
        || team
            .members
            .iter()
            .any(|m| m.read_only || !m.tool_allowlist.is_empty())
}

/// Run team members concurrently with per-member tool scoping and an optional
/// `max_concurrent_slots` semaphore (for `CapacityBased` local GPU clusters).
pub async fn run_members_with_policy(
    team: &BotTeam,
    goal: &str,
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    workdir: String,
    cancel: CancellationToken,
) -> Vec<ChildOutcome> {
    let slots = team
        .max_concurrent_slots
        .unwrap_or_else(|| team.members.len().max(1))
        .max(1);
    let sem = Arc::new(Semaphore::new(slots));
    let mut handles = Vec::with_capacity(team.members.len());
    for (idx, member) in team.members.iter().cloned().enumerate() {
        let sem = Arc::clone(&sem);
        let prov = Arc::clone(&provider);
        let scoped_tools = if member.read_only || !member.tool_allowlist.is_empty() {
            Arc::new(filter_registry_for_member(&tools, &member))
        } else {
            Arc::clone(&tools)
        };
        let member_cfg = cfg.clone();
        let cwd = workdir.clone();
        let child_cancel = cancel.child_token();
        let session_id = format!("team-{}-m{idx}-{}", team.name, member.name);
        let prompt = format!(
            "You are `{}` ({}). {}\n\nTeam goal:\n{}\n\n\
             Provide your concise specialist analysis/deliverable.",
            member.name,
            member.role,
            member.system_prompt.trim(),
            goal.trim()
        );
        handles.push(tokio::spawn(async move {
            let Ok(_permit) = sem.acquire_owned().await else {
                return ChildOutcome {
                    label: member.name,
                    status: ChildStatus::Cancelled,
                    summary: "semaphore closed".to_owned(),
                    worktree_path: None,
                };
            };
            if child_cancel.is_cancelled() {
                return ChildOutcome {
                    label: member.name,
                    status: ChildStatus::Cancelled,
                    summary: "cancelled before start".to_owned(),
                    worktree_path: None,
                };
            }
            let mut history = Vec::new();
            match spawn_child_turn(
                prov,
                scoped_tools,
                member_cfg,
                cwd,
                session_id,
                prompt,
                &mut history,
                child_cancel,
                None,
            )
            .await
            {
                ChildTurnResult::Finished(Ok(out)) => ChildOutcome {
                    label: member.name,
                    status: if out.cancelled {
                        ChildStatus::Cancelled
                    } else if out.finished_cleanly {
                        ChildStatus::Completed
                    } else {
                        ChildStatus::Incomplete("did not finish cleanly".to_owned())
                    },
                    summary: out.text,
                    worktree_path: None,
                },
                ChildTurnResult::Finished(Err(e)) => ChildOutcome {
                    label: member.name,
                    status: ChildStatus::Failed(e.to_string()),
                    summary: e.to_string(),
                    worktree_path: None,
                },
                ChildTurnResult::TimedOut(dur) => ChildOutcome {
                    label: member.name,
                    status: ChildStatus::TimedOut {
                        timeout_ms: dur.as_millis() as u64,
                    },
                    summary: format!("timed out after {}s", dur.as_secs()),
                    worktree_path: None,
                },
            }
        }));
    }
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        match h.await {
            Ok(outcome) => out.push(outcome),
            Err(e) => out.push(ChildOutcome {
                label: "unknown".to_owned(),
                status: ChildStatus::Panicked(e.to_string()),
                summary: e.to_string(),
                worktree_path: None,
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::open_loops::AutonomyTier;
    use crate::teams::run_team;
    use async_trait::async_trait;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::{Tool, ToolContext};
    use primecortex_types::{Result, ToolDefinition, ToolOutput};

    struct StubTool {
        name: &'static str,
        mutates: bool,
    }
    #[async_trait]
    impl Tool for StubTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_owned(),
                description: "stub".to_owned(),
                parameters: serde_json::json!({"type":"object"}),
                mutates: self.mutates,
                requires_approval: false,
            }
        }
        async fn run(&self, _ctx: &ToolContext, _args: serde_json::Value) -> Result<ToolOutput> {
            Ok(ToolOutput::ok("ok".into()))
        }
    }

    #[test]
    fn filter_registry_enforces_read_only_and_allowlist() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(StubTool {
            name: "file.read",
            mutates: false,
        }));
        reg.register(Arc::new(StubTool {
            name: "file.write",
            mutates: true,
        }));
        reg.register(Arc::new(StubTool {
            name: "web.search",
            mutates: false,
        }));

        let reviewer = TeamMember {
            name: "qa".into(),
            role: "QA".into(),
            system_prompt: String::new(),
            model: None,
            read_only: true,
            tool_allowlist: Vec::new(),
            autonomy_tier: AutonomyTier::Proactive,
        };
        let names: Vec<String> = filter_registry_for_member(&reg, &reviewer)
            .definitions()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert!(names.contains(&"file.read".to_owned()));
        assert!(names.contains(&"web.search".to_owned()));
        assert!(!names.contains(&"file.write".to_owned()));

        let researcher = TeamMember {
            name: "res".into(),
            role: "Research".into(),
            system_prompt: String::new(),
            model: None,
            read_only: true,
            tool_allowlist: vec!["WEB.SEARCH".into()],
            autonomy_tier: AutonomyTier::BoundedActive,
        };
        let rnames: Vec<String> = filter_registry_for_member(&reg, &researcher)
            .definitions()
            .into_iter()
            .map(|d| d.name)
            .collect();
        assert_eq!(rnames, vec!["web.search"]);
    }

    #[tokio::test]
    async fn capacity_based_team_runs_with_slot_limit_and_policy() {
        let team = BotTeam {
            name: "local-eng".into(),
            description: "Local GPU engineering team".into(),
            department: "engineering".into(),
            resource_mode: ResourceMode::CapacityBased,
            max_concurrent_slots: Some(1),
            daily_budget_usd: None,
            members: vec![
                TeamMember {
                    name: "qa".into(),
                    role: "QA Reviewer".into(),
                    system_prompt: "Verify only.".into(),
                    model: Some("local-coder".into()),
                    read_only: true,
                    tool_allowlist: vec!["file.read".into()],
                    autonomy_tier: AutonomyTier::BoundedActive,
                },
                TeamMember {
                    name: "dev".into(),
                    role: "Coder".into(),
                    system_prompt: "Implement.".into(),
                    model: None,
                    read_only: false,
                    tool_allowlist: Vec::new(),
                    autonomy_tier: AutonomyTier::AutonomousTeam,
                },
            ],
            coordinator_prompt: String::new(),
            created_at: 0,
        };
        assert!(team_has_policy(&team));
        let out = run_team(
            &team,
            "ship feature",
            Arc::new(FakeProvider::text_only("done")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            CancellationToken::new(),
        )
        .await
        .expect("run_team");
        assert_eq!(out.member_outcomes.len(), 2);
        assert!(out.member_outcomes.iter().all(|o| o.status.is_ok()));
        assert_eq!(out.synthesis, "done");
        assert_eq!(
            ResourceMode::parse_lossy("gpu"),
            Some(ResourceMode::CapacityBased)
        );
    }
}
