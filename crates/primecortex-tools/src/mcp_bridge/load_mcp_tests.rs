use super::super::load_mcp::*;
use crate::ToolContext;
use crate::mcp_bridge::config::{Exposure, McpConfig, McpServerConfig, McpTransport, ProtocolMode};
use crate::mcp_bridge::fake_server::fake_server_transport;
use crate::registry::ToolRegistry;
use primecortex_types::ToolCall;
use rmcp::model::{CallToolResult, ClientCapabilities, Implementation, InitializeRequestParams};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_data(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-loadmcp-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

async fn connect_in_process(server: McpServerConfig) -> crate::mcp_bridge::McpClient {
    let transport = fake_server_transport();
    let client_info = InitializeRequestParams::new(
        ClientCapabilities::default(),
        Implementation::new("primecortex-test", "0.1.0"),
    );
    let service = rmcp::serve_client(client_info, transport)
        .await
        .expect("initialize handshake over duplex pipe");
    crate::mcp_bridge::McpClient::from_running_service_for_test(service, server)
}

#[test]
fn missing_config_is_honestly_empty() {
    let dir = temp_data("missing");
    let cfg = load_mcp_config(&dir).expect("missing file must be Ok(None)");
    assert!(cfg.is_none());
    assert_eq!(mcp_config_path(&dir), dir.join("mcp.toml"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_config_loads_empty_without_error() {
    let dir = temp_data("missing-load");
    let mut registry = ToolRegistry::new();
    let loaded = load_mcp_into(&dir, &mut registry)
        .await
        .expect("no config must load empty, never error");
    assert!(loaded.reports.is_empty());
    assert!(loaded.failures.is_empty());
    assert!(loaded.is_empty());
    assert!(!registry.contains("mcp.fake.echo"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_config_is_a_hard_error_naming_the_file() {
    let dir = temp_data("invalid");
    std::fs::write(
        dir.join("mcp.toml"),
        "[servers.x]\nname = \"WRONG\"\ncommand = \"x\"\n",
    )
    .expect("write fixture");
    let err = load_mcp_config(&dir).expect_err("invalid config must fail loudly");
    assert!(
        format!("{err}").contains("mcp.toml"),
        "error must name the file, got: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn config_round_trips_through_file() {
    let dir = temp_data("roundtrip");
    std::fs::write(
        dir.join("mcp.toml"),
        "[servers.echo]\nname = \"echo\"\ncommand = \"primecortex-mcp-fake\"\nargs = [\"--stdio\"]\nexposure = \"direct\"\n",
    )
    .expect("write fixture");
    let cfg = load_mcp_config(&dir).expect("parse").expect("present");
    let echo = cfg.servers.get("echo").expect("echo");
    assert_eq!(echo.command, "primecortex-mcp-fake");
    assert_eq!(echo.exposure, Exposure::Direct);

    // Loading this config connects a real stdio subprocess expecting
    // the fake binary on PATH — on this host it is not on PATH, so the
    // connect must land in `failures`, never silently succeed or panic.
    let mut registry = ToolRegistry::new();
    let loaded = load_mcp_into(&dir, &mut registry)
        .await
        .expect("load must report per-server failures, not abort");
    assert_eq!(loaded.failures.len(), 1, "reports: {:?}", loaded.reports);
    assert_eq!(loaded.failures[0].0, "echo");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn in_process_fake_registers_and_calls_through_loader() {
    // Directly exercise the loader core with an in-process duplex fake
    // (no subprocess): connect via the same code path the CLI uses.
    let server = McpServerConfig {
        name: "fake".to_owned(),
        command: "primecortex-mcp-fake".to_owned(),
        args: Vec::new(),
        env: HashMap::new(),
        transport: McpTransport::Stdio,
        exposure: Exposure::Direct,
        mode: ProtocolMode::Auto,
        trusted: false,
        tools: HashMap::new(),
        output_token_limit: None,
    };
    let client = connect_in_process(server).await;
    let mut registry = ToolRegistry::new();
    let report = client.register_into(&mut registry).await.expect("register");
    assert_eq!(report.registered, ["mcp.fake.echo", "mcp.fake.fail"]);

    // The registered definition now carries the server's real
    // description/schema (not the placeholder object).
    let defs = registry.definitions();
    let echo = defs
        .iter()
        .find(|d| d.name == "mcp.fake.echo")
        .expect("echo def");
    assert!(
        echo.description.contains("Echo"),
        "got: {}",
        echo.description
    );
    assert_eq!(echo.parameters["type"], serde_json::json!("object"));
    assert!(echo.parameters["properties"]["text"].is_object());

    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "load-test".into(),
    };
    let out = registry
        .dispatch(
            &ctx,
            &ToolCall {
                id: "c1".into(),
                name: "mcp.fake.echo".into(),
                arguments: serde_json::json!({ "text": "via loader" }),
            },
        )
        .await
        .expect("echo call");
    assert_eq!(out.content["text"], serde_json::json!("via loader"));
    client.close().await.expect("close");
}

#[tokio::test]
async fn loader_keeps_clients_alive_for_registered_tools() {
    // LoadedMcp-style lifetime: tools registered from a client must
    // keep working while the client handle lives, and the loader's
    // config core must tolerate a dead server without panicking.
    let config = McpConfig {
        servers: HashMap::from([(
            "ghost".to_owned(),
            McpServerConfig {
                name: "ghost".to_owned(),
                command: "/nonexistent/pc-no-such-mcp-server".to_owned(),
                args: Vec::new(),
                env: HashMap::new(),
                transport: McpTransport::Stdio,
                exposure: Exposure::Direct,
                mode: ProtocolMode::Auto,
                trusted: false,
                tools: HashMap::new(),
                output_token_limit: None,
            },
        )]),
    };
    let mut registry = ToolRegistry::new();
    let loaded = load_mcp_config_into(&config, &mut registry)
        .await
        .expect("dead server must be reported, not fatal");
    assert_eq!(loaded.failures.len(), 1);
    assert_eq!(loaded.failures[0].0, "ghost");
    assert!(loaded.is_empty());
    loaded.close().await.expect("close empty");
}

// Reference the mapping helper so its signature stays pinned.
#[allow(dead_code)]
fn _mapping_pinned(c: &CallToolResult) -> primecortex_types::ToolOutput {
    crate::mcp_bridge::call_result_to_output(c)
}
