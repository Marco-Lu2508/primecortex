use super::*;
use crate::builtin_registry;
use crate::mcp_bridge::config::{Exposure, McpServerConfig, McpTransport};
use crate::mcp_bridge::{McpClient, call_result_to_output};
use rmcp::model::{ClientCapabilities, Implementation, InitializeRequestParams};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-serve-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

#[test]
fn tool_defs_advertise_registry_with_real_schemas() {
    let dir = temp_dir("defs");
    let server = PrimeCortexMcpServer::new(
        Arc::new(builtin_registry()),
        dir.to_string_lossy().into_owned(),
    );
    let defs = server.tool_defs();
    let names: Vec<&str> = defs.iter().map(|d| d.name.as_ref()).collect();
    for expected in [
        "fs.read",
        "image.read",
        "diff.view",
        "code.exec",
        "browser.fetch",
    ] {
        assert!(
            names.contains(&expected),
            "missing {expected}; got {names:?}"
        );
    }
    let read = defs
        .iter()
        .find(|d| d.name.as_ref() == "fs.read")
        .expect("fs.read def");
    assert_eq!(read.input_schema["type"], serde_json::json!("object"));
    assert!(
        read.input_schema
            .get("properties")
            .and_then(|p| p.get("path"))
            .is_some()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// End-to-end: our own serve handler over a duplex pipe, driven by
/// our own MCP client — list, call fs.read, gated tool refused.
#[tokio::test]
async fn serve_handler_round_trips_over_duplex_pipe() {
    use rmcp::service::RoleServer;
    use rmcp::transport::async_rw::AsyncRwTransport;

    let dir = temp_dir("roundtrip");
    let dir_str = dir.to_string_lossy().into_owned();
    std::fs::write(dir.join("hello.txt"), "serve hello\n").expect("fixture");

    let (client_io, server_io) = tokio::io::duplex(8192);
    let (server_r, server_w) = tokio::io::split(server_io);
    tokio::spawn(async move {
        let transport = AsyncRwTransport::<RoleServer, _, _>::new(server_r, server_w);
        if let Ok(service) = rmcp::serve_server(
            PrimeCortexMcpServer::new(Arc::new(builtin_registry()), dir_str),
            transport,
        )
        .await
        {
            let _ = service.waiting().await;
        }
    });
    let (client_r, mut client_w) = tokio::io::split(client_io);
    let _ = &mut client_w;
    let client_info = InitializeRequestParams::new(
        ClientCapabilities::default(),
        Implementation::new("primecortex-test", "0.1.0"),
    );
    let service = rmcp::serve_client(client_info, (client_r, client_w))
        .await
        .expect("initialize handshake");
    let config = McpServerConfig {
        name: "self".to_owned(),
        command: String::new(),
        args: Vec::new(),
        env: HashMap::new(),
        transport: McpTransport::Stdio,
        exposure: Exposure::Direct,
        mode: crate::mcp_bridge::ProtocolMode::Session,
        trusted: false,
        tools: HashMap::new(),
        output_token_limit: None,
    };
    let client = McpClient::from_running_service_for_test(service, config);

    let raw = client.list_tools_raw().await.expect("tools/list");
    let names: Vec<&str> = raw.iter().map(|t| t.name.as_ref()).collect();
    assert!(names.contains(&"fs.read"), "got: {names:?}");
    assert!(names.contains(&"image.read"), "got: {names:?}");

    // fs.read round-trip: content JSON text block.
    let result = client
        .call_tool_raw("fs.read", serde_json::json!({"path": "hello.txt"}))
        .await
        .expect("fs.read call");
    assert!(!result.is_error.unwrap_or(false));
    let out = call_result_to_output(&result);
    let text = out.content["text"].as_str().expect("text block");
    assert!(text.contains("serve hello"), "got: {text}");

    // Approval-gated tool: refused as tool-level error, never run.
    let result = client
        .call_tool_raw(
            "shell.run",
            serde_json::json!({"command": "echo should-not-run"}),
        )
        .await
        .expect("gated call must return (not hang)");
    assert!(result.is_error.unwrap_or(false), "gated tool must error");
    let out = call_result_to_output(&result);
    assert!(
        out.content["text"]
            .as_str()
            .expect("text")
            .contains("requires host approval"),
        "got: {}",
        out.content
    );

    // Unknown tool: protocol error.
    assert!(
        client
            .call_tool_raw("nope-tool", serde_json::json!({}))
            .await
            .is_err()
    );

    client.close().await.expect("close");
    let _ = std::fs::remove_dir_all(&dir);
}
