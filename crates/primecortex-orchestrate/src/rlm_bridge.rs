//! Real subagent bridge for `BridgedProgrammaticTool` (`rlm.spawn`, `rlm.send`,
//! `rlm.observe`, `rlm.list_agents` inside the Python REPL).

use async_trait::async_trait;
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_tools::{RlmSpawnBridge, ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Maximum RLM nesting depth: a session already containing four
/// `rlm-…` segments may not spawn further subagents.
pub const MAX_RLM_DEPTH: usize = 4;
/// Default per-spawn (and per-send) wall-clock bound.
pub const DEFAULT_RLM_SPAWN_TIMEOUT: Duration = Duration::from_secs(300);

/// Nesting depth encoded in a session id: the number of
/// `rlm-…` segments (`parent:rlm-<id>:rlm-<id>` → 2).
#[must_use]
pub fn rlm_session_depth(session_id: &str) -> usize {
    session_id
        .split(':')
        .filter(|seg| seg.starts_with("rlm-"))
        .count()
}

#[derive(Debug, Clone)]
struct SpawnedSubagent {
    id: String,
    kind: String,
    session_id: String,
    /// Owning (parent) session that spawned this subagent; list,
    /// send and observe are scoped to it.
    owner_session: String,
    depth: usize,
    persistent: bool,
    status: String,
    summary: String,
    history: Vec<Message>,
}

/// [`RlmSpawnBridge`] backed by real in-process [`Agent`] turns.
pub struct OrchestratedRlmBridge {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    agents: Mutex<HashMap<String, SpawnedSubagent>>,
    spawn_timeout: Duration,
    step_budget: Option<usize>,
}

impl OrchestratedRlmBridge {
    /// Construct a bridge using the given provider, tool registry, and config.
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, tools: Arc<ToolRegistry>, cfg: AgentConfig) -> Self {
        Self::with_limits(provider, tools, cfg, DEFAULT_RLM_SPAWN_TIMEOUT, None)
    }

    /// Construct a bridge with an explicit per-turn timeout and
    /// optional step budget (caps `guardrails.max_steps` per spawned
    /// turn; `None` keeps the configured agent budget).
    #[must_use]
    pub fn with_limits(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: AgentConfig,
        spawn_timeout: Duration,
        step_budget: Option<usize>,
    ) -> Self {
        Self {
            provider,
            tools,
            cfg,
            agents: Mutex::new(HashMap::new()),
            spawn_timeout,
            step_budget,
        }
    }

    /// Agent config for one spawned turn, with the step budget applied.
    fn turn_cfg(&self) -> AgentConfig {
        let mut cfg = self.cfg.clone();
        if let Some(max) = self.step_budget {
            cfg.guardrails.max_steps = cfg.guardrails.max_steps.min(max.max(1));
        }
        cfg
    }
}

#[async_trait]
impl RlmSpawnBridge for OrchestratedRlmBridge {
    async fn spawn(
        &self,
        ctx: &ToolContext,
        kind: &str,
        task: &str,
        persistent: bool,
    ) -> std::result::Result<serde_json::Value, String> {
        let parent_depth = rlm_session_depth(&ctx.session_id);
        if parent_depth >= MAX_RLM_DEPTH {
            return Err(format!(
                "rlm.spawn depth limit reached (session depth {parent_depth} >= {MAX_RLM_DEPTH})"
            ));
        }
        let agent_id = format!("rlm-{}", uuid::Uuid::new_v4());
        let child_session = format!("{}:{}", ctx.session_id, agent_id);
        let prompt = if kind.trim().is_empty() {
            task.to_owned()
        } else {
            format!("[Role: {}]\n{}", kind.trim(), task)
        };
        let mut history = Vec::new();
        // Shared child-turn substrate: gated agent + per-spawn timeout.
        let out = match crate::delegation::spawn_child_turn(
            Arc::clone(&self.provider),
            Arc::clone(&self.tools),
            self.turn_cfg(),
            ctx.cwd.clone(),
            child_session.clone(),
            prompt,
            &mut history,
            CancellationToken::new(),
            Some(self.spawn_timeout),
        )
        .await
        {
            crate::delegation::ChildTurnResult::Finished(Ok(out)) => out,
            crate::delegation::ChildTurnResult::Finished(Err(e)) => {
                return Err(format!("rlm.spawn child failed: {e}"));
            }
            crate::delegation::ChildTurnResult::TimedOut(_) => {
                return Err(format!(
                    "rlm.spawn timed out after {:?} (per-spawn timeout)",
                    self.spawn_timeout
                ));
            }
        };
        let status = out.stop_reason().to_owned();
        let summary = out.text.clone();
        let depth = parent_depth + 1;
        let state = SpawnedSubagent {
            id: agent_id.clone(),
            kind: kind.to_owned(),
            session_id: child_session,
            owner_session: ctx.session_id.clone(),
            depth,
            persistent,
            status: status.clone(),
            summary: summary.clone(),
            history: if persistent { history } else { Vec::new() },
        };
        self.agents.lock().await.insert(agent_id.clone(), state);
        Ok(serde_json::json!({
            "agent_id": agent_id,
            "kind": kind,
            "persistent": persistent,
            "depth": depth,
            "status": status,
            "summary": summary,
        }))
    }

    async fn send(
        &self,
        ctx: &ToolContext,
        agent_id: &str,
        message: &str,
    ) -> std::result::Result<serde_json::Value, String> {
        let mut state = {
            let guard = self.agents.lock().await;
            guard
                .get(agent_id)
                .cloned()
                .ok_or_else(|| format!("unknown subagent `{agent_id}`"))?
        };
        if !state.persistent {
            return Err(format!("subagent `{agent_id}` is not persistent"));
        }
        if state.owner_session != ctx.session_id {
            return Err(format!(
                "subagent `{agent_id}` belongs to a different session"
            ));
        }
        // Shared child-turn substrate on the persistent history.
        let out = match crate::delegation::spawn_child_turn(
            Arc::clone(&self.provider),
            Arc::clone(&self.tools),
            self.turn_cfg(),
            ctx.cwd.clone(),
            state.session_id.clone(),
            message.to_owned(),
            &mut state.history,
            CancellationToken::new(),
            Some(self.spawn_timeout),
        )
        .await
        {
            crate::delegation::ChildTurnResult::Finished(Ok(out)) => out,
            crate::delegation::ChildTurnResult::Finished(Err(e)) => {
                return Err(format!("rlm.send failed: {e}"));
            }
            crate::delegation::ChildTurnResult::TimedOut(_) => {
                return Err(format!("rlm.send timed out after {:?}", self.spawn_timeout));
            }
        };
        state.status = out.stop_reason().to_owned();
        state.summary = out.text.clone();
        let result = serde_json::json!({
            "agent_id": state.id,
            "status": state.status,
            "summary": state.summary,
        });
        self.agents.lock().await.insert(agent_id.to_owned(), state);
        Ok(result)
    }

    async fn observe(
        &self,
        ctx: &ToolContext,
        agent_id: &str,
    ) -> std::result::Result<serde_json::Value, String> {
        let guard = self.agents.lock().await;
        let state = guard
            .get(agent_id)
            .ok_or_else(|| format!("unknown subagent `{agent_id}`"))?;
        if state.owner_session != ctx.session_id {
            return Err(format!(
                "subagent `{agent_id}` belongs to a different session"
            ));
        }
        Ok(serde_json::json!({
            "agent_id": state.id,
            "kind": state.kind,
            "persistent": state.persistent,
            "depth": state.depth,
            "status": state.status,
            "messages": state.history.len(),
            "summary": state.summary,
        }))
    }

    async fn list_agents(
        &self,
        ctx: &ToolContext,
    ) -> std::result::Result<serde_json::Value, String> {
        let guard = self.agents.lock().await;
        let items: Vec<serde_json::Value> = guard
            .values()
            .filter(|s| s.owner_session == ctx.session_id)
            .map(|s| {
                serde_json::json!({
                    "agent_id": s.id,
                    "kind": s.kind,
                    "persistent": s.persistent,
                    "depth": s.depth,
                    "status": s.status,
                })
            })
            .collect();
        Ok(serde_json::json!({ "agents": items, "count": items.len() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;

    #[tokio::test]
    async fn orchestrated_bridge_spawns_and_continues_persistent_subagent() {
        let bridge = OrchestratedRlmBridge::new(
            Arc::new(FakeProvider::text_only("child reply")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "parent-1".into(),
        };
        let spawned = bridge
            .spawn(&ctx, "researcher", "Find symbols", true)
            .await
            .expect("spawn");
        let id = spawned["agent_id"].as_str().unwrap().to_owned();
        assert_eq!(spawned["summary"], serde_json::json!("child reply"));

        let sent = bridge.send(&ctx, &id, "Follow up").await.expect("send");
        assert_eq!(sent["summary"], serde_json::json!("child reply"));

        let obs = bridge.observe(&ctx, &id).await.expect("observe");
        assert!(obs["messages"].as_u64().unwrap() >= 4);

        let list = bridge.list_agents(&ctx).await.expect("list");
        assert_eq!(list["count"], serde_json::json!(1));
        // Full UUID ids (not the old 8-hex truncation).
        let id_str = id.as_str();
        assert_eq!(id_str.len(), "rlm-".len() + 36, "full uuid: {id_str}");
    }

    #[tokio::test]
    async fn rlm_depth_limit_and_session_scoping() {
        let bridge = OrchestratedRlmBridge::new(
            Arc::new(FakeProvider::text_only("child reply")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
        );
        let ctx_a = ToolContext {
            cwd: "/tmp".into(),
            session_id: "session-a".into(),
        };
        let spawned = bridge
            .spawn(&ctx_a, "researcher", "task", true)
            .await
            .expect("spawn");
        let id = spawned["agent_id"].as_str().expect("id").to_owned();

        // Another session neither sees nor can drive the subagent.
        let ctx_b = ToolContext {
            cwd: "/tmp".into(),
            session_id: "session-b".into(),
        };
        let list_b = bridge.list_agents(&ctx_b).await.expect("list b");
        assert_eq!(list_b["count"], serde_json::json!(0));
        assert!(bridge.send(&ctx_b, &id, "hijack").await.is_err());
        assert!(bridge.observe(&ctx_b, &id).await.is_err());

        // Depth limit: a session id already at MAX depth may not spawn.
        let deep_ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s:rlm-a:rlm-b:rlm-c:rlm-d".into(),
        };
        assert_eq!(rlm_session_depth(&deep_ctx.session_id), MAX_RLM_DEPTH);
        let err = bridge
            .spawn(&deep_ctx, "x", "too deep", true)
            .await
            .expect_err("depth limit");
        assert!(err.contains("depth limit"), "{err}");
    }

    #[tokio::test]
    async fn rlm_spawn_timeout_bounds_hanging_child() {
        use primecortex_provider::ProviderEvent;

        struct Hanging;
        #[async_trait::async_trait]
        impl primecortex_provider::Provider for Hanging {
            fn slug(&self) -> &str {
                "hanging"
            }
            fn default_model(&self) -> &str {
                "hanging-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send,
                    >,
                >,
            > {
                Ok(Box::pin(futures::stream::pending()))
            }
        }

        let bridge = OrchestratedRlmBridge::with_limits(
            Arc::new(Hanging),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            std::time::Duration::from_millis(50),
            Some(3),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "parent-1".into(),
        };
        let err = bridge
            .spawn(&ctx, "researcher", "hang", true)
            .await
            .expect_err("hanging child must time out");
        assert!(err.contains("timed out"), "{err}");
    }
}
