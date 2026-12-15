//! Minimal in-process fake MCP server for tests: a real `rmcp` server
//! handler speaking the real protocol over an in-memory duplex pipe.
//! No subprocess, no network. Exposes two synthetic tools (`echo`,
//! `fail`) so client tests can pin list/call/error mapping.

use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
    GetPromptRequestParams, GetPromptResponse, GetPromptResult, ListPromptsResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, Prompt, PromptArgument,
    PromptMessage, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, Role, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::async_rw::AsyncRwTransport;
use std::sync::Arc;

/// The fake handler: deterministic, stateless, synthetic data only.
#[derive(Debug, Clone, Default)]
pub struct FakeMcpServer;

impl FakeMcpServer {
    /// The tool list this fake advertises.
    #[must_use]
    pub fn tool_defs() -> Vec<Tool> {
        vec![
            Tool::new(
                "echo",
                "Echo the `text` argument back",
                Arc::new(
                    serde_json::json!({
                        "type": "object",
                        "properties": {"text": {"type": "string"}},
                        "required": ["text"],
                    })
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                ),
            ),
            Tool::new(
                "fail",
                "Always report a tool-level error",
                Arc::new(
                    serde_json::json!({"type": "object"})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ),
            ),
        ]
    }

    /// URI of the one fake resource.
    pub const RESOURCE_URI: &'static str = "fake://docs/readme";
    /// Body of the one fake resource.
    pub const RESOURCE_BODY: &'static str =
        "Fake MCP resource body: synthetic fixture content only.\n";

    /// The resource list this fake advertises.
    #[must_use]
    pub fn resource_defs() -> Vec<Resource> {
        vec![
            Resource::new(Self::RESOURCE_URI, "readme")
                .with_description("Synthetic readme resource")
                .with_mime_type("text/plain"),
        ]
    }

    /// The prompt list this fake advertises.
    #[must_use]
    pub fn prompt_defs() -> Vec<Prompt> {
        vec![Prompt::new(
            "summarize",
            Some("Summarize a topic in three bullet points"),
            Some(vec![
                PromptArgument::new("topic")
                    .with_description("Topic to summarize")
                    .with_required(true),
            ]),
        )]
    }
}

impl ServerHandler for FakeMcpServer {
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::model::ErrorData> {
        Ok(ListToolsResult::with_all_items(Self::tool_defs()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::model::ErrorData> {
        match request.name.as_ref() {
            "echo" => {
                let text = request
                    .arguments
                    .as_ref()
                    .and_then(|a| a.get("text"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                Ok(CallToolResponse::Complete(CallToolResult::success(vec![
                    ContentBlock::text(text),
                ])))
            }
            "fail" => Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                ContentBlock::text("synthetic failure from fake server"),
            ]))),
            other => Err(rmcp::model::ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                format!("unknown tool: {other}"),
                None,
            )),
        }
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, rmcp::model::ErrorData> {
        Ok(ListResourcesResult::with_all_items(Self::resource_defs()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, rmcp::model::ErrorData> {
        if request.uri == Self::RESOURCE_URI {
            Ok(ReadResourceResponse::Complete(ReadResourceResult::new(
                vec![ResourceContents::text(
                    Self::RESOURCE_BODY,
                    Self::RESOURCE_URI,
                )],
            )))
        } else {
            Err(rmcp::model::ErrorData::new(
                ErrorCode::RESOURCE_NOT_FOUND,
                format!("unknown resource: {}", request.uri),
                None,
            ))
        }
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, rmcp::model::ErrorData> {
        Ok(ListPromptsResult::with_all_items(Self::prompt_defs()))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, rmcp::model::ErrorData> {
        match request.name.as_str() {
            "summarize" => {
                let topic = request
                    .arguments
                    .as_ref()
                    .and_then(|a| a.get("topic"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("the supplied topic");
                Ok(GetPromptResponse::Complete(
                    GetPromptResult::new(vec![PromptMessage::new_text(
                        Role::User,
                        format!("Summarize {topic} in three bullet points."),
                    )])
                    .with_description("Summarize a topic in three bullet points"),
                ))
            }
            other => Err(rmcp::model::ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                format!("unknown prompt: {other}"),
                None,
            )),
        }
    }

    fn get_info(&self) -> ServerConfig {
        #[allow(clippy::field_reassign_with_default)]
        {
            let mut info = ServerConfig::new(
                ServerCapabilities::builder()
                    .enable_tools()
                    .enable_resources()
                    .enable_prompts()
                    .build(),
            );
            info.server_info = rmcp::model::Implementation::new("primecortex-fake-mcp", "0.1.0");
            info
        }
    }
}

/// Spawn the fake server on one end of a duplex pipe; returns the client
/// end as a plain `(read, write)` pair (the client transport adapter
/// wraps it for `RoleClient`). The server task runs until the client end
/// drops.
#[must_use]
pub fn fake_server_transport() -> (
    tokio::io::ReadHalf<tokio::io::DuplexStream>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    let (client_io, server_io) = tokio::io::duplex(8192);
    let (server_r, server_w) = tokio::io::split(server_io);
    tokio::spawn(async move {
        let transport = AsyncRwTransport::<RoleServer, _, _>::new(server_r, server_w);
        // Keep the RunningService alive until the client end drops;
        // dropping it immediately would cancel the connection (that is
        // exactly what the stdio binary avoids by awaiting waiting()).
        if let Ok(service) = rmcp::serve_server(FakeMcpServer, transport).await {
            let _ = service.waiting().await;
        }
    });
    tokio::io::split(client_io)
}
