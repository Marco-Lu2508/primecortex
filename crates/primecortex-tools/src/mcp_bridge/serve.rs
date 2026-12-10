//! `primecortex mcp serve` backend: expose PrimeCortex's own tools as
//! an MCP server over stdio.
//!
//! The handler wraps a [`crate::ToolRegistry`] (usually
//! [`crate::builtin_registry`]): `tools/list` advertises every
//! registered tool under its PrimeCortex name (`fs.read`, …) with the
//! tool's description and JSON schema; `tools/call` dispatches into
//! the registry with a [`ToolContext`] rooted at the serve-time
//! working directory. Approval-gated tools are refused honestly
//! (MCP has no approval round-trip here): calling one returns a
//! tool-level error naming the gate instead of running it.
//!
//! Honest scope: stdio only (the natural transport for editor/agent
//! hosts spawning `primecortex mcp serve`), one process, no HTTP
//! listener. stdout is the protocol wire — nothing else may print there.

use super::client::call_result_to_output;
use crate::ToolContext;
use crate::registry::ToolRegistry;
use primecortex_types::ToolCall;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool as McpToolDef,
};
use rmcp::service::{RequestContext, RoleServer};
use std::sync::Arc;

/// MCP server handler backed by a PrimeCortex tool registry.
pub struct PrimeCortexMcpServer {
    registry: Arc<ToolRegistry>,
    cwd: String,
    session_id: String,
}

impl PrimeCortexMcpServer {
    /// Handler over `registry`, tools rooted at `cwd`.
    #[must_use]
    pub fn new(registry: Arc<ToolRegistry>, cwd: impl Into<String>) -> Self {
        Self {
            registry,
            cwd: cwd.into(),
            session_id: "mcp-serve".to_owned(),
        }
    }

    fn context(&self) -> ToolContext {
        ToolContext {
            cwd: self.cwd.clone(),
            session_id: self.session_id.clone(),
        }
    }

    /// The MCP tool definitions this server advertises (pure mapping
    /// from the registry's PrimeCortex definitions; unit-tested).
    #[must_use]
    pub fn tool_defs(&self) -> Vec<McpToolDef> {
        self.registry
            .definitions()
            .into_iter()
            .map(|d| {
                let schema = match d.parameters {
                    serde_json::Value::Object(map) => Arc::new(map),
                    other => Arc::new(
                        serde_json::json!({
                            "type": "object",
                            "description": format!("arguments for {}: {other}", d.name),
                        })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    ),
                };
                McpToolDef::new(d.name, d.description, schema)
            })
            .collect()
    }
}

impl ServerHandler for PrimeCortexMcpServer {
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::model::ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tool_defs()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::model::ErrorData> {
        let name = request.name.to_string();
        // Approval gate: MCP clients cannot answer our host approval
        // prompt, so gated tools are refused instead of auto-run.
        let gated = self
            .registry
            .definitions()
            .into_iter()
            .any(|d| d.name == name && d.requires_approval);
        if gated {
            return Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                ContentBlock::text(format!(
                    "tool {name} requires host approval and cannot run via `primecortex mcp serve`"
                )),
            ])));
        }
        let arguments = request.arguments.unwrap_or_default();
        let call = ToolCall {
            id: "mcp-serve-call".to_owned(),
            name: name.clone(),
            arguments: serde_json::Value::Object(arguments),
        };
        match self.registry.dispatch(&self.context(), &call).await {
            Ok(output) => Ok(CallToolResponse::Complete(output_to_call_result(&output))),
            Err(e) => Err(rmcp::model::ErrorData::new(
                ErrorCode::INTERNAL_ERROR,
                format!("tool {name} failed: {e}"),
                None,
            )),
        }
    }

    fn get_info(&self) -> ServerConfig {
        #[allow(clippy::field_reassign_with_default)]
        {
            let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
            info.server_info =
                rmcp::model::Implementation::new("primecortex", env!("CARGO_PKG_VERSION"));
            info
        }
    }
}

/// Convert a PrimeCortex tool output back into an MCP call result
/// (text block carrying the JSON payload; `is_error` preserved).
fn output_to_call_result(output: &primecortex_types::ToolOutput) -> CallToolResult {
    let text = serde_json::to_string(&output.content).unwrap_or_default();
    if output.is_error {
        CallToolResult::error(vec![ContentBlock::text(text)])
    } else {
        CallToolResult::success(vec![ContentBlock::text(text)])
    }
}

/// Serve `server` over stdio until the client disconnects. Used by
/// `primecortex mcp serve`.
pub async fn serve_stdio(server: PrimeCortexMcpServer) -> primecortex_types::Result<()> {
    use rmcp::ServiceExt;
    let service = server.serve(rmcp::transport::stdio()).await.map_err(|e| {
        primecortex_types::PrimeCortexError::Tool(format!("mcp serve: startup failed: {e}"))
    })?;
    service.waiting().await.map_err(|e| {
        primecortex_types::PrimeCortexError::Tool(format!("mcp serve: transport failed: {e}"))
    })?;
    Ok(())
}

#[cfg(test)]
#[path = "serve_tests.rs"]
mod tests;

// Kept for symmetry with the client-side mapping helper.
#[allow(dead_code)]
fn _client_mapping_is_shared(c: &CallToolResult) -> primecortex_types::ToolOutput {
    call_result_to_output(c)
}
