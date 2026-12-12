//! Named tool registry with dispatch and approval gating.

use super::{Tool, ToolContext};
use primecortex_types::{PrimeCortexError, Result, ToolCall, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::sync::Arc;

/// All tools the agent may call, keyed by name.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a tool (later registration replaces an earlier one).
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.definition().name, tool);
    }

    /// Replace whatever is registered under `name` with `tool` while
    /// keeping `name` as the advertised name (definitions stay stable;
    /// used by the ACP host-fs delegation wrapper).
    pub fn register_replacing(&mut self, name: &str, tool: Arc<dyn Tool>) {
        self.tools.insert(name.to_owned(), tool);
    }

    /// Definitions for the provider, sorted by name (stable prompt prefix).
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut defs: Vec<ToolDefinition> = self.tools.values().map(|t| t.definition()).collect();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    }

    /// The registered tool under `name`, if any (for wrapping).
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// Whether a tool name is registered.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Dispatch one call. Approval gating is the caller's job: the registry
    /// only reports `requires_approval` via [`ToolRegistry::definitions`].
    pub async fn dispatch(&self, ctx: &ToolContext, call: &ToolCall) -> Result<ToolOutput> {
        let Some(tool) = self.tools.get(&call.name) else {
            return Err(PrimeCortexError::NotFound(format!(
                "unknown tool: {}",
                call.name
            )));
        };
        tool.run(ctx, call.arguments.clone()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::ReadFileTool;
    use std::sync::Arc;

    #[tokio::test]
    async fn unknown_tool_is_not_found() {
        let reg = ToolRegistry::new();
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s1".into(),
        };
        let call = ToolCall {
            id: "c1".into(),
            name: "nope".into(),
            arguments: serde_json::json!({}),
        };
        let err = reg.dispatch(&ctx, &call).await.expect_err("must fail");
        assert!(matches!(err, PrimeCortexError::NotFound(_)));
    }

    #[test]
    fn definitions_are_sorted_by_name() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let defs = reg.definitions();
        assert_eq!(defs[0].name, "fs.read");
    }
}
