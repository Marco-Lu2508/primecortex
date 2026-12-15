//! MCP integration: `rmcp` client (dual-stack: stateless 2026-07-28
//! `server/discover` lifecycle plus legacy session lifecycle, see
//! [`client`]), server config (TOML), exposure modes, deferred-tool
//! activation via the builtin `tool_search` tool (see [`deferred`]),
//! and a tool bridge into [`crate::ToolRegistry`].
//!
//! CLI wiring: [`load_mcp::load_mcp_into`] reads `<data_dir>/mcp.toml`
//! (missing file = honestly empty, no error), connects every server
//! (stdio spawn or streamable HTTP) and registers its direct-exposure
//! tools as `mcp.<server>.<tool>`; [`load_mcp::LoadedMcp`] owns the
//! clients for the session lifetime. `primecortex mcp serve` exposes
//! PrimeCortex's own built-in tools as an MCP server over stdio.
//!
//! Test support: [`fake_server`] is an in-process `rmcp` server (real
//! protocol over a duplex pipe, no subprocess, no network) used by the
//! client tests; the `primecortex-mcp-fake` binary (same handler) backs
//! the subprocess stdio test.

pub mod client;
pub mod config;
pub mod deferred;
pub mod fake_server;
pub mod load_mcp;
pub mod serve;

pub use client::{
    CodemodeMcpTool, DeferredMcpTool, MAX_DISCOVER_PROBE_BODY_BYTES, MAX_MCP_DESCRIPTION_CHARS,
    MAX_MCP_SCHEMA_CHARS, MCP_CLOSE_TIMEOUT, MCP_CONNECT_TIMEOUT, MRTR_MAX_ROUNDS, McpClient,
    McpTool, NegotiatedProtocol, RegisterReport, ResolvedProtocolMode, annotation_flags,
    call_result_to_output, call_result_to_output_with_limit, framed_mcp_description,
    list_tools_once, resource_result_to_text, to_tool_definition, to_tool_definition_with_trust,
};
pub use config::{Exposure, McpConfig, McpServerConfig, McpTransport, ProtocolMode};
pub use deferred::{DeferredBuiltinTool, DeferredEntry, DeferredStore, ToolSearchTool};
pub use fake_server::FakeMcpServer;
pub use load_mcp::{
    LoadedMcp, load_mcp_config, load_mcp_config_into, load_mcp_into, mcp_config_path,
};
pub use serve::{PrimeCortexMcpServer, serve_stdio};

#[cfg(test)]
mod tests {
    use super::client::{McpClient, call_result_to_output, to_tool_definition};
    use super::config::{Exposure, McpServerConfig, McpTransport, ProtocolMode};
    use super::fake_server::fake_server_transport;
    use crate::registry::ToolRegistry;
    use crate::{Tool, ToolContext};
    use primecortex_types::ToolCall;
    use rmcp::model::{
        CallToolResult, ClientCapabilities, ContentBlock, Implementation, InitializeRequestParams,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    fn test_server(exposure: Exposure) -> McpServerConfig {
        McpServerConfig {
            name: "fake".to_owned(),
            command: "primecortex-mcp-fake".to_owned(),
            args: Vec::new(),
            env: HashMap::new(),
            transport: McpTransport::Stdio,
            exposure,
            trusted: false,
            mode: ProtocolMode::Auto,
            tools: HashMap::new(),
            output_token_limit: None,
        }
    }

    async fn connect_in_process(server: McpServerConfig) -> McpClient {
        // The duplex transport is typed RoleServer; the client side uses
        // the same framed JSON-RPC pipe (serve_client works over any
        // Transport<RoleClient>; AsyncRwTransport<RoleServer> frames are
        // role-symmetric newline JSON, so we re-wrap by serving the
        // handler on the server end and the client on this end via a
        // paired second transport is unnecessary: rmcp's serve_client
        // accepts the transport directly).
        let transport = fake_server_transport();
        let client_info = InitializeRequestParams::new(
            ClientCapabilities::default(),
            Implementation::new("primecortex-test", "0.1.0"),
        );
        let service = rmcp::serve_client(client_info, transport)
            .await
            .expect("initialize handshake over duplex pipe");
        McpClient::from_running_service_for_test(service, server)
    }

    #[tokio::test]
    async fn lists_tools_and_calls_them_over_in_process_pipe() {
        let client = connect_in_process(test_server(Exposure::Direct)).await;
        let raw = client.list_tools_raw().await.expect("tools/list");
        let names: Vec<&str> = raw.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, ["echo", "fail"]);

        // Direct registration exposes both under mcp.fake.*.
        let mut registry = ToolRegistry::new();
        let report = client.register_into(&mut registry).await.expect("register");
        assert_eq!(report.registered, ["mcp.fake.echo", "mcp.fake.fail"]);
        assert!(report.skipped.is_empty());
        assert!(registry.contains("mcp.fake.echo"));

        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "mcp-test".into(),
        };
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "c1".into(),
                    name: "mcp.fake.echo".into(),
                    arguments: serde_json::json!({ "text": "hello mcp" }),
                },
            )
            .await
            .expect("echo call");
        assert!(!out.is_error);
        assert_eq!(out.content["text"], serde_json::json!("hello mcp"));

        // Tool-level errors round-trip as is_error outputs.
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "c2".into(),
                    name: "mcp.fake.fail".into(),
                    arguments: serde_json::json!({}),
                },
            )
            .await
            .expect("fail call");
        assert!(out.is_error);
        assert!(
            out.content["text"]
                .as_str()
                .expect("text")
                .contains("synthetic failure"),
            "{out:?}"
        );

        // Unknown upstream tool is a protocol error, surfaced as Tool error.
        let err = client.call_tool_raw("nope", serde_json::json!({})).await;
        assert!(err.is_err(), "unknown tool must error: {err:?}");
    }

    #[tokio::test]
    async fn resources_and_prompts_passthrough_over_in_process_pipe() {
        use super::fake_server::FakeMcpServer;
        let client = connect_in_process(test_server(Exposure::Direct)).await;

        let resources = client.list_resources().await.expect("resources/list");
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].uri, FakeMcpServer::RESOURCE_URI);
        assert_eq!(resources[0].name, "readme");

        let read = client
            .read_resource(FakeMcpServer::RESOURCE_URI)
            .await
            .expect("resources/read");
        assert_eq!(
            super::client::resource_result_to_text(&read),
            FakeMcpServer::RESOURCE_BODY
        );

        // Unknown URI is a protocol error, surfaced honestly.
        let err = client.read_resource("fake://missing").await;
        assert!(err.is_err(), "unknown resource must error: {err:?}");

        let prompts = client.list_prompts().await.expect("prompts/list");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].name, "summarize");

        let got = client
            .get_prompt(
                "summarize",
                Some(
                    serde_json::json!({ "topic": "rust async" })
                        .as_object()
                        .cloned()
                        .expect("obj"),
                ),
            )
            .await
            .expect("prompts/get");
        let rendered = serde_json::to_string(&got.messages).expect("render");
        assert!(rendered.contains("Summarize rust async"), "{rendered}");

        // Per-server output cap flows through registered tool calls.
        let mut capped = test_server(Exposure::Direct);
        capped.output_token_limit = Some(2);
        let client = connect_in_process(capped).await;
        let mut registry = ToolRegistry::new();
        client.register_into(&mut registry).await.expect("register");
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "cap-test".into(),
        };
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "c9".into(),
                    name: "mcp.fake.echo".into(),
                    arguments: serde_json::json!({ "text": "0123456789abcdef" }),
                },
            )
            .await
            .expect("echo call");
        let text = out.content["text"].as_str().expect("text");
        assert!(
            text.starts_with("01234567"),
            "limit 2 tokens = 8 chars kept: {text}"
        );
        assert!(text.contains("output_token_limit=2"), "{text}");
        assert!(text.contains("8 chars elided"), "{text}");
    }

    #[tokio::test]
    async fn register_into_rejects_name_collision_instead_of_replacing() {
        use crate::{Tool, ToolContext};
        use async_trait::async_trait;
        use primecortex_types::{Result as PcResult, ToolDefinition, ToolOutput};

        struct CollidingTool;
        #[async_trait]
        impl Tool for CollidingTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "mcp.fake.echo".to_owned(),
                    description: "pre-existing".to_owned(),
                    parameters: serde_json::json!({}),
                    requires_approval: false,
                    mutates: false,
                }
            }
            async fn run(
                &self,
                _ctx: &ToolContext,
                _arguments: serde_json::Value,
            ) -> PcResult<ToolOutput> {
                Ok(ToolOutput::ok(serde_json::json!("pre-existing")))
            }
        }

        let client = connect_in_process(test_server(Exposure::Direct)).await;
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(CollidingTool));
        let err = client
            .register_into(&mut registry)
            .await
            .expect_err("collision with existing mcp.fake.echo must error");
        assert!(err.to_string().contains("mcp.fake.echo"), "got: {err}");
        // The pre-existing tool must not have been replaced.
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "collision-test".into(),
        };
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "x1".into(),
                    name: "mcp.fake.echo".into(),
                    arguments: serde_json::json!({}),
                },
            )
            .await
            .expect("pre-existing tool still callable");
        assert_eq!(out.content, serde_json::json!("pre-existing"));
    }

    #[tokio::test]
    async fn hidden_registers_nothing_and_codemode_uses_zero_leak_deferred() {
        // Hidden mode registers nothing anywhere.
        {
            let client = connect_in_process(test_server(Exposure::Hidden)).await;
            let mut registry = ToolRegistry::new();
            let report = client.register_into(&mut registry).await.expect("register");
            assert!(report.registered.is_empty());
            assert!(report.deferred.is_empty());
            assert_eq!(report.skipped.len(), 2);
            assert!(!registry.contains("mcp.fake.echo"));
            assert!(!registry.contains("tool_search"));
        }
        // Codemode registers into the zero-name-leak deferred layer: invisible in
        // `definitions()` (zero schema tokens), discoverable via `search_all`.
        {
            let client = connect_in_process(test_server(Exposure::Codemode)).await;
            let mut registry = ToolRegistry::new();
            let report = client.register_into(&mut registry).await.expect("register");
            assert!(report.registered.is_empty());
            assert_eq!(report.deferred.len(), 2);
            assert!(report.skipped.is_empty());
            assert!(
                !registry
                    .definitions()
                    .iter()
                    .any(|d| d.name == "mcp.fake.echo")
            );
            assert!(
                registry
                    .search_catalog("echo", 5)
                    .iter()
                    .any(|d| d.name == "mcp.fake.echo")
            );
        }
    }

    #[tokio::test]
    async fn deferred_proxies_stay_gated_until_tool_search_activates() {
        let client = connect_in_process(test_server(Exposure::Deferred)).await;
        // In-process fake speaks the legacy initialize lifecycle.
        assert_eq!(
            client.negotiated().mode,
            super::client::ResolvedProtocolMode::Session
        );
        let mut registry = ToolRegistry::new();
        let report = client.register_into(&mut registry).await.expect("register");
        assert!(report.registered.is_empty());
        assert_eq!(report.deferred, ["mcp.fake.echo", "mcp.fake.fail"]);
        assert!(report.skipped.is_empty());
        assert_eq!(
            report.negotiated.mode,
            super::client::ResolvedProtocolMode::Session
        );
        assert!(registry.contains("tool_search"));

        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "deferred-test".into(),
        };

        // Before activation: placeholder definition (no upstream schema),
        // and dispatch is refused with a tool_search hint.
        let defs = registry.definitions();
        let echo = defs
            .iter()
            .find(|d| d.name == "mcp.fake.echo")
            .expect("proxy def");
        assert!(
            echo.description.contains("not activated yet"),
            "{}",
            echo.description
        );
        assert_eq!(echo.parameters, serde_json::json!({"type": "object"}));
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "d1".into(),
                    name: "mcp.fake.echo".into(),
                    arguments: serde_json::json!({ "text": "too soon" }),
                },
            )
            .await
            .expect("gated dispatch returns an output, not a panic");
        assert!(out.is_error, "{out:?}");
        assert!(
            out.content["error"]
                .as_str()
                .expect("error")
                .contains("tool_search")
        );

        // tool_search activates echo (query matches name+description).
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "d2".into(),
                    name: "tool_search".into(),
                    arguments: serde_json::json!({ "query": "echo text" }),
                },
            )
            .await
            .expect("tool_search dispatch");
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content["tools"][0]["name"], "mcp.fake.echo");

        // Now the full definition is advertised and the tool callable;
        // the sibling deferred tool stays gated.
        let defs = registry.definitions();
        let echo = defs
            .iter()
            .find(|d| d.name == "mcp.fake.echo")
            .expect("activated def");
        assert!(echo.description.contains("Echo"), "{}", echo.description);
        assert!(echo.parameters["properties"]["text"].is_object());
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "d3".into(),
                    name: "mcp.fake.echo".into(),
                    arguments: serde_json::json!({ "text": "after activation" }),
                },
            )
            .await
            .expect("activated echo call");
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content["text"], serde_json::json!("after activation"));

        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "d4".into(),
                    name: "mcp.fake.fail".into(),
                    arguments: serde_json::json!({}),
                },
            )
            .await
            .expect("gated fail dispatch");
        assert!(out.is_error, "{out:?}");
        assert!(
            out.content["error"]
                .as_str()
                .expect("error")
                .contains("tool_search")
        );
    }

    #[test]
    fn definition_mapping_prefixes_server_name() {
        use super::fake_server::FakeMcpServer;
        let def = &FakeMcpServer::tool_defs()[0];
        let mapped = to_tool_definition("fake", def);
        assert_eq!(mapped.name, "mcp.fake.echo");
        assert!(mapped.description.contains("Echo"));
        assert_eq!(mapped.parameters["type"], serde_json::json!("object"));
    }

    #[test]
    fn call_result_mapping_handles_text_blocks_and_errors() {
        let ok = CallToolResult::success(vec![ContentBlock::text("hi there")]);
        let out = call_result_to_output(&ok);
        assert!(!out.is_error);
        assert_eq!(out.content["text"], serde_json::json!("hi there"));

        let err = CallToolResult::error(vec![ContentBlock::text("nope")]);
        let out = call_result_to_output(&err);
        assert!(out.is_error);
        assert_eq!(out.content["text"], serde_json::json!("nope"));
    }

    #[tokio::test]
    async fn ext20_codemode_tool_run_is_gated_until_activation() {
        let client = connect_in_process(test_server(Exposure::Codemode)).await;
        let mut registry = ToolRegistry::new();
        client.register_into(&mut registry).await.expect("register");
        // Reachable via the catalog (get_any) with no activation at all:
        // run() must refuse instead of forwarding to the server.
        let tool = registry
            .get_any("mcp.fake.echo")
            .expect("codemode tool in catalog");
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "ext20".into(),
        };
        let out = tool
            .run(&ctx, serde_json::json!({ "text": "ungated" }))
            .await
            .expect("gated run returns an output");
        assert!(
            out.is_error,
            "unactivated codemode tool must refuse: {out:?}"
        );
        assert!(
            out.content["error"]
                .as_str()
                .expect("error text")
                .contains("tool_search"),
            "{out:?}"
        );

        // Activation via the builtin tool_search (shared deferred store)
        // makes the same catalog handle callable.
        assert!(registry.contains("tool_search"));
        let out = registry
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "ext20-search".into(),
                    name: "tool_search".into(),
                    arguments: serde_json::json!({ "query": "echo text" }),
                },
            )
            .await
            .expect("tool_search dispatch");
        assert!(!out.is_error, "{out:?}");
        let out = tool
            .run(&ctx, serde_json::json!({ "text": "after activation" }))
            .await
            .expect("activated run");
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content["text"], serde_json::json!("after activation"));
    }

    #[tokio::test]
    async fn ext21_registration_collision_rolls_back_whole_server() {
        use crate::{Tool, ToolContext};
        use async_trait::async_trait;
        use primecortex_types::{Result as PcResult, ToolDefinition, ToolOutput};

        struct CollidingFail;
        #[async_trait]
        impl Tool for CollidingFail {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "mcp.fake.fail".to_owned(),
                    description: "pre-existing".to_owned(),
                    parameters: serde_json::json!({}),
                    requires_approval: false,
                    mutates: false,
                }
            }
            async fn run(
                &self,
                _ctx: &ToolContext,
                _arguments: serde_json::Value,
            ) -> PcResult<ToolOutput> {
                Ok(ToolOutput::ok(serde_json::json!("pre-existing")))
            }
        }

        let client = connect_in_process(test_server(Exposure::Direct)).await;
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(CollidingFail));
        let err = client
            .register_into(&mut registry)
            .await
            .expect_err("collision on second tool must fail registration");
        assert!(err.to_string().contains("mcp.fake.fail"), "got: {err}");
        assert!(
            registry.get_any("mcp.fake.echo").is_none(),
            "first tool must be rolled back, not left as a phantom"
        );
        assert!(registry.get_any("mcp.fake.fail").is_some());
    }

    #[tokio::test]
    async fn ext22_stdio_connect_to_silent_server_times_out() {
        // `cat` accepts spawn but never answers initialize.
        let server = McpServerConfig {
            name: "silent".to_owned(),
            command: "cat".to_owned(),
            args: Vec::new(),
            env: HashMap::new(),
            transport: McpTransport::Stdio,
            exposure: Exposure::Direct,
            mode: ProtocolMode::Session,
            trusted: false,
            tools: HashMap::new(),
            output_token_limit: None,
        };
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(25),
            McpClient::connect_stdio(server),
        )
        .await;
        assert!(
            matches!(res, Ok(Err(_))),
            "connect must fail with its own timeout, not hang"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(25),
            "connect timeout must bound the wait"
        );
    }

    #[test]
    fn ext23_structured_content_and_schema_obey_caps() {
        use super::client::{call_result_to_output_with_limit, to_tool_definition};
        use rmcp::model::{CallToolResult, ContentBlock, Tool as UpstreamTool};
        use std::sync::Arc;

        // Structured payload far above a 2-token (8-char) cap.
        let mut result = CallToolResult::success(vec![ContentBlock::text("small")]);
        result.structured_content = Some(serde_json::json!({
            "blob": "x".repeat(50_000),
        }));
        let out = call_result_to_output_with_limit(&result, Some(2));
        let serialized = serde_json::to_string(&out.content).expect("serialize");
        assert!(
            serialized.len() < 1_000,
            "structured content must be capped, got {} chars",
            serialized.len()
        );
        assert!(serialized.contains("truncated"), "{serialized:.200}");

        // Oversized input schema must not be adopted verbatim.
        let huge_schema = serde_json::json!({
            "type": "object",
            "description": "y".repeat(50_000),
            "properties": { "text": { "type": "string" } },
        })
        .as_object()
        .expect("obj")
        .clone();
        let def = UpstreamTool::new("echo", "desc", Arc::new(huge_schema));
        let mapped = to_tool_definition("fake", &def);
        let params = serde_json::to_string(&mapped.parameters).expect("params");
        assert!(
            params.len() < 40_000,
            "input schema must be capped, got {} chars",
            params.len()
        );
    }

    #[tokio::test]
    async fn stdio_subprocess_round_trip() {
        // Real subprocess over stdio using the dedicated fake binary.
        // Skipped gracefully if the binary was not built (cargo test
        // builds it as a [[bin]] of this crate).
        let exe = std::env::current_exe().expect("test exe");
        let dir = exe
            .parent()
            .and_then(|p| p.parent())
            .expect("target dir")
            .to_path_buf();
        let bin = dir.join("primecortex-mcp-fake");
        if !bin.exists() {
            eprintln!("skipping stdio test: {} not built", bin.display());
            return;
        }
        let server = McpServerConfig {
            name: "fake".to_owned(),
            command: bin.to_string_lossy().into_owned(),
            args: Vec::new(),
            env: HashMap::new(),
            transport: McpTransport::Stdio,
            exposure: Exposure::Direct,
            mode: ProtocolMode::Auto,
            trusted: false,
            tools: HashMap::new(),
            output_token_limit: None,
        };
        let client = McpClient::connect_stdio(server)
            .await
            .expect("connect stdio");
        let raw = client.list_tools_raw().await.expect("tools/list");
        assert_eq!(raw.len(), 2);
        let result = client
            .call_tool_raw("echo", serde_json::json!({ "text": "stdio works" }))
            .await
            .expect("tools/call");
        let out = call_result_to_output(&result);
        assert_eq!(out.content["text"], serde_json::json!("stdio works"));
        client.close().await.expect("close");
    }

    #[tokio::test]
    async fn http_transport_round_trip_against_local_server() {
        // Real streamable-HTTP MCP server (rmcp tower service + axum)
        // on loopback, serving the same synthetic fake handler.
        use super::config::McpTransport;
        use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
        use rmcp::transport::streamable_http_server::{
            StreamableHttpServerConfig, StreamableHttpService,
        };
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        let ct = CancellationToken::new();
        let config = StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_cancellation_token(ct.child_token());
        let service: StreamableHttpService<super::fake_server::FakeMcpServer, LocalSessionManager> =
            StreamableHttpService::new(
                || Ok(super::fake_server::FakeMcpServer),
                Arc::new(LocalSessionManager::default()),
                config,
            );
        let router = axum::Router::new().nest_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind http fixture");
        let addr = listener.local_addr().expect("addr");
        let server_ct = ct.clone();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move { server_ct.cancelled_owned().await })
                .await;
        });

        let server = McpServerConfig {
            name: "httpfake".to_owned(),
            command: String::new(),
            transport: McpTransport::Http {
                url: format!("http://{addr}/mcp"),
                auth_header: None,
                headers: HashMap::new(),
            },
            args: Vec::new(),
            env: HashMap::new(),
            exposure: Exposure::Direct,
            // Pin the pre-existing session-lifecycle HTTP fixture: this
            // test guards that the legacy path keeps working unchanged.
            mode: ProtocolMode::Session,
            trusted: false,
            tools: HashMap::new(),
            output_token_limit: None,
        };
        let connected = McpClient::connect_http(server).await;
        let result = async {
            let client = connected?;
            let raw = client.list_tools_raw().await?;
            assert_eq!(raw.len(), 2, "http tools/list");
            let call = client
                .call_tool_raw("echo", serde_json::json!({ "text": "over http" }))
                .await?;
            let out = call_result_to_output(&call);
            assert_eq!(out.content["text"], serde_json::json!("over http"));
            client.close().await
        }
        .await;
        ct.cancel();
        let _ = server_task.await;
        result.expect("http round trip must succeed");
    }

    #[allow(dead_code)]
    fn _unused(_t: Arc<dyn Tool>) {}
}

#[cfg(test)]
#[path = "dualstack_tests.rs"]
mod dualstack_tests;
