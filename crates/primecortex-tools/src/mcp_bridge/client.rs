//! MCP stdio client (`rmcp`) and the bridge to PrimeCortex tools.
//!
//! [`connect_stdio`] spawns a server, runs the MCP `initialize`
//! handshake (via `rmcp::serve_client`), and returns a
//! [`McpClient`] holding the running service. [`McpClient::tools`]
//! performs `tools/list`; [`McpTool`] adapts one listed tool into the
//! [`Tool`] trait so it registers in [`crate::ToolRegistry`] like any
//! built-in. [`McpClient::register_into`] is the one-line wiring:
//! direct-exposure tools only — deferred/codemode/hidden are
//! config-ready but register nothing (and say so in the report).
//!
//! `rmcp` is pinned to 2.2.0: crates.io latest (3.13.0) requires
//! rustc 1.88 while this workspace's MSRV is 1.85 (checked 2026-12-09);
//! raise both together. Both transports are real: stdio
//! ([`McpClient::connect_stdio`]) and streamable HTTP over reqwest
//! ([`McpClient::connect_http`], feature
//! `transport-streamable-http-client-reqwest`); [`McpClient::connect`]
//! dispatches on [`McpServerConfig::transport`].

use super::super::builtins::scrubbed_env;
use super::super::registry::ToolRegistry;
use super::super::{Tool, ToolContext};
use super::config::{Exposure, McpConfig, McpServerConfig, McpTransport};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use rmcp::model::{
    CallToolRequestParams, ClientCapabilities, ContentBlock, Implementation,
    InitializeRequestParams, ListToolsResult, Tool as McpToolDef,
};
use rmcp::service::{Peer, RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
};
use std::sync::Arc;
use std::time::Duration;

/// Outcome of registering one server's tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterReport {
    /// Tool names registered (PrimeCortex names, `mcp.<server>.<tool>`).
    pub registered: Vec<String>,
    /// Tools skipped because their exposure is not wired yet.
    pub skipped: Vec<(String, Exposure)>,
}

/// A connected MCP server (stdio). Owns the running service; dropping it
/// closes the connection and the child process.
pub struct McpClient {
    service: RunningService<RoleClient, InitializeRequestParams>,
    server: McpServerConfig,
}

impl McpClient {
    /// Adopt an already-connected running service (in-process tests).
    #[doc(hidden)]
    #[must_use]
    pub fn from_running_service_for_test(
        service: RunningService<RoleClient, InitializeRequestParams>,
        server: McpServerConfig,
    ) -> Self {
        Self { service, server }
    }

    /// Spawn `server`, run the initialize handshake, return the client.
    pub async fn connect_stdio(server: McpServerConfig) -> Result<Self> {
        let expanded_env = expand_env_for(&server);
        let mut command = tokio::process::Command::new(&server.command);
        command.args(&server.args);
        // Child env = scrubbed parent env + config env (explicit config
        // wins), so provider keys never leak into MCP servers by default.
        command.env_clear();
        for (k, v) in scrubbed_env() {
            command.env(k, v);
        }
        for (k, v) in &expanded_env {
            command.env(k, v);
        }
        let transport = TokioChildProcess::new(command).map_err(|e| {
            PrimeCortexError::Tool(format!(
                "mcp {}: spawn {} failed: {e}",
                server.name, server.command
            ))
        })?;
        let client_info = InitializeRequestParams::new(
            ClientCapabilities::default(),
            Implementation::new("primecortex", env!("CARGO_PKG_VERSION")),
        );
        let service = rmcp::serve_client(client_info, transport)
            .await
            .map_err(|e| {
                PrimeCortexError::Tool(format!("mcp {}: initialize failed: {e}", server.name))
            })?;
        Ok(Self { service, server })
    }

    /// Connect using `server.transport` (stdio or streamable HTTP).
    pub async fn connect(server: McpServerConfig) -> Result<Self> {
        match &server.transport {
            McpTransport::Stdio => Self::connect_stdio(server).await,
            McpTransport::Http { .. } => Self::connect_http(server).await,
        }
    }

    /// Connect to a streamable-HTTP MCP endpoint (`transport.url`),
    /// run the initialize handshake, return the client. The endpoint
    /// URL is taken from the config as-is (trusted local config);
    /// `auth_header` becomes `Authorization: Bearer …` when set.
    pub async fn connect_http(server: McpServerConfig) -> Result<Self> {
        let McpTransport::Http { url, auth_header } = &server.transport else {
            return Self::connect_stdio(server).await;
        };
        let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone());
        if let Some(token) = auth_header {
            if !token.is_empty() {
                config = config.auth_header(token.clone());
            }
        }
        let transport = StreamableHttpClientTransport::<reqwest_013::Client>::with_client(
            reqwest_013::Client::new(),
            config,
        );
        let client_info = InitializeRequestParams::new(
            ClientCapabilities::default(),
            Implementation::new("primecortex", env!("CARGO_PKG_VERSION")),
        );
        let service = rmcp::serve_client(client_info, transport)
            .await
            .map_err(|e| {
                PrimeCortexError::Tool(format!(
                    "mcp {}: http initialize failed for {url}: {e}",
                    server.name
                ))
            })?;
        Ok(Self { service, server })
    }

    /// The peer used for `tools/list` / `tools/call`.
    #[must_use]
    pub fn peer(&self) -> &Peer<RoleClient> {
        self.service.peer()
    }

    /// The config this client was connected with.
    #[must_use]
    pub fn server_config(&self) -> &McpServerConfig {
        &self.server
    }

    /// `tools/list` (all pages) as raw `rmcp` tool definitions.
    pub async fn list_tools_raw(&self) -> Result<Vec<McpToolDef>> {
        self.peer().list_all_tools().await.map_err(|e| {
            PrimeCortexError::Tool(format!("mcp {}: tools/list failed: {e}", self.server.name))
        })
    }

    /// One `tools/call` against the server's own tool name.
    pub async fn call_tool_raw(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult> {
        let params = match arguments {
            serde_json::Value::Object(map) => {
                CallToolRequestParams::new(name.to_owned()).with_arguments(map)
            }
            serde_json::Value::Null => CallToolRequestParams::new(name.to_owned()),
            other => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "mcp tool arguments must be a JSON object, got {}",
                    type_name(&other)
                )));
            }
        };
        self.peer().call_tool(params).await.map_err(|e| {
            PrimeCortexError::Tool(format!(
                "mcp {}: tools/call {name} failed: {e}",
                self.server.name
            ))
        })
    }

    /// List tools and adapt every direct-exposure one into a [`McpTool`].
    pub async fn tools(&self) -> Result<(Vec<Arc<dyn Tool>>, RegisterReport)> {
        let mut adapted = Vec::new();
        let mut report = RegisterReport {
            registered: Vec::new(),
            skipped: Vec::new(),
        };
        for def in self.list_tools_raw().await? {
            let exposed_name = format!("mcp.{}.{}", self.server.name, def.name);
            match self.server.exposure_for(&def.name) {
                Exposure::Direct => {
                    report.registered.push(exposed_name.clone());
                    adapted.push(Arc::new(McpTool {
                        exposed_name,
                        upstream_name: def.name.to_string(),
                        description: def
                            .description
                            .as_ref()
                            .map(|d| d.to_string())
                            .unwrap_or_else(|| {
                                format!("MCP tool {} from server {}", def.name, self.server.name)
                            }),
                        parameters: serde_json::Value::Object((*def.input_schema).clone()),
                        peer: self.peer().clone(),
                        timeout: Duration::from_secs(60),
                    }) as Arc<dyn Tool>);
                }
                mode => report.skipped.push((exposed_name, mode)),
            }
        }
        Ok((adapted, report))
    }

    /// List tools and register the direct ones into `registry`.
    pub async fn register_into(&self, registry: &mut ToolRegistry) -> Result<RegisterReport> {
        let (tools, report) = self.tools().await?;
        for tool in tools {
            registry.register(tool);
        }
        Ok(report)
    }

    /// Gracefully close the connection (child exits).
    pub async fn close(mut self) -> Result<()> {
        self.service.close().await.map_err(|e| {
            PrimeCortexError::Tool(format!("mcp {}: close failed: {e}", self.server.name))
        })?;
        Ok(())
    }
}

fn expand_env_for(server: &McpServerConfig) -> std::collections::HashMap<String, String> {
    McpConfig::default().expand_env(server)
}

fn type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Convert a raw MCP tool definition into a PrimeCortex definition.
#[must_use]
pub fn to_tool_definition(server_name: &str, def: &McpToolDef) -> ToolDefinition {
    ToolDefinition {
        name: format!("mcp.{server_name}.{}", def.name),
        description: def
            .description
            .as_ref()
            .map(|d| d.to_string())
            .unwrap_or_else(|| format!("MCP tool {} from server {server_name}", def.name)),
        parameters: serde_json::Value::Object((*def.input_schema).clone()),
        // MCP servers run outside our approval gate by default; callers
        // that need approval can wrap or set this after registration.
        requires_approval: false,
    }
}

/// Convert an MCP `tools/call` result into a PrimeCortex tool output.
#[must_use]
pub fn call_result_to_output(result: &rmcp::model::CallToolResult) -> ToolOutput {
    if let Some(structured) = &result.structured_content {
        return ToolOutput {
            content: structured.clone(),
            is_error: result.is_error.unwrap_or(false),
        };
    }
    let mut texts: Vec<String> = Vec::new();
    let mut others: Vec<serde_json::Value> = Vec::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(text) => texts.push(text.text.clone()),
            other => {
                if let Ok(v) = serde_json::to_value(other) {
                    others.push(v);
                }
            }
        }
    }
    let mut content = serde_json::json!({ "text": texts.join("\n") });
    if !others.is_empty() {
        content["blocks"] = serde_json::json!(others);
    }
    ToolOutput {
        content,
        is_error: result.is_error.unwrap_or(false),
    }
}

/// One MCP tool adapted to the PrimeCortex [`Tool`] trait.
pub struct McpTool {
    exposed_name: String,
    upstream_name: String,
    description: String,
    parameters: serde_json::Value,
    peer: Peer<RoleClient>,
    timeout: Duration,
}

impl McpTool {
    /// PrimeCortex name (`mcp.<server>.<tool>`).
    #[must_use]
    pub fn exposed_name(&self) -> &str {
        &self.exposed_name
    }

    /// The server's own tool name.
    #[must_use]
    pub fn upstream_name(&self) -> &str {
        &self.upstream_name
    }
}

#[async_trait]
impl Tool for McpTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.exposed_name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            requires_approval: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let params = match arguments {
            serde_json::Value::Object(map) => {
                CallToolRequestParams::new(self.upstream_name.clone()).with_arguments(map)
            }
            serde_json::Value::Null => CallToolRequestParams::new(self.upstream_name.clone()),
            other => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "mcp tool arguments must be a JSON object, got {}",
                    type_name(&other)
                )));
            }
        };
        let result = tokio::time::timeout(self.timeout, self.peer.call_tool(params))
            .await
            .map_err(|_| {
                PrimeCortexError::Tool(format!(
                    "mcp tool {} timed out after {:?}",
                    self.upstream_name, self.timeout
                ))
            })?
            .map_err(|e| {
                PrimeCortexError::Tool(format!("mcp tool {} failed: {e}", self.upstream_name))
            })?;
        Ok(call_result_to_output(&result))
    }
}

/// Helper used by tests/embedders: list tools once and return the raw
/// `ListToolsResult` (single page) for shape assertions.
pub async fn list_tools_once(peer: &Peer<RoleClient>) -> Result<ListToolsResult> {
    peer.list_tools(None)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("mcp tools/list failed: {e}")))
}
