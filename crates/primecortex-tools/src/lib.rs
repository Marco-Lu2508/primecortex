//! Tool trait, registry and built-in tools.
//!
//! Built-ins (`fs.*`, `shell.run`, `git.*`, `web.*`) are added wave by wave;
//! the registry contract and `fs.*` land in phase 1 so the core loop and
//! evals have something real to drive.

pub mod builtins;
pub mod registry;

pub use builtins::ReadFileTool;
pub use registry::ToolRegistry;

use async_trait::async_trait;
use primecortex_types::{Result, ToolDefinition, ToolOutput};

/// Execution context handed to every tool run.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Working directory tools operate in.
    pub cwd: String,
    /// Session this run belongs to (for audit logs).
    pub session_id: String,
}

/// A callable tool.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Static definition advertised to the provider.
    fn definition(&self) -> ToolDefinition;

    /// Run the tool with validated JSON arguments.
    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput>;
}
