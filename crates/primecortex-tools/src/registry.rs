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

/// Static capability facts about a tool (finding A6/A16): what a call
/// can do to the outside world, independent of its current arguments.
///
/// - `egress`: the call can send data out or act on the outside world
///   (network fetches, shell/code execution, MCP calls, delegations).
///   The lethal-trifecta policy keys on this flag instead of tool-name
///   prefixes, so new tools are classified in one place
///   ([`ToolCapabilities::derive_from_definition`]) instead of being
///   missed by a prefix list.
/// - `interactive`: the call drives a live interactive surface
///   (PTY sessions, browser sessions, computer control) whose state
///   changes between calls — repeats of such a call are not the same
///   action twice, and speculative pre-dispatch must not run them.
/// - `idempotent_read`: the call only reads local state and repeating
///   it with the same arguments returns the same result; safe for
///   speculative pre-dispatch and parallel batching.
///
/// Every flag defaults to `false` (the local, non-interactive,
/// non-idempotent default); [`ToolRegistry::capabilities`] derives
/// the known-tool classifications by name (see
/// [`ToolCapabilities::derive_from_definition`]) and individual tools
/// override [`Tool::capabilities`] where their own behaviour is known
/// more precisely than the name rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolCapabilities {
    /// The call can reach outside the workspace (network, processes,
    /// remote services, spawned agents).
    pub egress: bool,
    /// The call drives a live interactive surface whose state changes
    /// between invocations (PTY, browser session, computer control).
    pub interactive: bool,
    /// Repeating the call with identical arguments is a pure read:
    /// no state change, same result.
    pub idempotent_read: bool,
}

impl ToolCapabilities {
    /// Explicit capability set.
    #[must_use]
    pub const fn new(egress: bool, interactive: bool, idempotent_read: bool) -> Self {
        Self {
            egress,
            interactive,
            idempotent_read,
        }
    }

    /// Capabilities inferred from a [`ToolDefinition`] alone.
    ///
    /// This is the single classification table the guardrails consume:
    /// well-known names get their honest class here (web/browser/MCP
    /// egress, shell/code/programmatic egress + interactive,
    /// `codemode.execute` and `subagent.delegate` egress, git network
    /// subcommands egress, native-plugin prefixes egress), and the
    /// known local read tools get `idempotent_read`. Unknown names
    /// get the conservative local default (no flags) — capabilities
    /// are a classification for policy that already denies unknown
    /// tools, never a trust grant.
    #[must_use]
    pub fn derive_from_definition(def: &ToolDefinition) -> Self {
        let name = def.name.as_str();
        // Egress: network-reaching families and exact tools that can
        // act on the outside world.
        let egress = name.starts_with("web.")
            || name.starts_with("browser.")
            || name.starts_with("mcp.")
            || name.starts_with("a2a.")
            // Paid media families send billable requests with operator
            // credentials (TOOLS-9); `image.read` stays local.
            || name.starts_with("video.")
            || name.starts_with("music.")
            || name.starts_with("vision.")
            || name.starts_with("voice.")
            || matches!(name, "image.generate" | "image.edit")
            || matches!(
                name,
                "shell.run"
                    | "shell.open"
                    | "shell.write"
                    | "code.exec"
                    | "programmatic"
                    | "codemode.execute"
                    | "subagent.delegate"
                    | "vault.sync"
                    | "team.share"
            )
            || NATIVE_PLUGIN_EGRESS_PREFIXES
                .iter()
                .any(|p| name.starts_with(p))
            || is_git_network_tool(name);
        // Interactive: live surfaces whose state moves between calls.
        let interactive = name.starts_with("browser.")
            || name.starts_with("shell.")
            || matches!(
                name,
                "programmatic" | "computer.click" | "computer.type" | "clarify"
            );
        // Idempotent local reads: known read-only tools whose repeat
        // with identical arguments changes nothing.
        let idempotent_read =
            !def.mutates && !def.requires_approval && IDEMPOTENT_READ_TOOLS.contains(&name);
        Self {
            egress,
            interactive,
            idempotent_read,
        }
    }
}

/// Native-plugin tool prefixes whose calls reach a remote service
/// (`github.*`, `gmail.*`, ...). Plugin tools are registered under
/// `<prefix>.<action>` names by the native/enterprise plugin loaders;
/// a remote-service call is egress by construction.
const NATIVE_PLUGIN_EGRESS_PREFIXES: &[&str] = &[
    "github.",
    "gmail.",
    "gdrive.",
    "gcal.",
    "gdocs.",
    "gsheets.",
    "gcp.",
    "outlook.",
    "msteams.",
    "onedrive.",
    "sharepoint.",
    "slack.",
    "notion.",
    "discord.",
    "telegram.",
    "linear.",
    "email.",
];

/// Git subcommand names that reach a remote (`git.push`, `git.fetch`,
/// ...). The built-in git tools are local-only (`git.status` etc.);
/// this keeps a future network git tool classified egress by name.
const GIT_NETWORK_SUBCOMMANDS: &[&str] = &["push", "fetch", "pull", "clone", "remote", "ls-remote"];

fn is_git_network_tool(name: &str) -> bool {
    name.strip_prefix("git.")
        .is_some_and(|sub| GIT_NETWORK_SUBCOMMANDS.contains(&sub))
}

/// Known local read tools that are safe to pre-dispatch speculatively
/// and to batch in parallel: pure reads of workspace/session state.
const IDEMPOTENT_READ_TOOLS: &[&str] = &[
    "fs.read",
    "fs.ls",
    "fs.grep",
    "diff.view",
    "repo.map",
    "git.status",
    "git.diff",
    "git.log",
    "todo.list",
    "image.read",
    "memory.recall",
    "memory.graph",
    "session.search",
    "skill.list",
    "skill.view",
    "codemode.search",
    "tool_search",
];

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
///
/// Clone semantics (TOOLS-16 follow-up): `Clone` is a snapshot copy of
/// the eager tool map — per-turn/per-session clones (stateless web
/// turns, subagent attach, codemode-gate rewiring) register tools into
/// their copy without leaking into the long-lived base registry or
/// sibling clones. The deferred layer stays shared (activation state
/// is process-global by design). The one exception is Code Mode: it
/// needs to see tools registered into its home registry *after* it was
/// created (eager MCP tools), so codemode registration uses
/// [`ToolRegistry::live_view`] instead of `clone`.
#[derive(Default)]
pub struct ToolRegistry {
    tools: Arc<RwLock<HashMap<String, Arc<dyn Tool>>>>,
    deferred: Arc<RwLock<DeferredLayer>>,
}

impl Clone for ToolRegistry {
    fn clone(&self) -> Self {
        Self {
            tools: Arc::new(RwLock::new(self.tools_read().clone())),
            deferred: Arc::clone(&self.deferred),
        }
    }
}

impl ToolRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A live view of this registry: shares the eager tool map (and
    /// the deferred layer), so registrations into either registry are
    /// visible through both. Reserved for Code Mode, whose tools must
    /// discover tools registered into their home registry after the
    /// codemode tools were created (TOOLS-16); every other caller
    /// uses `clone()` (snapshot copy) so per-turn/per-session
    /// registrations never leak across sessions.
    #[must_use]
    pub(crate) fn live_view(&self) -> Self {
        Self {
            tools: Arc::clone(&self.tools),
            deferred: Arc::clone(&self.deferred),
        }
    }

    fn tools_read(&self) -> std::sync::RwLockReadGuard<'_, HashMap<String, Arc<dyn Tool>>> {
        self.tools.read().unwrap_or_else(|e| e.into_inner())
    }

    fn tools_write(&self) -> std::sync::RwLockWriteGuard<'_, HashMap<String, Arc<dyn Tool>>> {
        self.tools.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Register an eagerly visible tool (later registration replaces an earlier one).
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools_write().insert(tool.definition().name, tool);
    }

    /// Remove an eagerly visible tool.
    pub fn unregister(&mut self, name: &str) {
        self.tools_write().remove(name);
    }

    /// Register an eagerly visible tool, failing on a name collision
    /// instead of silently replacing the tool already registered
    /// under that name. Use [`Self::register_replacing`] when
    /// replacement is the point (host wrappers).
    pub fn try_register(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        let name = tool.definition().name;
        let mut guard = self.tools_write();
        if guard.contains_key(&name) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "tool registry: a tool named `{name}` is already registered (refusing silent replace)"
            )));
        }
        guard.insert(name, tool);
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
        let mut guard = self.deferred.write().unwrap_or_else(|e| e.into_inner());
        if guard.tools.contains_key(&name) || self.tools_read().contains_key(&name) {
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
        self.tools_write().insert(name.to_owned(), tool);
    }

    /// Definitions currently advertised to the provider (active + activated deferred),
    /// sorted by name (stable prompt prefix). Unactivated deferred proxies are
    /// omitted completely (zero-leak: 0 prompt tokens until `tool_search` activates them).
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let mut by_name: HashMap<String, ToolDefinition> = self
            .tools_read()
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
        self.tools_read().values().any(|t| t.is_deferred_proxy())
    }

    /// Full catalog definitions (active + ALL deferred tools, even unactivated ones).
    /// Used inside `codemode.search` and `tool_search` so the model can discover
    /// hidden tools without paying for their schemas in the main prompt.
    #[must_use]
    pub fn all_catalog_definitions(&self) -> Vec<ToolDefinition> {
        let mut by_name: HashMap<String, ToolDefinition> = self
            .tools_read()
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

    /// Count of hidden (not yet activated) deferred tools: the
    /// registry deferred layer PLUS deferred proxies registered as
    /// ordinary tools (Smart-profile [`crate::DeferredBuiltinTool`]s,
    /// which hide via `is_hidden_deferred`). The proxy term is load-
    /// bearing (T28 F1): a fingerprint that only counted the layer
    /// never moved when `tool_search` activated Smart proxies, so
    /// cached definition snapshots stayed stale for the whole turn.
    #[must_use]
    pub fn hidden_deferred_count(&self) -> usize {
        let layer = match self.deferred.read() {
            Ok(guard) => guard
                .tools
                .keys()
                .filter(|k| !guard.activated.contains(*k))
                .count(),
            Err(poisoned) => {
                let guard = poisoned.into_inner();
                guard
                    .tools
                    .keys()
                    .filter(|k| !guard.activated.contains(*k))
                    .count()
            }
        };
        let proxies = self
            .tools_read()
            .values()
            .filter(|t| t.is_hidden_deferred())
            .count();
        layer + proxies
    }

    /// Fingerprint of everything that can change
    /// [`Self::definitions`] output without a re-registration: the
    /// deferred layer's activated set, the hidden-proxy count, and
    /// — per distinct shared [`crate::DeferredStore`] — its
    /// activation generation + activated count (this is what moves
    /// when `tool_search` activates Smart built-ins or deferred MCP
    /// tools, whose placeholder schemas swap for full ones).
    /// Callers caching a definitions snapshot compare this between
    /// steps and rebuild only on change.
    #[must_use]
    pub fn definitions_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        match self.deferred.read() {
            Ok(guard) => {
                guard.tools.len().hash(&mut hasher);
                guard.activated.len().hash(&mut hasher);
                for name in &guard.activated {
                    name.hash(&mut hasher);
                }
            }
            Err(poisoned) => {
                let guard = poisoned.into_inner();
                guard.tools.len().hash(&mut hasher);
                guard.activated.len().hash(&mut hasher);
                for name in &guard.activated {
                    name.hash(&mut hasher);
                }
            }
        }
        let mut hidden_proxies = 0usize;
        let mut seen_stores = std::collections::HashSet::new();
        for tool in self.tools_read().values() {
            if tool.is_hidden_deferred() {
                hidden_proxies += 1;
            }
            if let Some(store) = tool.deferred_store() {
                let ptr = Arc::as_ptr(&store) as usize;
                if seen_stores.insert(ptr) {
                    store.generation().hash(&mut hasher);
                    store.activated_count().hash(&mut hasher);
                }
            }
        }
        hidden_proxies.hash(&mut hasher);
        hasher.finish()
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
        if let Some(t) = self.tools_read().get(name) {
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
        if let Some(t) = self.tools_read().get(name) {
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

    /// Capabilities of the visible tool `name`, if one is registered:
    /// the tool's own [`Tool::capabilities`] override when present,
    /// otherwise [`ToolCapabilities::derive_from_definition`] over its
    /// definition. `None` for unknown names (callers deny unknown
    /// tools anyway; there is no default trust to hand out).
    #[must_use]
    pub fn capabilities(&self, name: &str) -> Option<ToolCapabilities> {
        self.get(name).map(|tool| tool.capabilities())
    }

    /// Dispatch one call against active (or activated deferred) tools.
    pub async fn dispatch(&self, ctx: &ToolContext, call: &ToolCall) -> Result<ToolOutput> {
        let Some(tool) = self.get(&call.name) else {
            return Err(PrimeCortexError::NotFound(format!(
                "unknown tool: {}",
                call.name
            )));
        };
        crate::builtins::browser_session::check_takeover(ctx, &call.name)?;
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

    fn def_named(name: &str, mutates: bool, requires_approval: bool) -> ToolDefinition {
        ToolDefinition {
            name: name.to_owned(),
            description: "synthetic".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval,
            mutates,
        }
    }

    #[test]
    fn capabilities_classify_known_families_by_definition() {
        let caps =
            |name: &str| ToolCapabilities::derive_from_definition(&def_named(name, false, false));
        // Egress families (A6): web/browser/mcp plus the exact tools
        // the old prefix list missed.
        for name in [
            "web.fetch",
            "browser.fetch",
            "mcp.fake.echo",
            "shell.run",
            "code.exec",
            "programmatic",
            "codemode.execute",
            "subagent.delegate",
            "github.create_issue",
            "gmail.send",
            "git.push",
            "git.fetch",
        ] {
            assert!(caps(name).egress, "{name} must classify as egress");
        }
        // Local tools stay non-egress.
        for name in [
            "fs.read",
            "fs.write",
            "git.status",
            "git.commit",
            "memory.add",
        ] {
            assert!(!caps(name).egress, "{name} must not classify as egress");
        }
        // Interactive surfaces.
        for name in ["browser.cua", "shell.open", "shell.run", "programmatic"] {
            assert!(caps(name).interactive, "{name} must be interactive");
        }
        assert!(!caps("fs.read").interactive);
        // Idempotent reads require the known-read name AND an honest
        // non-mutating/approval-free definition.
        assert!(caps("fs.read").idempotent_read);
        assert!(caps("fs.grep").idempotent_read);
        assert!(!caps("fs.write").idempotent_read);
        let mutating_read =
            ToolCapabilities::derive_from_definition(&def_named("fs.read", true, false));
        assert!(
            !mutating_read.idempotent_read,
            "mutating defs never idempotent"
        );
        let gated_read =
            ToolCapabilities::derive_from_definition(&def_named("fs.read", false, true));
        assert!(
            !gated_read.idempotent_read,
            "approval-gated defs never idempotent"
        );
        // Unknown names get the conservative local default.
        assert_eq!(
            caps("totally.custom.tool"),
            ToolCapabilities {
                egress: false,
                interactive: false,
                idempotent_read: false,
            }
        );
    }

    #[test]
    fn capabilities_classify_paid_media_families_as_egress() {
        let caps =
            |name: &str| ToolCapabilities::derive_from_definition(&def_named(name, true, true));
        for name in [
            "video.generate",
            "video.edit",
            "video.extend",
            "video.upscale",
            "music.generate",
            "image.generate",
            "image.edit",
            "vision.analyze",
            "voice.synthesize",
        ] {
            assert!(caps(name).egress, "{name} must classify as egress");
        }
        // Local image header inspection stays non-egress.
        assert!(!caps("image.read").egress);
    }

    #[test]
    fn registry_capabilities_look_up_visible_tools_only() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        assert_eq!(
            reg.capabilities("fs.read"),
            Some(ToolCapabilities {
                egress: false,
                interactive: false,
                idempotent_read: true,
            })
        );
        assert_eq!(reg.capabilities("nope"), None);
    }

    #[test]
    fn cloned_registry_is_an_independent_copy() {
        // Regression (TOOLS-16 follow-up): `ToolRegistry::clone` must
        // be a snapshot copy. Per-turn/per-session clones register
        // tools (vault/a2a/subagent/codemode-gate rewiring) that must
        // never leak into the long-lived base registry or sibling
        // clones — with a shared map they leaked permanently, and a
        // leaked gated codemode tool kept a finished turn's event
        // sender alive so stateless A2A/OpenAI turns never completed.
        // Only the Code Mode live view shares (see
        // `codemode_sees_tools_registered_after_codemode_creation`).
        let mut base = ToolRegistry::new();
        base.register(Arc::new(ReadFileTool));
        let mut copy_a = base.clone();
        let copy_b = base.clone();

        copy_a.register(Arc::new(WriteFileTool));
        assert!(copy_a.get("fs.write").is_some());
        assert!(
            base.get("fs.write").is_none(),
            "clone registration leaked into the original"
        );
        assert!(
            copy_b.get("fs.write").is_none(),
            "clone registration leaked into a sibling clone"
        );

        // Later registrations into the original are likewise
        // invisible to an earlier copy (snapshot semantics).
        base.try_register(Arc::new(WriteFileTool))
            .expect("home registration after cloning");
        assert!(base.get("fs.write").is_some());
        assert!(
            copy_b.get("fs.write").is_none(),
            "earlier copy must stay a snapshot"
        );
    }
}
