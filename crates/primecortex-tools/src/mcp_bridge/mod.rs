//! MCP integration: `rmcp` stdio client, server config (TOML), exposure
//! modes, and a tool bridge into [`crate::ToolRegistry`].
//!
//! Test support: [`fake_server`] is an in-process `rmcp` server (real
//! protocol over a duplex pipe, no subprocess, no network) used by the
//! client tests; the `primecortex-mcp-fake` binary (same handler) backs
//! the subprocess stdio test.

pub mod client;
pub mod config;
pub mod fake_server;

pub use client::{
    McpClient, McpTool, RegisterReport, call_result_to_output, list_tools_once, to_tool_definition,
};
pub use config::{Exposure, McpConfig, McpServerConfig};
pub use fake_server::FakeMcpServer;

#[cfg(test)]
mod tests {
    use super::client::{McpClient, call_result_to_output, to_tool_definition};
    use super::config::{Exposure, McpServerConfig};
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
            exposure,
            tools: HashMap::new(),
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
    async fn deferred_and_hidden_register_nothing() {
        for mode in [Exposure::Deferred, Exposure::Hidden, Exposure::Codemode] {
            let client = connect_in_process(test_server(mode)).await;
            let mut registry = ToolRegistry::new();
            let report = client.register_into(&mut registry).await.expect("register");
            assert!(report.registered.is_empty(), "{mode:?}");
            assert_eq!(report.skipped.len(), 2, "{mode:?}");
            assert!(report.skipped.iter().all(|(_, m)| *m == mode));
            assert!(!registry.contains("mcp.fake.echo"));
        }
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
            exposure: Exposure::Direct,
            tools: HashMap::new(),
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

    #[allow(dead_code)]
    fn _unused(_t: Arc<dyn Tool>) {}
}
