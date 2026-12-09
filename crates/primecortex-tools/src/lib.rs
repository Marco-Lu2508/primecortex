//! Tool trait, registry and built-in tools.
//!
//! Phase-1 built-ins: `fs.read`, `fs.write`, `fs.edit`, `fs.ls`,
//! `fs.grep`, `shell.run` (approval-gated), `git.status`, `git.diff`,
//! `git.log` — plus `web.fetch`, `web.search` and the `Unsupported`
//! `browser.fetch` placeholder. All registered by [`builtin_registry`]
//! so callers wire them with one line. The registry contract lands in
//! phase 1 so the core loop and evals have something real to drive.

pub mod builtins;
pub mod mcp_bridge;
pub mod registry;

pub use builtins::{
    BrowserFetchTool, EditFileTool, GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool,
    GrepTool, ListDirTool, ReadFileTool, ShellRunTool, WebFetchTool, WebSearchTool, WriteFileTool,
};
pub use registry::ToolRegistry;

/// Build a [`ToolRegistry`] pre-populated with every built-in:
/// `fs.read`, `fs.write`, `fs.edit`, `fs.ls`, `fs.grep`, `shell.run`,
/// `git.status`, `git.diff`, `git.log`, `git.commit`, `web.fetch`,
/// `web.search`, `browser.fetch`.
#[must_use]
pub fn builtin_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(std::sync::Arc::new(ReadFileTool));
    registry.register(std::sync::Arc::new(WriteFileTool));
    registry.register(std::sync::Arc::new(EditFileTool));
    registry.register(std::sync::Arc::new(ListDirTool));
    registry.register(std::sync::Arc::new(GrepTool));
    registry.register(std::sync::Arc::new(ShellRunTool));
    registry.register(std::sync::Arc::new(GitStatusTool));
    registry.register(std::sync::Arc::new(GitDiffTool));
    registry.register(std::sync::Arc::new(GitLogTool));
    registry.register(std::sync::Arc::new(GitCommitTool));
    registry.register(std::sync::Arc::new(WebFetchTool));
    registry.register(std::sync::Arc::new(WebSearchTool));
    // Honest placeholder: browser automation (JS rendering) is planned
    // for a later phase, so `browser.fetch` always returns
    // `Unsupported` — registering it lets UIs hide/disable the control
    // instead of the tool silently missing or faking results.
    registry.register(std::sync::Arc::new(BrowserFetchTool));
    registry
}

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
