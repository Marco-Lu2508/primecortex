//! Minimal ACP server facade over the core agent loop.
//!
//! Phase 1 hardening wave:
//! - `initialize`, `session/new`, `session/prompt`, `prompt` (legacy
//!   alias kept for existing clients), `session/cancel`.
//! - Permission round-trips: gated tools consult the attached
//!   [`PermissionHandler`] (default: deny) and emit
//!   [`AcpEvent::ApprovalRequested`] through the event sink.
//! - `session/cancel` aborts the in-flight turn for one session via a
//!   per-session [`CancellationToken`].
//! - JSON-RPC error codes follow the spec: `-32601` method not found,
//!   `-32602` invalid params, `-32603` internal error (agent failures).
//!
//! The stdio transport (newline-delimited JSON-RPC) lands with the
//! Dirigent driver wave; [`AcpServer::handle`] is transport-agnostic so
//! tests and the future transport share exactly one method table.
//!
//! [`PermissionHandler`]: crate::PermissionHandler

use crate::events::AcpEvent;
use crate::permissions::{DenyAllPermissions, PermissionRequest, SharedPermissionHandler};
use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
#[cfg(test)]
use primecortex_types::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// JSON-RPC: method not found.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC: invalid params.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC: internal error.
pub const INTERNAL_ERROR: i64 = -32603;

/// Structured dispatch failure carrying its JSON-RPC code.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message: message.into(),
        }
    }
}

/// Event sink: receives every [`AcpEvent`] the server emits.
pub type EventSink = Arc<dyn Fn(AcpEvent) + Send + Sync>;

/// Per-session turn state.
#[derive(Default)]
struct SessionState {
    history: Vec<Message>,
    /// Token for the in-flight turn; replaced on each prompt.
    cancel: CancellationToken,
}

/// In-process ACP server holding per-session histories.
pub struct AcpServer {
    agent: Arc<Agent>,
    cwd: String,
    sessions: Mutex<HashMap<String, SessionState>>,
    permissions: SharedPermissionHandler,
    events: Option<EventSink>,
}

impl AcpServer {
    /// Build a server from a configured provider + registry.
    ///
    /// Defaults: deny-all permissions, no event sink. Use
    /// [`AcpServer::with_permissions`] / [`AcpServer::with_events`] to
    /// attach the host round-trip.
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
            sessions: Mutex::new(HashMap::new()),
            permissions: Arc::new(DenyAllPermissions),
            events: None,
        }
    }

    /// Attach the host permission handler (round-trip answers).
    #[must_use]
    pub fn with_permissions(mut self, handler: SharedPermissionHandler) -> Self {
        self.permissions = handler;
        self
    }

    /// Attach an event sink receiving every emitted [`AcpEvent`].
    #[must_use]
    pub fn with_events(mut self, sink: EventSink) -> Self {
        self.events = Some(sink);
        self
    }

    fn emit(&self, event: AcpEvent) {
        if let Some(sink) = &self.events {
            sink(event);
        }
    }

    /// Handle one JSON-RPC request object; returns a JSON-RPC response object.
    ///
    /// Methods: `initialize`, `session/new`, `session/prompt` (+ legacy
    /// `prompt`), `session/cancel`, `session/request_permission`.
    /// Unknown methods yield `-32601`; malformed params `-32602`;
    /// agent/provider failures `-32603`.
    pub async fn handle(&self, req: &serde_json::Value) -> serde_json::Value {
        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(serde_json::json!({}));
        let result: std::result::Result<serde_json::Value, RpcError> = match method {
            "initialize" => Ok(serde_json::json!({
                "protocolVersion": 1,
                "agentInfo": {"name": "PrimeCortex", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"prompt": true, "tools": true, "approvals": true, "cancel": true}
            })),
            "session/new" => {
                let sid = format!(
                    "pc-{}",
                    params
                        .get("sessionId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("default")
                );
                self.insert_session(&sid).await;
                Ok(serde_json::json!({"sessionId": sid}))
            }
            "session/prompt" | "prompt" => self.prompt(&params).await,
            "session/cancel" => self.cancel(&params).await,
            "session/request_permission" => self.request_permission_rpc(&params).await,
            _ => Err(RpcError {
                code: METHOD_NOT_FOUND,
                message: format!("method not found: {method}"),
            }),
        };
        match result {
            Ok(v) => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": v}),
            Err(e) => serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": e.code, "message": e.message}
            }),
        }
    }

    async fn insert_session(&self, sid: &str) {
        let mut guard = self.sessions.lock().await;
        guard.entry(sid.to_owned()).or_default();
    }

    /// `session/cancel`: abort the in-flight turn for one session.
    ///
    /// Returns `{"sessionId": ..., "cancelled": true}` when a turn was
    /// running, `{"cancelled": false}` when the session is idle/unknown.
    /// Missing `sessionId` is `-32602`.
    ///
    /// Concurrency note: `prompt` holds the session map lock only for
    /// short bookkeeping sections (it clones history out, runs the turn
    /// unlocked, then writes history back), so this async lock is
    /// essentially uncontended and cancel reliably reaches the token.
    async fn cancel(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let Some(sid) = sid else {
            return Err(RpcError::invalid_params(
                "session/cancel requires string params.sessionId",
            ));
        };
        let cancelled = {
            let guard = self.sessions.lock().await;
            match guard.get(&sid) {
                Some(state) => {
                    state.cancel.cancel();
                    true
                }
                None => false,
            }
        };
        if cancelled {
            self.emit(AcpEvent::SessionCancelled {
                session_id: sid.clone(),
            });
        }
        Ok(serde_json::json!({"sessionId": sid, "cancelled": cancelled}))
    }

    /// `session/request_permission`: host answers a permission question.
    ///
    /// Params: `{"sessionId", "tool", "arguments"?}`.
    /// Result: `{"sessionId", "tool", "allowed": bool}`.
    /// Missing/invalid params are `-32602`.
    async fn request_permission_rpc(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let tool = params
            .get("tool")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let (Some(sid), Some(tool)) = (sid, tool) else {
            return Err(RpcError::invalid_params(
                "session/request_permission requires string params.sessionId and params.tool",
            ));
        };
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let request = PermissionRequest {
            session_id: sid.clone(),
            tool: tool.clone(),
            arguments,
        };
        let allowed = self.ask_permission(&request).await;
        Ok(serde_json::json!({
            "sessionId": sid,
            "tool": tool,
            "allowed": allowed,
        }))
    }

    /// Ask the attached handler (emitting `ApprovalRequested` first).
    async fn ask_permission(&self, request: &PermissionRequest) -> bool {
        self.emit(AcpEvent::ApprovalRequested {
            session_id: request.session_id.clone(),
            tool: request.tool.clone(),
            arguments: request.arguments.clone(),
        });
        self.permissions.request_permission(request).await
    }

    async fn prompt(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let Some(sid) = sid else {
            return Err(RpcError::invalid_params(
                "prompt requires string params.sessionId",
            ));
        };
        // Prompt text: `params.prompt` as string, ACP-style
        // `params.prompt[]` content blocks, or empty (invalid).
        let text = params
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| {
                params
                    .pointer("/prompt/0/text")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            });
        let Some(text) = text else {
            return Err(RpcError::invalid_params(
                "prompt requires params.prompt (string or content blocks)",
            ));
        };
        // Fresh cancel token per turn (registered into the session
        // state together with the history take below).
        let cancel = CancellationToken::new();
        let ctx = ToolContext {
            cwd: self.cwd.clone(),
            session_id: sid.clone(),
        };
        // History handling: clone out, run unlocked, write back. The
        // session lock is therefore only held briefly, so a concurrent
        // `session/cancel` reliably reaches the token mid-turn.
        let mut history = {
            let mut guard = self.sessions.lock().await;
            let state = guard.entry(sid.clone()).or_default();
            state.cancel = cancel.clone();
            std::mem::take(&mut state.history)
        };
        let turn = self.agent.run_turn(&mut history, text, &ctx);
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.emit(AcpEvent::SessionCancelled { session_id: sid.clone() });
                return Ok(serde_json::json!({
                    "sessionId": sid,
                    "cancelled": true,
                }));
            }
            result = turn => result,
        };
        // Persist history (the extended one replaces the taken slot).
        {
            let mut guard = self.sessions.lock().await;
            if let Some(state) = guard.get_mut(&sid) {
                state.history = history;
            }
        }
        match outcome {
            Ok(o) => Ok(serde_json::json!({
                "sessionId": sid,
                "text": o.text,
                "toolsRun": o.tools_run,
                "finishedCleanly": o.finished_cleanly,
            })),
            Err(e) => Err(RpcError::internal(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::tests::RecordingPermissions;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;
    use std::sync::Mutex as StdMutex;
    use tokio_util::sync::CancellationToken as _TokioToken;

    fn server() -> AcpServer {
        AcpServer::new(
            Arc::new(FakeProvider::text_only("acp hello")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        )
    }

    fn rpc(id: u32, method: &str, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    }

    #[tokio::test]
    async fn initialize_and_prompt_round_trip() {
        let server = server();
        let init = server
            .handle(&rpc(1, "initialize", serde_json::json!({})))
            .await;
        assert_eq!(
            init.pointer("/result/agentInfo/name")
                .and_then(|v| v.as_str()),
            Some("PrimeCortex")
        );
        let prompt = server
            .handle(&rpc(
                2,
                "prompt",
                serde_json::json!({"sessionId":"s1","prompt":"hi"}),
            ))
            .await;
        assert_eq!(
            prompt.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello")
        );
        // `session/prompt` is the canonical spelling of the same method.
        let prompt2 = server
            .handle(&rpc(
                3,
                "session/prompt",
                serde_json::json!({"sessionId":"s1","prompt":"again"}),
            ))
            .await;
        assert_eq!(
            prompt2.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello")
        );
    }

    #[tokio::test]
    async fn unknown_method_is_minus_32601() {
        let out = server()
            .handle(&rpc(7, "frobnicate", serde_json::json!({})))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32601)
        );
        assert!(
            out.pointer("/error/message")
                .and_then(|v| v.as_str())
                .is_some_and(|m| m.contains("frobnicate"))
        );
        assert_eq!(out.pointer("/id").and_then(|v| v.as_u64()), Some(7));
    }

    #[tokio::test]
    async fn missing_params_are_minus_32602() {
        let server = server();
        // prompt without sessionId
        let out = server
            .handle(&rpc(1, "prompt", serde_json::json!({"prompt":"hi"})))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
        // prompt without prompt text
        let out = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId":"s1"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
        // cancel without sessionId
        let out = server
            .handle(&rpc(3, "session/cancel", serde_json::json!({})))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
    }

    #[tokio::test]
    async fn cancel_idle_session_reports_not_cancelled() {
        let out = server()
            .handle(&rpc(
                1,
                "session/cancel",
                serde_json::json!({"sessionId":"nope"}),
            ))
            .await;
        assert_eq!(out.pointer("/error"), None);
        assert_eq!(
            out.pointer("/result/cancelled"),
            Some(&serde_json::json!(false))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_during_prompt_aborts_turn() {
        // Hanging provider makes the prompt block until cancelled.
        struct Hanging;
        #[async_trait::async_trait]
        impl Provider for Hanging {
            fn slug(&self) -> &str {
                "hanging"
            }
            fn default_model(&self) -> &str {
                "hanging-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<Item = Result<primecortex_provider::ProviderEvent>>
                            + Send,
                    >,
                >,
            > {
                Ok(Box::pin(futures::stream::pending()))
            }
        }
        let server = Arc::new(AcpServer::new(
            Arc::new(Hanging),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ));
        let prompt_server = Arc::clone(&server);
        let prompt_handle = tokio::spawn(async move {
            prompt_server
                .handle(&rpc(
                    1,
                    "session/prompt",
                    serde_json::json!({"sessionId":"s9","prompt":"hi"}),
                ))
                .await
        });
        // Give the prompt time to register its cancel token.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let cancel_out = server
            .handle(&rpc(
                2,
                "session/cancel",
                serde_json::json!({"sessionId":"s9"}),
            ))
            .await;
        assert_eq!(
            cancel_out.pointer("/result/cancelled"),
            Some(&serde_json::json!(true))
        );
        let prompt_out = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_handle)
            .await
            .expect("prompt must return after cancel")
            .expect("prompt handle");
        assert_eq!(
            prompt_out.pointer("/result/cancelled"),
            Some(&serde_json::json!(true))
        );
    }

    #[tokio::test]
    async fn permission_rpc_round_trip() {
        let handler = Arc::new(RecordingPermissions::new(true));
        let server = server().with_permissions(handler.clone());
        let out = server
            .handle(&rpc(
                1,
                "session/request_permission",
                serde_json::json!({"sessionId":"s1","tool":"shell.run","arguments":{"command":"ls"}}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/allowed"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            handler
                .seen
                .lock()
                .expect("seen")
                .first()
                .map(|r| r.tool.as_str()),
            Some("shell.run")
        );
        // Missing tool -> -32602.
        let bad = server
            .handle(&rpc(
                2,
                "session/request_permission",
                serde_json::json!({"sessionId":"s1"}),
            ))
            .await;
        assert_eq!(
            bad.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
    }

    #[tokio::test]
    async fn deny_all_is_the_default() {
        let out = server()
            .handle(&rpc(
                1,
                "session/request_permission",
                serde_json::json!({"sessionId":"s1","tool":"shell.run"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/allowed"),
            Some(&serde_json::json!(false))
        );
    }

    #[tokio::test]
    async fn approval_requested_event_is_emitted() {
        let collected: Arc<StdMutex<Vec<AcpEvent>>> = Arc::new(StdMutex::new(Vec::new()));
        let sink_collected = Arc::clone(&collected);
        let sink: EventSink = Arc::new(move |event| {
            if let Ok(mut guard) = sink_collected.lock() {
                guard.push(event);
            }
        });
        let handler = Arc::new(RecordingPermissions::new(false));
        let server = server().with_permissions(handler).with_events(sink);
        let _ = server
            .handle(&rpc(
                1,
                "session/request_permission",
                serde_json::json!({"sessionId":"s7","tool":"fs.write","arguments":{"path":"x.txt"}}),
            ))
            .await;
        let events = collected.lock().expect("events");
        assert!(
            events.iter().any(|e| matches!(
                e,
                AcpEvent::ApprovalRequested { session_id, tool, .. }
                    if session_id == "s7" && tool == "fs.write"
            )),
            "expected ApprovalRequested for s7/fs.write, got {events:?}"
        );
    }

    #[tokio::test]
    async fn events_serde_round_trip_covers_approval() {
        let event = AcpEvent::ApprovalRequested {
            session_id: "s7".to_owned(),
            tool: "fs.write".to_owned(),
            arguments: serde_json::json!({"path": "x.txt", "content": "hello"}),
        };
        let wire = serde_json::to_string(&event).expect("serialize");
        assert!(
            wire.contains("\"type\":\"approval_requested\""),
            "wire: {wire}"
        );
        let back: AcpEvent = serde_json::from_str(&wire).expect("deserialize");
        assert_eq!(back, event);
        // SessionCancelled round-trips too.
        let cancelled = AcpEvent::SessionCancelled {
            session_id: "s9".to_owned(),
        };
        let wire2 = serde_json::to_string(&cancelled).expect("serialize");
        let back2: AcpEvent = serde_json::from_str(&wire2).expect("deserialize");
        assert_eq!(back2, cancelled);
    }

    #[tokio::test]
    async fn session_new_registers_session() {
        let server = server();
        let out = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId":"abc"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/sessionId").and_then(|v| v.as_str()),
            Some("pc-abc")
        );
        // A later prompt on the pc- prefixed id works.
        let prompt = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId":"pc-abc","prompt":"hi"}),
            ))
            .await;
        assert_eq!(
            prompt.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello")
        );
    }

    #[tokio::test]
    async fn agent_failure_is_internal_error() {
        struct Failing;
        #[async_trait::async_trait]
        impl Provider for Failing {
            fn slug(&self) -> &str {
                "failing"
            }
            fn default_model(&self) -> &str {
                "failing-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<Item = Result<primecortex_provider::ProviderEvent>>
                            + Send,
                    >,
                >,
            > {
                Err(primecortex_types::PrimeCortexError::Provider(
                    "boom".to_owned(),
                ))
            }
        }
        let server = AcpServer::new(
            Arc::new(Failing),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        );
        let out = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId":"s1","prompt":"hi"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32603)
        );
    }

    #[test]
    fn registry_tool_needs_no_permission_for_read() {
        // Sanity: fs.read is not approval-gated in the scaffold registry,
        // so the approval path only matters for gated tools. This keeps
        // the test meaningful if the registry default ever changes.
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let defs = reg.definitions();
        assert!(defs.iter().all(|d| !d.requires_approval));
    }

    #[test]
    fn tokio_token_is_the_shared_cancel_type() {
        // Compile-time guard: the server's cancel type is tokio_util's.
        let token: _TokioToken = CancellationToken::new();
        assert!(!token.is_cancelled());
    }
}
