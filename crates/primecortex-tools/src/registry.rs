//! Named tool registry with dynamic lazy/deferred activation, dispatch, and approval gating.
//!
//! Tools registered via [`ToolRegistry::register`] are immediately advertised in
//! [`ToolRegistry::definitions`]. Tools registered via [`ToolRegistry::register_deferred`]
//! stay completely hidden from `definitions()` (**zero name-leak**) until activated
//! on demand via [`ToolRegistry::activate_deferred`] (or invoked via Code Mode).

use super::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolCall, ToolDefinition, ToolOutput};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};

/// Verdict returned by a [`CallGate`] for one inner Code Mode call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateVerdict {
    /// The inner call may run.
    Allow,
    /// The inner call is refused; the string explains why to the caller.
    Deny(String),
}

impl GateVerdict {
    /// Whether this verdict allows the call.
    #[must_use]
    pub const fn is_allow(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// Authorization hook for tools invoked *inside* `codemode.execute`
/// scripts.
///
/// The agent core owns rules, approval prompts, hooks and the audit
/// ledger; the tools crate cannot reach them from inside a script, so
/// the core wires its real policy through this trait (see
/// `CodeModeExecuteTool::with_gate`). Without a gate, Code Mode
/// refuses inner calls to tools that require approval or mutate
/// state — a script must never be a way around the approval flow.
#[async_trait]
pub trait CallGate: Send + Sync {
    /// Decide whether the inner call to `def` with `args` may run.
    async fn authorize(&self, def: &ToolDefinition, args: &serde_json::Value) -> GateVerdict;
}

#[derive(Default)]
struct DeferredLayer {
    tools: HashMap<String, Arc<dyn Tool>>,
    activated: BTreeSet<String>,
}

/// All tools the agent may call, keyed by name, with an optional dynamic
/// lazy/deferred layer that hides unactivated tool schemas & names from the model.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    deferred: Arc<RwLock<DeferredLayer>>,
}

impl ToolRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register an eagerly visible tool (later registration replaces an earlier one).
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.definition().name, tool);
    }

    /// Register an eagerly visible tool, failing on a name collision
    /// instead of silently replacing the tool already registered
    /// under that name. Use [`Self::register_replacing`] when
    /// replacement is the point (host wrappers).
    pub fn try_register(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.definition().name;
        if self.tools.contains_key(&name) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "tool registry: a tool named `{name}` is already registered (refusing silent replace)"
            )));
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    /// Register a lazy/deferred tool that is **hidden** from [`Self::definitions`]
    /// (zero name-leak, zero schema tokens) until [`Self::activate_deferred`] is called.
    pub fn register_deferred(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        if let Ok(mut guard) = self.deferred.write() {
            guard.tools.insert(name, tool);
        }
    }

    /// Register a lazy/deferred tool even through a shared `&self` reference.
    pub fn register_deferred_shared(&self, tool: Arc<dyn Tool>) {
        let name = tool.definition().name;
        if let Ok(mut guard) = self.deferred.write() {
            guard.tools.insert(name, tool);
        }
    }

    /// Register a lazy/deferred tool through a shared `&self`,
    /// failing on a name collision instead of silently replacing the
    /// deferred tool already held under that name.
    pub fn try_register_deferred_shared(&self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.definition().name;
        let mut guard = self
            .deferred
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if guard.tools.contains_key(&name) || self.tools.contains_key(&name) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "tool registry: a tool named `{name}` is already registered (refusing silent replace)"
            )));
        }
        guard.tools.insert(name, tool);
        Ok(())
    }

    /// Activate one deferred tool by exact name so subsequent [`Self::definitions`]
    /// snapshots expose its real schema and [`Self::dispatch`] allows calling it.
    pub fn activate_deferred(&self, name: &str) -> bool {
        let Ok(mut guard) = self.deferred.write() else {
            return false;
        };
        if guard.tools.contains_key(name) {
            guard.activated.insert(name.to_owned());
            true
        } else {
            false
        }
    }

    /// Replace whatever is registered under `name` with `tool` while
    /// keeping `name` as the advertised name (definitions stay stable;
    /// used by the ACP host-fs delegation wrapper).
    pub fn register_replacing(&mut self, name: &str, tool: Arc<dyn Tool>) {
        self.tools.insert(name.to_owned(), tool);
    }

    /// Definitions currently advertised to the provider (active + activated deferred),
    /// sorted by name (stable prompt prefix). Unactivated deferred proxies are
    /// omitted completely (zero-leak: 0 prompt tokens until `tool_search` activates them).
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut by_name: HashMap<String, ToolDefinition> = self
            .tools
            .values()
            .filter(|t| !t.is_hidden_deferred())
            .map(|t| {
                let d = t.definition();
                (d.name.clone(), d)
            })
            .collect();
        if let Ok(guard) = self.deferred.read() {
            for name in &guard.activated {
                if let Some(tool) = guard.tools.get(name) {
                    let d = tool.definition();
                    by_name.entry(d.name.clone()).or_insert(d);
                }
            }
        }
        let mut defs: Vec<ToolDefinition> = by_name.into_values().collect();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    }

    /// True if any registered tool is already a deferred proxy.
    #[must_use]
    pub fn has_deferred_proxies(&self) -> bool {
        self.tools.values().any(|t| t.is_deferred_proxy())
    }

    /// Full catalog definitions (active + ALL deferred tools, even unactivated ones).
    /// Used inside `codemode.search` and `tool_search` so the model can discover
    /// hidden tools without paying for their schemas in the main prompt.
    #[must_use]
    pub fn all_catalog_definitions(&self) -> Vec<ToolDefinition> {
        let mut by_name: HashMap<String, ToolDefinition> = self
            .tools
            .values()
            .map(|t| {
                let d = t.definition();
                (d.name.clone(), d)
            })
            .collect();
        if let Ok(guard) = self.deferred.read() {
            for tool in guard.tools.values() {
                let d = tool.definition();
                by_name.entry(d.name.clone()).or_insert(d);
            }
        }
        let mut defs: Vec<ToolDefinition> = by_name.into_values().collect();
        defs.sort_by(|a, b| a.name.cmp(&b.name));
        defs
    }

    /// Count of hidden (not yet activated) deferred tools.
    #[must_use]
    pub fn hidden_deferred_count(&self) -> usize {
        let Ok(guard) = self.deferred.read() else {
            return 0;
        };
        guard
            .tools
            .keys()
            .filter(|k| !guard.activated.contains(*k))
            .count()
    }

    /// Search across the full tool catalog (active + deferred), ranked by relevance.
    #[must_use]
    pub fn search_catalog(&self, query: &str, limit: usize) -> Vec<ToolDefinition> {
        let tokens: Vec<String> = query
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.' && c != '-')
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        let all = self.all_catalog_definitions();
        if tokens.is_empty() {
            return all.into_iter().take(limit.max(1)).collect();
        }
        let mut scored: Vec<(usize, ToolDefinition)> = all
            .into_iter()
            .filter_map(|def| {
                let name_l = def.name.to_ascii_lowercase();
                let desc_l = def.description.to_ascii_lowercase();
                let mut score = 0usize;
                for tok in &tokens {
                    if name_l == *tok {
                        score += 10;
                    } else if name_l.contains(tok) {
                        score += 4;
                    }
                    if desc_l.contains(tok) {
                        score += 2;
                    }
                }
                if score > 0 { Some((score, def)) } else { None }
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        scored
            .into_iter()
            .take(limit.max(1))
            .map(|(_, d)| d)
            .collect()
    }

    /// The registered tool under `name`, if visible (eager or activated deferred).
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(t) = self.tools.get(name) {
            return Some(Arc::clone(t));
        }
        if let Ok(guard) = self.deferred.read()
            && guard.activated.contains(name)
            && let Some(t) = guard.tools.get(name)
        {
            return Some(Arc::clone(t));
        }
        None
    }

    /// Look up any tool in the catalog (including unactivated deferred tools, for Code Mode).
    #[must_use]
    pub fn get_any(&self, name: &str) -> Option<Arc<dyn Tool>> {
        if let Some(t) = self.tools.get(name) {
            return Some(Arc::clone(t));
        }
        if let Ok(guard) = self.deferred.read()
            && let Some(t) = guard.tools.get(name)
        {
            return Some(Arc::clone(t));
        }
        None
    }

    /// Whether a tool name is currently active/visible.
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Dispatch one call against active (or activated deferred) tools.
    pub async fn dispatch(&self, ctx: &ToolContext, call: &ToolCall) -> Result<ToolOutput> {
        let Some(tool) = self.get(&call.name) else {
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
    use crate::builtins::{ReadFileTool, WriteFileTool};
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

    #[test]
    fn deferred_tools_have_zero_name_leak_until_activated() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        reg.register_deferred(Arc::new(WriteFileTool));

        // Zero name-leak in prompt definitions before activation.
        let visible_names: Vec<String> = reg.definitions().into_iter().map(|d| d.name).collect();
        assert_eq!(visible_names, vec!["fs.read"]);
        assert_eq!(reg.hidden_deferred_count(), 1);
        assert!(!reg.contains("fs.write"));

        // Discoverable via catalog search.
        let hits = reg.search_catalog("write file", 5);
        assert!(hits.iter().any(|d| d.name == "fs.write"));

        // Activation exposes it on the very next definitions() snapshot.
        assert!(reg.activate_deferred("fs.write"));
        assert_eq!(reg.hidden_deferred_count(), 0);
        assert!(reg.contains("fs.write"));
        let after: Vec<String> = reg.definitions().into_iter().map(|d| d.name).collect();
        assert_eq!(after, vec!["fs.read", "fs.write"]);
    }

    #[test]
    fn try_register_rejects_name_collisions() {
        let mut reg = ToolRegistry::new();
        reg.try_register(Arc::new(ReadFileTool))
            .expect("first registration");
        let err = reg
            .try_register(Arc::new(ReadFileTool))
            .expect_err("collision must be an error, not a silent replace");
        assert!(err.to_string().contains("fs.read"), "got: {err}");
        reg.try_register_deferred_shared(Arc::new(WriteFileTool))
            .expect("first deferred registration");
        let err = reg
            .try_register_deferred_shared(Arc::new(WriteFileTool))
            .expect_err("deferred collision must be an error");
        assert!(err.to_string().contains("fs.write"), "got: {err}");
    }
}
