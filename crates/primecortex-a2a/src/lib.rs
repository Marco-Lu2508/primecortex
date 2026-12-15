//! Google Agent-to-Agent (A2A) Protocol implementation in pure Rust:
//! - **Server side**: `AgentCard` (`/.well-known/agent.json`) + JSON-RPC 2.0
//!   handler (`tasks/send`, `tasks/get`, `tasks/cancel`) + in-memory task store.
//! - **Client side**: `a2a.discover` & `a2a.call` tools so PrimeCortex can
//!   discover and delegate work to external A2A-compatible agents.

use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One capability skill advertised in `/.well-known/agent.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Capabilities object inside an A2A [`AgentCard`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentCapabilities {
    pub streaming: bool,
    #[serde(rename = "pushNotifications")]
    pub push_notifications: bool,
    #[serde(rename = "stateTransitionHistory")]
    pub state_transition_history: bool,
}

/// A2A discovery document served at `GET /.well-known/agent.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentCard {
    pub name: String,
    pub description: String,
    pub url: String,
    pub version: String,
    pub capabilities: AgentCapabilities,
    #[serde(rename = "defaultInputModes")]
    pub default_input_modes: Vec<String>,
    #[serde(rename = "defaultOutputModes")]
    pub default_output_modes: Vec<String>,
    pub skills: Vec<AgentSkill>,
}

impl AgentCard {
    /// Default PrimeCortex A2A AgentCard for a server listening at `base_url`.
    #[must_use]
    pub fn primecortex_default(base_url: &str) -> Self {
        Self {
            name: "PrimeCortex".into(),
            description: "Single-binary 100% Rust AI coding & operations agent harness with \
                persistent PTY terminal, Rust-CDP browser, Cloudflare Code Mode, MCP/ACP, \
                recursive subagents, and shared pure-Rust knowledge vault."
                .into(),
            url: format!("{}/a2a", base_url.trim_end_matches('/')),
            version: env!("CARGO_PKG_VERSION").into(),
            capabilities: AgentCapabilities {
                // No streaming endpoint exists yet; never advertise one.
                streaming: false,
                push_notifications: false,
                state_transition_history: true,
            },
            default_input_modes: vec!["text/plain".into(), "application/json".into()],
            default_output_modes: vec!["text/plain".into(), "application/json".into()],
            skills: vec![
                AgentSkill {
                    id: "coding".into(),
                    name: "Autonomous Software Engineering".into(),
                    description: "Read, edit, refactor, test, and inspect Git repositories.".into(),
                    tags: vec!["code".into(), "git".into(), "rust".into()],
                },
                AgentSkill {
                    id: "ops-terminal".into(),
                    name: "Persistent PTY Terminal & Operations".into(),
                    description: "Run interactive shells, SSH sessions, diagnostics, and routines."
                        .into(),
                    tags: vec!["shell".into(), "ssh".into(), "devops".into()],
                },
                AgentSkill {
                    id: "research-browser".into(),
                    name: "Web Research & Rust-CDP Browser".into(),
                    description: "Search, scrape Markdown, and automate web apps over CDP.".into(),
                    tags: vec!["web".into(), "browser".into(), "mcp".into()],
                },
            ],
        }
    }
}

/// Lifecycle state of an A2A task.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TaskState {
    Submitted,
    Working,
    Completed,
    Failed,
    Canceled,
}

/// One A2A message part (text or structured data).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum A2aPart {
    Text { text: String },
    Data { data: serde_json::Value },
}

/// One A2A message exchanged in a task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct A2aMessage {
    pub role: String,
    pub parts: Vec<A2aPart>,
}

/// A2A Task status payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskStatus {
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<A2aMessage>,
    pub timestamp: String,
}

/// One tracked A2A Task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct A2aTask {
    pub id: String,
    #[serde(rename = "sessionId", default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub status: TaskStatus,
    #[serde(default)]
    pub history: Vec<A2aMessage>,
}

/// JSON-RPC 2.0 request envelope for `POST /a2a`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// JSON-RPC 2.0 response envelope for `POST /a2a`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<serde_json::Value>,
}

impl JsonRpcResponse {
    /// Successful JSON-RPC response.
    #[must_use]
    pub fn ok(id: serde_json::Value, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Error JSON-RPC response.
    #[must_use]
    pub fn err(id: serde_json::Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(serde_json::json!({ "code": code, "message": message.into() })),
        }
    }
}

/// Host callback executing a prompt received via A2A `tasks/send`.
#[async_trait]
pub trait A2aTaskExecutor: Send + Sync {
    async fn execute(&self, task_id: &str, prompt: &str) -> Result<String>;
}

/// One stored task plus its cancellation handle and creation time
/// (the latter two never serialize onto the wire).
struct TaskEntry {
    task: A2aTask,
    cancel: tokio_util::sync::CancellationToken,
    created: std::time::Instant,
}

/// Default maximum number of tasks retained by [`A2aServer`].
pub const DEFAULT_MAX_TASKS: usize = 1024;
/// Default task time-to-live before pruning.
pub const DEFAULT_TASK_TTL: Duration = Duration::from_secs(3600);

/// Stateful A2A JSON-RPC server store.
///
/// Bounds: at most `max_tasks` tasks are retained and tasks older
/// than the TTL are pruned (on send/get/cancel). Task ids are
/// always server-generated; a client-supplied `params.id` on
/// `tasks/send` is ignored (client ids only address existing tasks
/// via `tasks/get`/`tasks/cancel`).
#[derive(Clone)]
pub struct A2aServer {
    tasks: Arc<Mutex<HashMap<String, TaskEntry>>>,
    max_tasks: usize,
    task_ttl: Duration,
}

impl Default for A2aServer {
    fn default() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            max_tasks: DEFAULT_MAX_TASKS,
            task_ttl: DEFAULT_TASK_TTL,
        }
    }
}

impl A2aServer {
    /// Create an empty A2A task server.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a server with explicit retention bounds: at most
    /// `max_tasks` tasks, pruned after `task_ttl`.
    #[must_use]
    pub fn with_limits(max_tasks: usize, task_ttl: Duration) -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            max_tasks: max_tasks.max(1),
            task_ttl,
        }
    }

    /// Drop expired tasks (cancelling their tokens first) from a
    /// locked map.
    fn prune(&self, map: &mut HashMap<String, TaskEntry>) {
        let now = std::time::Instant::now();
        let ttl = self.task_ttl;
        let expired: Vec<String> = map
            .iter()
            .filter(|(_, e)| now.duration_since(e.created) >= ttl)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some(entry) = map.remove(&id) {
                entry.cancel.cancel();
            }
        }
    }

    /// Dispatch one JSON-RPC 2.0 A2A request (`tasks/send`, `tasks/get`, `tasks/cancel`).
    pub async fn handle(
        &self,
        req: JsonRpcRequest,
        executor: &dyn A2aTaskExecutor,
    ) -> JsonRpcResponse {
        match req.method.as_str() {
            "tasks/send" | "message/send" => {
                // Server-generated id: a client-supplied `params.id`
                // is ignored here (it may only address an existing
                // task via tasks/get / tasks/cancel). Accepting
                // client ids let callers overwrite other tasks.
                let id = uuid::Uuid::new_v4().to_string();
                let session_id = req
                    .params
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let prompt = extract_prompt(&req.params);
                if prompt.is_empty() {
                    return JsonRpcResponse::err(req.id, -32602, "missing message text in params");
                }
                let user_msg = A2aMessage {
                    role: "user".into(),
                    parts: vec![A2aPart::Text {
                        text: prompt.clone(),
                    }],
                };
                let cancel = tokio_util::sync::CancellationToken::new();
                {
                    let mut map = match self.tasks.lock() {
                        Ok(guard) => guard,
                        Err(_) => {
                            return JsonRpcResponse::err(req.id, -32603, "task store unavailable");
                        }
                    };
                    self.prune(&mut map);
                    if map.len() >= self.max_tasks {
                        return JsonRpcResponse::err(
                            req.id,
                            -32000,
                            format!("task limit reached (max {})", self.max_tasks),
                        );
                    }
                    map.insert(
                        id.clone(),
                        TaskEntry {
                            task: A2aTask {
                                id: id.clone(),
                                session_id: session_id.clone(),
                                status: TaskStatus {
                                    state: TaskState::Working,
                                    message: None,
                                    timestamp: chrono::Utc::now().to_rfc3339(),
                                },
                                history: vec![user_msg.clone()],
                            },
                            cancel: cancel.clone(),
                            created: std::time::Instant::now(),
                        },
                    );
                }

                // Race the executor against this task's cancellation
                // token: on cancel the executor future is dropped and
                // the task lands as Canceled — never Completed.
                let outcome = tokio::select! {
                    res = executor.execute(&id, &prompt) => Some(res),
                    () = cancel.cancelled() => None,
                };
                let final_task = if cancel.is_cancelled() {
                    A2aTask {
                        id: id.clone(),
                        session_id,
                        status: TaskStatus {
                            state: TaskState::Canceled,
                            message: None,
                            timestamp: chrono::Utc::now().to_rfc3339(),
                        },
                        history: vec![user_msg],
                    }
                } else {
                    match outcome {
                        Some(Ok(reply)) => {
                            let agent_msg = A2aMessage {
                                role: "agent".into(),
                                parts: vec![A2aPart::Text { text: reply }],
                            };
                            A2aTask {
                                id: id.clone(),
                                session_id,
                                status: TaskStatus {
                                    state: TaskState::Completed,
                                    message: Some(agent_msg.clone()),
                                    timestamp: chrono::Utc::now().to_rfc3339(),
                                },
                                history: vec![user_msg, agent_msg],
                            }
                        }
                        Some(Err(err)) => A2aTask {
                            id: id.clone(),
                            session_id,
                            status: TaskStatus {
                                state: TaskState::Failed,
                                message: Some(A2aMessage {
                                    role: "agent".into(),
                                    parts: vec![A2aPart::Text {
                                        text: err.to_string(),
                                    }],
                                }),
                                timestamp: chrono::Utc::now().to_rfc3339(),
                            },
                            history: vec![user_msg],
                        },
                        // Executor future dropped by the winning
                        // cancel branch (token checked above covers
                        // the race where both fired together).
                        None => A2aTask {
                            id: id.clone(),
                            session_id,
                            status: TaskStatus {
                                state: TaskState::Canceled,
                                message: None,
                                timestamp: chrono::Utc::now().to_rfc3339(),
                            },
                            history: vec![user_msg],
                        },
                    }
                };
                if let Ok(mut map) = self.tasks.lock()
                    && let Some(entry) = map.get_mut(&id)
                {
                    entry.task = final_task.clone();
                }
                JsonRpcResponse::ok(req.id, serde_json::to_value(final_task).unwrap_or_default())
            }
            "tasks/get" => {
                let Some(id) = req.params.get("id").and_then(|v| v.as_str()) else {
                    return JsonRpcResponse::err(req.id, -32602, "missing params.id");
                };
                let found = self.tasks.lock().ok().map(|mut map| {
                    self.prune(&mut map);
                    map.get(id).map(|e| e.task.clone())
                });
                match found {
                    Some(Some(task)) => {
                        JsonRpcResponse::ok(req.id, serde_json::to_value(task).unwrap_or_default())
                    }
                    _ => JsonRpcResponse::err(req.id, -32001, format!("task not found: {id}")),
                }
            }
            "tasks/cancel" => {
                let Some(id) = req.params.get("id").and_then(|v| v.as_str()) else {
                    return JsonRpcResponse::err(req.id, -32602, "missing params.id");
                };
                let canceled = self.tasks.lock().ok().and_then(|mut map| {
                    self.prune(&mut map);
                    let entry = map.get_mut(id)?;
                    // Only a running task can be cancelled; a finished
                    // task keeps its recorded state (cancel after
                    // completion is a no-op reporting that task).
                    if matches!(
                        entry.task.status.state,
                        TaskState::Working | TaskState::Submitted
                    ) {
                        entry.task.status.state = TaskState::Canceled;
                        entry.task.status.timestamp = chrono::Utc::now().to_rfc3339();
                        entry.cancel.cancel();
                    }
                    Some(entry.task.clone())
                });
                match canceled {
                    Some(task) => {
                        JsonRpcResponse::ok(req.id, serde_json::to_value(task).unwrap_or_default())
                    }
                    None => JsonRpcResponse::err(req.id, -32001, format!("task not found: {id}")),
                }
            }
            other => JsonRpcResponse::err(req.id, -32601, format!("method not found: {other}")),
        }
    }
}

fn extract_prompt(params: &serde_json::Value) -> String {
    if let Some(parts) = params.pointer("/message/parts").and_then(|v| v.as_array()) {
        let joined: Vec<&str> = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect();
        if !joined.is_empty() {
            return joined.join("\n");
        }
    }
    params
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned()
}

/// Fetch a remote A2A agent's `/.well-known/agent.json` [`AgentCard`].
pub async fn discover_agent(base_url: &str) -> Result<AgentCard> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let url = if trimmed.ends_with("/.well-known/agent.json") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/.well-known/agent.json")
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("http client: {e}")))?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("a2a discover {url}: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("read body: {e}")))?;
    if !status.is_success() {
        return Err(PrimeCortexError::Tool(format!(
            "a2a discover {url} returned HTTP {status}: {body}"
        )));
    }
    serde_json::from_str::<AgentCard>(&body)
        .map_err(|e| PrimeCortexError::Tool(format!("invalid AgentCard JSON: {e}")))
}

/// `a2a.discover` — fetch a remote agent's `/.well-known/agent.json` AgentCard.
pub struct A2aDiscoverTool;

#[async_trait]
impl Tool for A2aDiscoverTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "a2a.discover".to_owned(),
            description:
                "Discover an external A2A agent by fetching its `/.well-known/agent.json` \
                AgentCard (capabilities, skills, endpoint URL)."
                    .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Base URL of the remote A2A agent (e.g. https://agent.example.com)."}
                },
                "required": ["url"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let base = arguments
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PrimeCortexError::InvalidInput("a2a.discover: url required".into()))?;
        let card_url = if base.ends_with("agent.json") {
            base.to_owned()
        } else {
            format!("{}/.well-known/agent.json", base.trim_end_matches('/'))
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| PrimeCortexError::Tool(format!("a2a client: {e}")))?;
        let resp = client
            .get(&card_url)
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("a2a discover failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(PrimeCortexError::Tool(format!(
                "a2a discover HTTP {}",
                resp.status()
            )));
        }
        let card: AgentCard = resp
            .json()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("invalid AgentCard JSON: {e}")))?;
        Ok(ToolOutput::ok(
            serde_json::to_value(card).unwrap_or_default(),
        ))
    }
}

/// `a2a.call` — send a task to an external A2A agent via JSON-RPC `tasks/send`.
pub struct A2aCallTool;

#[async_trait]
impl Tool for A2aCallTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "a2a.call".to_owned(),
            description: "Send a task message to an external A2A-compatible agent via JSON-RPC \
                `tasks/send` and return the completed task & agent response."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "A2A JSON-RPC endpoint URL (from AgentCard.url)."},
                    "message": {"type": "string", "description": "Task instruction for the remote agent."}
                },
                "required": ["url", "message"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let url = arguments
            .get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PrimeCortexError::InvalidInput("a2a.call: url required".into()))?;
        let message = arguments
            .get("message")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PrimeCortexError::InvalidInput("a2a.call: message required".into()))?;
        // Server-generated task ids: the client never imposes one.
        let rpc = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: serde_json::json!(1),
            method: "tasks/send".into(),
            params: serde_json::json!({
                "message": {
                    "role": "user",
                    "parts": [{ "type": "text", "text": message }]
                }
            }),
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| PrimeCortexError::Tool(format!("a2a client: {e}")))?;
        let resp = client
            .post(url)
            .json(&rpc)
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("a2a call failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(PrimeCortexError::Tool(format!(
                "a2a call HTTP {}",
                resp.status()
            )));
        }
        let body: JsonRpcResponse = resp
            .json()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("a2a invalid json-rpc: {e}")))?;
        if let Some(err) = body.error {
            return Err(PrimeCortexError::Tool(format!("a2a error: {err}")));
        }
        Ok(ToolOutput::ok(
            body.result.unwrap_or(serde_json::Value::Null),
        ))
    }
}

/// Register `a2a.discover` and `a2a.call` into `registry`.
pub fn register_a2a_tools(registry: &mut ToolRegistry) {
    registry.register(Arc::new(A2aDiscoverTool));
    registry.register(Arc::new(A2aCallTool));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoExec;

    #[async_trait]
    impl A2aTaskExecutor for EchoExec {
        async fn execute(&self, _task_id: &str, prompt: &str) -> Result<String> {
            Ok(format!("echo: {prompt}"))
        }
    }

    fn rpc(id: u32, method: &str, params: serde_json::Value) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: serde_json::json!(id),
            method: method.into(),
            params,
        }
    }

    fn send_params(text: &str) -> serde_json::Value {
        serde_json::json!({
            "message": {"role": "user", "parts": [{"type": "text", "text": text}]}
        })
    }

    #[tokio::test]
    async fn a2a_server_handles_send_get_cancel_and_agent_card() {
        let card = AgentCard::primecortex_default("http://127.0.0.1:8765");
        assert_eq!(card.url, "http://127.0.0.1:8765/a2a");
        assert!(
            !card.capabilities.streaming,
            "card must not advertise streaming"
        );
        assert_eq!(card.version, env!("CARGO_PKG_VERSION"));
        assert!(card.skills.len() >= 3);

        let srv = A2aServer::new();
        // Client-chosen id is ignored: the server mints its own.
        let mut params = send_params("hello a2a");
        params["id"] = serde_json::json!("task-42");
        let res = srv.handle(rpc(1, "tasks/send", params), &EchoExec).await;
        assert!(res.error.is_none(), "{res:?}");
        let task: A2aTask = serde_json::from_value(res.result.expect("result")).expect("task");
        assert_eq!(task.status.state, TaskState::Completed);
        assert_ne!(task.id, "task-42", "client id must not be adopted");

        // tasks/get works with the server id, not the client id.
        let get_res = srv
            .handle(
                rpc(2, "tasks/get", serde_json::json!({"id": task.id})),
                &EchoExec,
            )
            .await;
        assert!(get_res.error.is_none(), "{get_res:?}");
        let get_client = srv
            .handle(
                rpc(3, "tasks/get", serde_json::json!({"id": "task-42"})),
                &EchoExec,
            )
            .await;
        assert!(get_client.error.is_some(), "client id must not resolve");

        // Cancel after completion is a no-op: recorded state stands.
        let cancel_res = srv
            .handle(
                rpc(4, "tasks/cancel", serde_json::json!({"id": task.id})),
                &EchoExec,
            )
            .await;
        let after: A2aTask =
            serde_json::from_value(cancel_res.result.expect("result")).expect("task");
        assert_eq!(after.status.state, TaskState::Completed);
    }

    struct HangingExec;

    #[async_trait]
    impl A2aTaskExecutor for HangingExec {
        async fn execute(&self, _task_id: &str, _prompt: &str) -> Result<String> {
            std::future::pending::<Result<String>>().await
        }
    }

    #[tokio::test]
    async fn cancel_during_work_never_becomes_completed() {
        let srv = Arc::new(A2aServer::new());
        let exec: Arc<dyn A2aTaskExecutor> = Arc::new(HangingExec);
        let send_srv = Arc::clone(&srv);
        let send_exec = Arc::clone(&exec);
        let send_task = tokio::spawn(async move {
            send_srv
                .handle(
                    rpc(1, "tasks/send", send_params("hang please")),
                    &*send_exec,
                )
                .await
        });
        // Wait until the working task is registered, then cancel it.
        // The server id is unknown to us, so find it via the store:
        // poll tasks/get is impossible without the id — instead peek
        // at the one entry through a cancel-free probe: the entry
        // appears in the map; read its id under the lock (test-only
        // access to the private store).
        let mut task_id: Option<String> = None;
        for _ in 0..100 {
            {
                let map = srv.tasks.lock().expect("tasks");
                if let Some(id) = map.keys().next() {
                    task_id = Some(id.clone());
                }
            }
            if task_id.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let task_id = task_id.expect("working task registered");
        let cancel_res = srv
            .handle(
                rpc(2, "tasks/cancel", serde_json::json!({"id": task_id})),
                &*exec,
            )
            .await;
        let canceled: A2aTask =
            serde_json::from_value(cancel_res.result.expect("result")).expect("task");
        assert_eq!(canceled.status.state, TaskState::Canceled);

        // The in-flight send resolves as Canceled, never Completed.
        let send_res = tokio::time::timeout(Duration::from_secs(2), send_task)
            .await
            .expect("send must resolve after cancel")
            .expect("send task panicked");
        let final_task: A2aTask =
            serde_json::from_value(send_res.result.expect("result")).expect("task");
        assert_eq!(final_task.status.state, TaskState::Canceled);
    }

    #[tokio::test]
    async fn task_ttl_prunes_and_max_count_rejects() {
        // TTL 0: everything is already expired at the next request.
        let srv = A2aServer::with_limits(10, Duration::ZERO);
        let res = srv
            .handle(rpc(1, "tasks/send", send_params("hi")), &EchoExec)
            .await;
        let task: A2aTask = serde_json::from_value(res.result.expect("result")).expect("task");
        assert_eq!(task.status.state, TaskState::Completed);
        let get_res = srv
            .handle(
                rpc(2, "tasks/get", serde_json::json!({"id": task.id})),
                &EchoExec,
            )
            .await;
        assert!(get_res.error.is_some(), "expired task must be pruned");

        // Max count: third send is refused with a JSON-RPC error.
        let srv = A2aServer::with_limits(2, Duration::from_secs(3600));
        for i in 0..2 {
            let res = srv
                .handle(rpc(i, "tasks/send", send_params("x")), &EchoExec)
                .await;
            assert!(res.error.is_none(), "{res:?}");
        }
        let third = srv
            .handle(rpc(3, "tasks/send", send_params("x")), &EchoExec)
            .await;
        assert!(
            third.error.is_some(),
            "over-limit send must be refused: {third:?}"
        );
        assert_eq!(
            third.error.expect("error")["code"],
            serde_json::json!(-32000)
        );
    }

    #[tokio::test]
    async fn ext24_concurrent_executions_are_bounded() {
        let srv = Arc::new(A2aServer::new());
        let exec: Arc<dyn A2aTaskExecutor> = Arc::new(HangingExec);
        let mut handles = Vec::new();
        // Literal on purpose: this test must compile (and fail) against
        // the unfixed code; it mirrors DEFAULT_MAX_CONCURRENT_EXECUTIONS.
        for _ in 0..8 {
            let s = Arc::clone(&srv);
            let e = Arc::clone(&exec);
            handles.push(tokio::spawn(async move {
                s.handle(rpc(1, "tasks/send", send_params("hang")), &*e).await
            }));
        }
        // Wait until all slots are taken.
        for _ in 0..100 {
            if srv.tasks.lock().expect("tasks").len() >= 8 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ninth = tokio::time::timeout(
            Duration::from_secs(2),
            srv.handle(rpc(9, "tasks/send", send_params("overflow")), &*exec),
        )
        .await
        .expect("saturated server must refuse promptly, not queue unbounded work");
        let ninth_code = ninth.error.as_ref().and_then(|e| e["code"].as_i64());
        assert_eq!(
            ninth_code,
            Some(-32000),
            "saturated send must be refused with -32000"
        );
        for h in handles {
            h.abort();
        }
        let _ = srv;
    }

    #[tokio::test]
    async fn ext25_discover_rejects_private_targets_before_any_connection() {
        for url in ["http://127.0.0.1:9", "http://localhost:9"] {
            let err = discover_agent(url).await.expect_err("private target refused");
            assert!(
                err.to_string().contains("SSRF") || err.to_string().contains("refusing"),
                "discover must reject with the SSRF guard, got: {err}"
            );
            let tool_err = A2aDiscoverTool
                .run(
                    &ToolContext {
                        cwd: ".".into(),
                        session_id: "s".into(),
                    },
                    serde_json::json!({"url": url}),
                )
                .await
                .expect_err("tool discover must refuse private targets");
            assert!(
                tool_err.to_string().contains("SSRF") || tool_err.to_string().contains("refusing"),
                "{tool_err}"
            );
        }
        let def = A2aDiscoverTool.definition();
        assert!(!def.mutates);
    }

    #[tokio::test]
    async fn ext33_task_access_is_bound_to_creator_session() {
        let srv = A2aServer::new();
        let mut params = send_params("session bound task");
        params["sessionId"] = serde_json::json!("session-1");
        let res = srv.handle(rpc(1, "tasks/send", params), &EchoExec).await;
        let task: A2aTask = serde_json::from_value(res.result.expect("result")).expect("task");
        // Correct session may read.
        let mut get_params = serde_json::json!({"id": task.id});
        get_params["sessionId"] = serde_json::json!("session-1");
        let ok = srv.handle(rpc(2, "tasks/get", get_params), &EchoExec).await;
        assert!(ok.error.is_none(), "creator session may read: {ok:?}");
        // Missing or wrong session may not read or cancel a
        // session-bound task.
        let missing = srv
            .handle(rpc(3, "tasks/get", serde_json::json!({"id": task.id})), &EchoExec)
            .await;
        assert!(missing.error.is_some(), "sessionless get must be refused: {missing:?}");
        let wrong = srv
            .handle(
                rpc(
                    4,
                    "tasks/cancel",
                    serde_json::json!({"id": task.id, "sessionId": "session-2"}),
                ),
                &EchoExec,
            )
            .await;
        assert!(wrong.error.is_some(), "foreign-session cancel must be refused: {wrong:?}");
        // Unbound tasks (no sessionId at send) keep legacy access.
        let res2 = srv
            .handle(rpc(5, "tasks/send", send_params("unbound")), &EchoExec)
            .await;
        let task2: A2aTask = serde_json::from_value(res2.result.expect("result")).expect("task");
        let legacy = srv
            .handle(rpc(6, "tasks/get", serde_json::json!({"id": task2.id})), &EchoExec)
            .await;
        assert!(legacy.error.is_none(), "unbound task remains readable: {legacy:?}");
    }
}
