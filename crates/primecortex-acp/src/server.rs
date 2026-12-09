//! Minimal ACP server facade over the core agent loop.
//!
//! Phase 1: newline-delimited JSON-RPC-ish method handling (`initialize`,
//! `session/new`, `prompt`) sufficient for Dirigent integration tests.
//! The full ACP spec surface (cancellation, permission round-trips,
//! filesystem read/write callbacks) lands in later waves.

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{Message, Result};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// In-process ACP server holding per-session histories.
pub struct AcpServer {
    agent: Arc<Agent>,
    cwd: String,
    histories: Mutex<HashMap<String, Vec<Message>>>,
}

impl AcpServer {
    /// Build a server from a configured provider + registry.
    #[must_use]
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: AgentConfig,
        cwd: impl Into<String>,
    ) -> Self {
        Self {
            agent: Arc::new(Agent::new(provider, tools, cfg)),
            cwd: cwd.into(),
            histories: Mutex::new(HashMap::new()),
        }
    }

    /// Handle one JSON-RPC request object; returns a JSON-RPC response object.
    pub async fn handle(&self, req: &serde_json::Value) -> serde_json::Value {
        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(serde_json::json!({}));
        let result = match method {
            "initialize" => Ok(serde_json::json!({
                "protocolVersion": 1,
                "agentInfo": {"name": "PrimeCortex", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"prompt": true, "tools": true, "approvals": true}
            })),
            "session/new" => {
                let sid = format!(
                    "pc-{}",
                    params
                        .get("sessionId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("default")
                );
                self.histories.lock().await.insert(sid.clone(), Vec::new());
                Ok(serde_json::json!({"sessionId": sid}))
            }
            "prompt" => self.prompt(&params).await,
            _ => Err(format!("method not found: {method}")),
        };
        match result {
            Ok(v) => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": v}),
            Err(e) => {
                serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": e}})
            }
        }
    }

    async fn prompt(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, String> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or("pc-default")
            .to_owned();
        let text = params
            .get("prompt")
            .and_then(|v| v.as_str())
            .or_else(|| params.pointer("/prompt/0/text").and_then(|v| v.as_str()))
            .unwrap_or("")
            .to_owned();
        let mut guard = self.histories.lock().await;
        let history = guard.entry(sid.clone()).or_default();
        let ctx = ToolContext {
            cwd: self.cwd.clone(),
            session_id: sid.clone(),
        };
        let out: Result<_> = self.agent.run_turn(history, text, &ctx).await;
        match out {
            Ok(o) => Ok(serde_json::json!({
                "sessionId": sid,
                "text": o.text,
                "toolsRun": o.tools_run,
                "finishedCleanly": o.finished_cleanly,
            })),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;

    #[tokio::test]
    async fn initialize_and_prompt_round_trip() {
        let server = AcpServer::new(
            Arc::new(FakeProvider::text_only("acp hello")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        );
        let init = server
            .handle(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
            .await;
        assert_eq!(
            init.pointer("/result/agentInfo/name")
                .and_then(|v| v.as_str()),
            Some("PrimeCortex")
        );
        let prompt = server
            .handle(&serde_json::json!({"jsonrpc":"2.0","id":2,"method":"prompt","params":{"sessionId":"s1","prompt":"hi"}}))
            .await;
        assert_eq!(
            prompt.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello")
        );
    }
}
