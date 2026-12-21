//! Named bot teams & multi-bot collaboration (Muse Bot Teams + Grok/Hermes parity).
//!
//! A [`BotTeam`] groups specialized [`TeamMember`] roles (e.g. `researcher`,
//! `coder`, `reviewer`). [`run_team`] runs all team members concurrently via
//! [`crate::run_wave_with`] and then invokes a coordinator synthesis step to
//! unify their outputs into a single final answer.

use crate::wave::{ChildOutcome, ChildTask, WaveConfig, run_wave_with};
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_tools::ToolRegistry;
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
    /// Optional per-role model override (empty/None = inherit team/default model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// When `true`, mutating tools are stripped before this member runs (e.g. QA/review).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Optional strict tool allowlist (empty = all permitted tools).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_allowlist: Vec<String>,
    /// Graduated autonomy tier (`L0..L3`).
    #[serde(default, skip_serializing_if = "is_default_tier")]
    pub autonomy_tier: crate::open_loops::AutonomyTier,
}

fn is_default_tier(t: &crate::open_loops::AutonomyTier) -> bool {
    *t == crate::open_loops::AutonomyTier::Proactive
}

/// Named group of collaborating bots with an optional coordinator prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    /// Optional department label (e.g. `"engineering"`, `"qa"`, `"operations"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub department: String,
    /// Cloud cost-based vs. local GPU capacity-based vs. hybrid scheduling.
    #[serde(
        default,
        skip_serializing_if = "crate::teams_policy::ResourceMode::is_cost_based"
    )]
    pub resource_mode: crate::teams_policy::ResourceMode,
    /// Optional concurrency cap (e.g. local GPU VRAM/batch slots).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_slots: Option<usize>,
    /// Optional daily spend cap in USD (applies to `CostBased` / `Hybrid`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_budget_usd: Option<f64>,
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
        // Legacy tolerance kept: an empty/whitespace-only file reads
        // as an empty store. Anything else goes through the shared
        // fail-closed loader; parse errors keep this store's
        // historical `InvalidInput` variant (same message text).
        let empty_file = path.is_file()
            && std::fs::read_to_string(&path)
                .map(|raw| raw.trim().is_empty())
                .unwrap_or(false);
        if !empty_file {
            let loaded = crate::store_json::load_json_file::<Vec<BotTeam>>(&path).map_err(|e| {
                match e {
                    // Only parse failures keep the historical
                    // `InvalidInput` variant; read failures stay
                    // `Storage`, as before.
                    PrimeCortexError::Storage(msg) if msg.starts_with("parse ") => {
                        PrimeCortexError::InvalidInput(msg)
                    }
                    other => other,
                }
            })?;
            for t in loaded.unwrap_or_default() {
                map.insert(t.name.clone(), t);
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
        let list: Vec<&BotTeam> = map.values().collect();
        crate::store_json::save_json_file_atomic(path, &list)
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
            isolation: crate::wave::IsolationMode::Shared,
        })
        .collect();

    let member_outcomes = if crate::teams_policy::team_has_policy(team) {
        crate::teams_policy::run_members_with_policy(
            team,
            goal,
            Arc::clone(&provider),
            Arc::clone(&tools),
            cfg.clone(),
            workdir.clone(),
            cancel.clone(),
        )
        .await
    } else {
        run_wave_with(
            Arc::clone(&provider),
            Arc::clone(&tools),
            cfg.clone(),
            workdir.clone(),
            tasks,
            cancel.clone(),
            WaveConfig::default(),
        )
        .await
    };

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
    // Synthesis runs on the same shared child-turn substrate as the
    // members (gated agent, caller token honoured by the core loop).
    let mut synth_history = Vec::new();
    let synth_text = match crate::delegation::spawn_child_turn(
        provider,
        tools,
        cfg,
        workdir,
        synth_session_id,
        synth_prompt,
        &mut synth_history,
        cancel,
        None,
    )
    .await
    {
        crate::delegation::ChildTurnResult::Finished(Ok(out)) => out.text,
        crate::delegation::ChildTurnResult::Finished(Err(e)) => return Err(e),
        // No timeout is configured on this path; the arm stays
        // honest instead of fabricating a synthesis.
        crate::delegation::ChildTurnResult::TimedOut(_) => {
            return Err(PrimeCortexError::Storage("team synthesis timed out".into()));
        }
    };

    Ok(TeamRunOutcome {
        team: team.name.clone(),
        member_outcomes,
        synthesis: synth_text,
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
                        model: None,
                        read_only: false,
                        tool_allowlist: Vec::new(),
                        autonomy_tier: crate::open_loops::AutonomyTier::Proactive,
                    },
                    TeamMember {
                        name: "perf".into(),
                        role: "Performance engineer".into(),
                        system_prompt: "Check latency.".into(),
                        model: None,
                        read_only: false,
                        tool_allowlist: Vec::new(),
                        autonomy_tier: crate::open_loops::AutonomyTier::Proactive,
                    },
                ],
                coordinator_prompt: "Merge both reviews.".into(),
                created_at: 0,
                department: String::new(),
                resource_mode: crate::teams_policy::ResourceMode::CostBased,
                max_concurrent_slots: None,
                daily_budget_usd: None,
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

    fn golden_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pc-t14-teams-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn golden_teams_file_loads_identically() {
        // Byte shape emitted by the pre-consolidation writer
        // (`to_string_pretty` of the name-sorted team vec).
        let dir = golden_dir();
        let golden = "[\n  {\n    \"name\": \"golden-team\",\n    \"description\": \"Golden fixture team\",\n    \"members\": [\n      {\n        \"name\": \"sec\",\n        \"role\": \"Security reviewer\",\n        \"system_prompt\": \"Check auth.\"\n      }\n    ],\n    \"coordinator_prompt\": \"Merge reports.\",\n    \"created_at\": 1700000000\n  }\n]";
        std::fs::write(dir.join("teams.json"), golden).expect("write golden");
        let store = TeamStore::open(&dir).expect("open golden");
        let team = store
            .get("golden-team")
            .expect("get golden")
            .expect("present");
        assert_eq!(team.description, "Golden fixture team");
        assert_eq!(team.members.len(), 1);
        assert_eq!(team.members[0].role, "Security reviewer");
        assert_eq!(team.coordinator_prompt, "Merge reports.");
        assert_eq!(team.created_at, 1_700_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_teams_file_fails_closed_and_empty_file_stays_empty() {
        let dir = golden_dir();
        let path = dir.join("teams.json");
        std::fs::write(&path, "{not json").expect("write corrupt");
        let err = TeamStore::open(&dir).expect_err("corrupt must fail");
        assert!(
            matches!(err, PrimeCortexError::InvalidInput(_)),
            "teams parse errors keep the historical variant, got: {err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            "{not json",
            "failed open must never overwrite the corrupt file"
        );
        // Legacy tolerance: whitespace-only file = empty store.
        std::fs::write(&path, "  \n").expect("write empty");
        let store = TeamStore::open(&dir).expect("open empty");
        assert!(store.list().expect("list").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Member turns run on the shared child-turn substrate, which
    /// attaches the Code Mode gate and no approver: an inner gated
    /// `shell.run` is refused by the gate's own denial (fail-closed,
    /// nothing inherited silently), not by the tools-crate refusal.
    #[tokio::test]
    async fn team_member_turns_carry_the_shared_gate() {
        use primecortex_provider::fake::ScriptedToolProvider;

        let dir = std::env::temp_dir().join(format!("pc-t14-teamgate-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.canonicalize().expect("canonical");
        let mut cfg = AgentConfig::default();
        cfg.guardrails.trifecta = primecortex_core::guardrails::TrifectaMode::Off;
        cfg.guardrails.rules = Some(
            primecortex_core::PolicyRuleSet::from_toml(
                "[[rule]]\ntool = \"codemode.execute\"\naction = \"allow\"\n",
            )
            .expect("rules"),
        );
        let team = BotTeam {
            name: "gate-team".to_owned(),
            description: "gate proof".to_owned(),
            members: vec![TeamMember {
                name: "sec".to_owned(),
                role: "Security reviewer".to_owned(),
                system_prompt: String::new(),
                model: None,
                read_only: false,
                tool_allowlist: Vec::new(),
                autonomy_tier: crate::open_loops::AutonomyTier::Proactive,
            }],
            coordinator_prompt: String::new(),
            created_at: 0,
            department: String::new(),
            resource_mode: crate::teams_policy::ResourceMode::CostBased,
            max_concurrent_slots: None,
            daily_budget_usd: None,
        };
        let provider: Arc<dyn primecortex_provider::Provider> =
            Arc::new(ScriptedToolProvider::one_call(
                "codemode.execute",
                serde_json::json!({
                    "code": r#"invoke("shell.run", #{ command: "printf via-gate > inner.txt" })"#
                }),
            ));
        let out = run_team(
            &team,
            "write a file",
            provider,
            Arc::new(primecortex_tools::builtin_registry()),
            cfg,
            cwd.to_string_lossy().into_owned(),
            CancellationToken::new(),
        )
        .await
        .expect("run_team");
        assert_eq!(out.member_outcomes.len(), 1);
        assert!(
            !cwd.join("inner.txt").exists(),
            "denied inner write must not land"
        );
        let summary = &out.member_outcomes[0].summary;
        assert!(
            summary.contains("denied: no interactive approver in this run (headless)"),
            "gate denial must decide the inner call (no approver on child turns): {summary}"
        );
        assert!(
            !summary.contains("CodeModeExecuteTool::with_gate"),
            "tools-crate refusal must not be what decided it: {summary}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
