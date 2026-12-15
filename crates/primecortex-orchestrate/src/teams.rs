//! Named bot teams & multi-bot collaboration (Muse Bot Teams + Grok/Hermes parity).
//!
//! A [`BotTeam`] groups specialized [`TeamMember`] roles (e.g. `researcher`,
//! `coder`, `reviewer`). [`run_team`] runs all team members concurrently via
//! [`crate::run_wave_with`] and then invokes a coordinator synthesis step to
//! unify their outputs into a single final answer.

use crate::wave::{ChildOutcome, ChildTask, WaveConfig, run_wave_with};
use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// File name inside `<data_dir>` storing named bot teams.
pub const TEAMS_FILE_NAME: &str = "teams.json";

/// One specialized member inside a [`BotTeam`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMember {
    /// Member handle (e.g. `"researcher"`).
    pub name: String,
    /// Short functional role (e.g. `"Rust systems engineer"`).
    pub role: String,
    /// Role-specific instruction prepended to this member's task prompt.
    #[serde(default)]
    pub system_prompt: String,
}

/// Named group of collaborating bots with an optional coordinator prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotTeam {
    /// Unique slug/name of the team (e.g. `"code-review"`).
    pub name: String,
    /// Human summary of what the team handles.
    pub description: String,
    /// Team members executed in parallel.
    pub members: Vec<TeamMember>,
    /// Coordinator instructions used to synthesize member reports.
    #[serde(default)]
    pub coordinator_prompt: String,
    /// Creation timestamp (Unix seconds).
    #[serde(default)]
    pub created_at: i64,
}

/// Persistent or in-memory store of [`BotTeam`] definitions.
#[derive(Debug)]
pub struct TeamStore {
    path: Option<PathBuf>,
    teams: Mutex<BTreeMap<String, BotTeam>>,
}

impl TeamStore {
    /// In-memory team store (tests).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            teams: Mutex::new(BTreeMap::new()),
        }
    }

    /// Open or create `<data_dir>/teams.json`.
    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(TEAMS_FILE_NAME);
        let mut map = BTreeMap::new();
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
            if !raw.trim().is_empty() {
                let list: Vec<BotTeam> = serde_json::from_str(&raw).map_err(|e| {
                    PrimeCortexError::InvalidInput(format!("parse {}: {e}", path.display()))
                })?;
                for t in list {
                    map.insert(t.name.clone(), t);
                }
            }
        }
        Ok(Self {
            path: Some(path),
            teams: Mutex::new(map),
        })
    }

    /// Insert or replace a team and persist to disk when file-backed.
    pub fn upsert(&self, mut team: BotTeam) -> Result<BotTeam> {
        team.name = team.name.trim().to_owned();
        if team.name.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "team name cannot be empty".into(),
            ));
        }
        if team.members.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "team must contain at least one member".into(),
            ));
        }
        if team.created_at == 0 {
            team.created_at = chrono::Utc::now().timestamp();
        }
        let mut guard = self
            .teams
            .lock()
            .map_err(|_| PrimeCortexError::Storage("team store lock poisoned".into()))?;
        guard.insert(team.name.clone(), team.clone());
        self.flush_locked(&guard)?;
        Ok(team)
    }

    /// Fetch a team by name.
    pub fn get(&self, name: &str) -> Result<Option<BotTeam>> {
        let guard = self
            .teams
            .lock()
            .map_err(|_| PrimeCortexError::Storage("team store lock poisoned".into()))?;
        Ok(guard.get(name).cloned())
    }

    /// List all teams sorted by name.
    pub fn list(&self) -> Result<Vec<BotTeam>> {
        let guard = self
            .teams
            .lock()
            .map_err(|_| PrimeCortexError::Storage("team store lock poisoned".into()))?;
        Ok(guard.values().cloned().collect())
    }

    /// Delete a team by name.
    pub fn delete(&self, name: &str) -> Result<bool> {
        let mut guard = self
            .teams
            .lock()
            .map_err(|_| PrimeCortexError::Storage("team store lock poisoned".into()))?;
        let removed = guard.remove(name).is_some();
        if removed {
            self.flush_locked(&guard)?;
        }
        Ok(removed)
    }

    fn flush_locked(&self, map: &BTreeMap<String, BotTeam>) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                PrimeCortexError::Storage(format!("mkdir {}: {e}", parent.display()))
            })?;
        }
        let list: Vec<&BotTeam> = map.values().collect();
        let json = serde_json::to_string_pretty(&list)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize teams: {e}")))?;
        std::fs::write(path, json)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))?;
        Ok(())
    }
}

/// Output produced by [`run_team`].
#[derive(Debug, Clone)]
pub struct TeamRunOutcome {
    /// Team name.
    pub team: String,
    /// Per-member outcomes in team definition order.
    pub member_outcomes: Vec<ChildOutcome>,
    /// Final synthesized response from the coordinator pass.
    pub synthesis: String,
}

/// Execute every member of `team` concurrently against `goal`, then run a
/// coordinator synthesis turn combining all member reports.
pub async fn run_team(
    team: &BotTeam,
    goal: &str,
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    cancel: CancellationToken,
) -> Result<TeamRunOutcome> {
    let workdir = cwd.into();
    let tasks: Vec<ChildTask> = team
        .members
        .iter()
        .map(|m| ChildTask {
            label: m.name.clone(),
            goal: format!(
                "You are `{}` ({}). {}\n\nTeam goal:\n{}\n\n\
                 Provide your concise specialist analysis/deliverable.",
                m.name,
                m.role,
                m.system_prompt.trim(),
                goal.trim()
            ),
        })
        .collect();

    let member_outcomes = run_wave_with(
        Arc::clone(&provider),
        Arc::clone(&tools),
        cfg.clone(),
        workdir.clone(),
        tasks,
        cancel.clone(),
        WaveConfig::default(),
    )
    .await;

    let mut report = String::new();
    for o in &member_outcomes {
        report.push_str(&format!(
            "### {} ({})\n{}\n\n",
            o.label,
            o.status.kind(),
            o.summary.trim()
        ));
    }

    let coordinator_prompt = if team.coordinator_prompt.trim().is_empty() {
        "Synthesize the specialist team reports above into one clear, accurate, non-redundant final response."
    } else {
        team.coordinator_prompt.trim()
    };
    let synth_prompt = format!(
        "{coordinator_prompt}\n\nOriginal goal:\n{}\n\nMember reports:\n{report}",
        goal.trim()
    );

    let synth_session_id = format!("team-{}-synth", team.name);
    // Code Mode gate (A3): same policy surface as the wave members.
    let synth_agent = Agent::new(provider, tools, cfg).with_codemode_gate(synth_session_id.clone());
    let synth_ctx = ToolContext {
        cwd: workdir,
        session_id: synth_session_id,
    };
    let mut synth_history = Vec::new();
    let synth_out = synth_agent
        .run_turn_cancellable(&mut synth_history, synth_prompt, &synth_ctx, cancel)
        .await?;

    Ok(TeamRunOutcome {
        team: team.name.clone(),
        member_outcomes,
        synthesis: synth_out.text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;

    #[tokio::test]
    async fn team_store_roundtrip_and_multi_member_synthesis() {
        let store = TeamStore::in_memory();
        let team = store
            .upsert(BotTeam {
                name: "audit".into(),
                description: "Security + perf review".into(),
                members: vec![
                    TeamMember {
                        name: "sec".into(),
                        role: "Security reviewer".into(),
                        system_prompt: "Check auth.".into(),
                    },
                    TeamMember {
                        name: "perf".into(),
                        role: "Performance engineer".into(),
                        system_prompt: "Check latency.".into(),
                    },
                ],
                coordinator_prompt: "Merge both reviews.".into(),
                created_at: 0,
            })
            .expect("upsert");
        assert_eq!(store.list().unwrap().len(), 1);

        let out = run_team(
            &team,
            "Audit PR #1",
            Arc::new(FakeProvider::text_only("member/coordinator report")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            CancellationToken::new(),
        )
        .await
        .expect("run_team");

        assert_eq!(out.member_outcomes.len(), 2);
        assert!(out.member_outcomes.iter().all(|o| o.status.is_ok()));
        assert_eq!(out.synthesis, "member/coordinator report");
    }
}
