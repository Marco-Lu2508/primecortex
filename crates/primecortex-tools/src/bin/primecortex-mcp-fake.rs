//! `primecortex-mcp-fake` — deterministic fake MCP stdio server for tests.
//!
//! Speaks the real MCP protocol (via `rmcp` over stdio) with two
//! synthetic tools (`echo`, `fail`). Used by the `primecortex-tools`
//! subprocess test to exercise the client against a real child process.
//! Never call this in production paths; it exists so tests need no
//! network and no third-party server.

use primecortex_tools::mcp_bridge::FakeMcpServer;
use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let service = FakeMcpServer.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}
