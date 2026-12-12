//! Real subagent bridge for `BridgedProgrammaticTool` (`rlm.spawn`, `rlm.send`,
//! `rlm.observe`, `rlm.list_agents` inside the Python REPL).

use async_trait::async_trait;
use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{RlmSpawnBridge, ToolContext, ToolRegistry};
use primecortex_types::Message;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
struct SpawnedSubagent {
    id: String,
    kind: String,
    session_id: String,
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
}

impl OrchestratedRlmBridge {
    /// Construct a bridge using the given provider, tool registry, and config.
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, tools: Arc<ToolRegistry>, cfg: AgentConfig) -> Self {
        Self {
            provider,
            tools,
            cfg,
            agents: Mutex::new(HashMap::new()),
        }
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
        let agent_id = format!("rlm-{}", &uuid::Uuid::new_v4().to_string()[..8]);
        let child_session = format!("{}:{}", ctx.session_id, agent_id);
        let child_ctx = ToolContext {
            cwd: ctx.cwd.clone(),
            session_id: child_session.clone(),
        };
        let prompt = if kind.trim().is_empty() {
            task.to_owned()
        } else {
            format!("[Role: {}]\n{}", kind.trim(), task)
        };
        let mut history = Vec::new();
        let agent = Agent::new(
            Arc::clone(&self.provider),
            Arc::clone(&self.tools),
            self.cfg.clone(),
        );
        let out = agent
            .run_turn(&mut history, prompt, &child_ctx)
            .await
            .map_err(|e| format!("rlm.spawn child failed: {e}"))?;
        let status = out.stop_reason().to_owned();
        let summary = out.text.clone();
        let state = SpawnedSubagent {
            id: agent_id.clone(),
            kind: kind.to_owned(),
            session_id: child_session,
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
        let child_ctx = ToolContext {
            cwd: ctx.cwd.clone(),
            session_id: state.session_id.clone(),
        };
        let agent = Agent::new(
            Arc::clone(&self.provider),
            Arc::clone(&self.tools),
            self.cfg.clone(),
        );
        let out = agent
            .run_turn(&mut state.history, message.to_owned(), &child_ctx)
            .await
            .map_err(|e| format!("rlm.send failed: {e}"))?;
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
        _ctx: &ToolContext,
        agent_id: &str,
    ) -> std::result::Result<serde_json::Value, String> {
        let guard = self.agents.lock().await;
        let state = guard
            .get(agent_id)
            .ok_or_else(|| format!("unknown subagent `{agent_id}`"))?;
        Ok(serde_json::json!({
            "agent_id": state.id,
            "kind": state.kind,
            "persistent": state.persistent,
            "status": state.status,
            "messages": state.history.len(),
            "summary": state.summary,
        }))
    }

    async fn list_agents(
        &self,
        _ctx: &ToolContext,
    ) -> std::result::Result<serde_json::Value, String> {
        let guard = self.agents.lock().await;
        let items: Vec<serde_json::Value> = guard
            .values()
            .map(|s| {
                serde_json::json!({
                    "agent_id": s.id,
                    "kind": s.kind,
                    "persistent": s.persistent,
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
    }
}
