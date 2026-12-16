//! Deferred MCP tools: held-back definitions plus the builtin
//! `tool_search` tool that activates matches for the session.
//!
//! How it is wired (and its honest limit): [`crate::registry::ToolRegistry`]
//! is an immutable-after-`Arc` map — the agent core snapshots
//! `definitions()` per model step and denies calls whose name is not in
//! that snapshot, and this crate may not change core/registry internals.
//! A deferred tool therefore registers a *gated proxy* under its real
//! `mcp.<server>.<tool>` name whose `definition()` returns only a
//! placeholder (name + activation hint, no upstream description/schema)
//! until activated, and whose `run()` refuses to execute before
//! activation. `tool_search` mutates the shared
//! [`DeferredStore`] (`Arc<Mutex<…>>`, the same pattern the core uses for
//! its skill registry), flipping the proxy to its full definition; the
//! next per-step `definitions()` snapshot then advertises the real
//! schema and the proxy forwards calls. The one visible leak of this
//! design is the tool *name*, which stays in the advertised list from
//! the start; truly hiding names would need interior mutability in the
//! registry itself (outside this change's file scope).

use super::super::{Tool, ToolCapabilities, ToolContext};
use async_trait::async_trait;
use primecortex_types::{Result, ToolDefinition, ToolOutput};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// One deferred tool definition held back from the model.
#[derive(Debug, Clone)]
pub struct DeferredEntry {
    /// Exposed PrimeCortex name (`mcp.<server>.<tool>`).
    pub exposed_name: String,
    /// The server's own tool name.
    pub upstream_name: String,
    /// Server the tool belongs to.
    pub server_name: String,
    /// Upstream description (held back until activation).
    pub description: String,
    /// Upstream input schema (held back until activation).
    pub parameters: serde_json::Value,
}

/// A search hit: the entry plus whether it was already active.
#[derive(Debug, Clone)]
pub struct SearchHit {
    /// The matched deferred entry.
    pub entry: DeferredEntry,
    /// Match score (higher is better; name tokens weigh double).
    pub score: usize,
    /// Whether the tool was already activated before this search.
    pub already_active: bool,
}

#[derive(Debug, Default)]
struct DeferredInner {
    entries: BTreeMap<String, DeferredEntry>,
    activated: BTreeSet<String>,
    /// Bumped whenever a search newly activates at least one tool,
    /// so registries caching `definitions()` snapshots can detect
    /// "activation changed the advertised schemas" without counting
    /// tools (T28 F1: the Smart-profile proxies live outside the
    /// registry's own deferred layer, so a hidden-count fingerprint
    /// never moved when they activated).
    generation: u64,
}

/// Shared, mutex-guarded store of deferred definitions and the set of
/// names activated for this session. One store per MCP load (shared by
/// every server's proxies and the single `tool_search` tool).
#[derive(Debug, Default)]
pub struct DeferredStore {
    inner: Mutex<DeferredInner>,
}

impl DeferredStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, DeferredInner> {
        // Poisoned lock: the inner maps/sets stay structurally
        // consistent (all mutations are single insert/extend steps),
        // so recover the guard instead of panicking in production.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hold back one tool definition (later registration replaces).
    pub fn register(&self, entry: DeferredEntry) {
        self.lock()
            .entries
            .insert(entry.exposed_name.clone(), entry);
    }

    /// Drop one held-back entry and any activation for it (rollback of a
    /// partially registered server, EXT-21).
    pub fn remove(&self, exposed_name: &str) {
        let mut inner = self.lock();
        inner.entries.remove(exposed_name);
        inner.activated.remove(exposed_name);
    }

    /// Hold back one tool definition, failing with `false` (and
    /// keeping the existing entry) when `exposed_name` is already
    /// held — collision-checked variant of [`Self::register`].
    pub fn try_register(&self, entry: DeferredEntry) -> bool {
        let mut inner = self.lock();
        if inner.entries.contains_key(&entry.exposed_name) {
            return false;
        }
        inner.entries.insert(entry.exposed_name.clone(), entry);
        true
    }

    /// Whether any deferred tools are held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().entries.is_empty()
    }

    /// Number of deferred tools held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// All held-back exposed names, sorted.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.lock().entries.keys().cloned().collect()
    }

    /// Whether `exposed_name` has been activated for this session.
    #[must_use]
    pub fn is_activated(&self, exposed_name: &str) -> bool {
        self.lock().activated.contains(exposed_name)
    }

    /// The held-back entry under `exposed_name`, if any.
    #[must_use]
    pub fn entry(&self, exposed_name: &str) -> Option<DeferredEntry> {
        self.lock().entries.get(exposed_name).cloned()
    }

    /// Search held-back tools by name/description keywords and activate
    /// the hits. Deterministic keyword scoring (distinct query tokens;
    /// a token in the exposed name weighs 2, in the description 1);
    /// ties break by name. Only positive scores are hits.
    #[must_use]
    pub fn search_and_activate(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let query_tokens = tokenize(query);
        let mut inner = self.lock();
        let mut hits: Vec<SearchHit> = Vec::new();
        if query_tokens.is_empty() {
            return hits;
        }
        for entry in inner.entries.values() {
            let name_tokens = tokenize(&entry.exposed_name);
            let desc_tokens = tokenize(&entry.description);
            let score: usize = query_tokens
                .iter()
                .map(|t| {
                    let in_name = name_tokens.contains(t);
                    let in_desc = desc_tokens.contains(t);
                    (in_name as usize * 2) + in_desc as usize
                })
                .sum();
            if score > 0 {
                hits.push(SearchHit {
                    entry: entry.clone(),
                    score,
                    already_active: inner.activated.contains(&entry.exposed_name),
                });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.entry.exposed_name.cmp(&b.entry.exposed_name))
        });
        hits.truncate(limit.max(1));
        let mut fresh = 0u64;
        for hit in &hits {
            if inner.activated.insert(hit.entry.exposed_name.clone()) {
                fresh += 1;
            }
        }
        if fresh > 0 {
            inner.generation = inner.generation.wrapping_add(fresh);
        }
        hits
    }

    /// Activate the named tools directly (no search scoring): used
    /// by the Smart-profile turn-start browser prefetch, where a
    /// user turn containing an `http(s)://` URL makes the browser
    /// family callable from the first request instead of spending
    /// one model step on `tool_search` first. Names not held in the
    /// store are ignored; already-active names are not double
    /// counted. Returns how many tools were newly activated (and
    /// bumps the generation once per fresh activation, like a
    /// search) so cached definition snapshots refresh.
    #[must_use]
    pub fn activate_names(&self, names: &[&str]) -> usize {
        let mut inner = self.lock();
        let mut fresh = 0usize;
        for name in names {
            if inner.entries.contains_key(*name) && inner.activated.insert((*name).to_owned()) {
                fresh += 1;
            }
        }
        if fresh > 0 {
            inner.generation = inner.generation.wrapping_add(fresh as u64);
        }
        fresh
    }

    /// Activation generation: increases by the number of tools each
    /// `search_and_activate` call newly activated (0 when a search
    /// only re-matched already-active tools). Monotonic per store;
    /// registries fold it into their definitions fingerprint.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Number of tools activated for this session so far.
    #[must_use]
    pub fn activated_count(&self) -> usize {
        self.lock().activated.len()
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for tok in text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        if seen.insert(tok.to_owned()) {
            out.push(tok.to_owned());
        }
    }
    out
}

/// One-line call example for the unambiguous best hit: the exact
/// wire name plus a minimal arguments object built from the
/// schema's required properties (falling back to all properties,
/// capped at 3), typed by each property's declared `type`.
/// `None` when the ranking is tied or there are no hits.
fn unambiguous_example(hits: &[SearchHit]) -> Option<String> {
    let top = hits.first()?;
    if hits.len() > 1 && hits[1].score >= top.score {
        return None;
    }
    Some(call_example(&top.entry))
}

/// `` `<name>({<args>})` `` for one entry (see [`unambiguous_example`]).
fn call_example(entry: &DeferredEntry) -> String {
    let params = &entry.parameters;
    let properties = params.get("properties").and_then(|v| v.as_object());
    let mut args = serde_json::Map::new();
    if let Some(properties) = properties {
        let required: Vec<&str> = params
            .get("required")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        let keys: Vec<&String> = if required.is_empty() {
            properties.keys().take(3).collect()
        } else {
            required
                .iter()
                .filter_map(|r| properties.get_key_value(*r).map(|(k, _)| k))
                .take(3)
                .collect()
        };
        for key in keys {
            let ty = properties
                .get(key)
                .and_then(|s| s.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("");
            let value = match ty {
                "string" => serde_json::json!("<string>"),
                "integer" | "number" => serde_json::json!(0),
                "boolean" => serde_json::json!(true),
                "array" => serde_json::json!([]),
                "object" => serde_json::json!({}),
                _ => serde_json::Value::Null,
            };
            args.insert(key.clone(), value);
        }
    }
    format!(
        "`{}` with arguments {}",
        entry.exposed_name,
        serde_json::Value::Object(args)
    )
}

/// The builtin `tool_search` tool: finds deferred MCP tools by
/// name/description keywords and activates the matches for this session.
pub struct ToolSearchTool {
    store: Arc<DeferredStore>,
}

impl ToolSearchTool {
    /// A search tool over `store` (empty in a plain builtin registry;
    /// the MCP loader replaces it with one sharing the live store).
    #[must_use]
    pub fn new(store: Arc<DeferredStore>) -> Self {
        Self { store }
    }

    /// The store this tool searches.
    #[must_use]
    pub fn store(&self) -> &Arc<DeferredStore> {
        &self.store
    }
}

#[async_trait]
impl Tool for ToolSearchTool {
    fn deferred_store(&self) -> Option<Arc<DeferredStore>> {
        Some(Arc::clone(&self.store))
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "tool_search".to_owned(),
            description: "Search deferred tools (MCP or built-in extension tools) by keywords \
                 (matching tool name and description) and activate the matches for this session. \
                 Activated tools become callable under their full name from the next step, with \
                 the schema returned here. After activating, call the tool by its full name in \
                 your very next step — do not search again for a tool that is already active. \
                 Use when a needed tool is not active in the tool list yet."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords to match against deferred tool names and descriptions, e.g. \"echo text\" or \"browser\" or \"image\""
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum number of tools to activate (default 5)",
                        "default": 5
                    }
                },
                "required": ["query"]
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let query = arguments
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if query.is_empty() {
            return Ok(ToolOutput::error(
                "tool_search: `query` is required and must be non-empty (keywords matching a deferred tool's name or description)",
            ));
        }
        let limit = arguments
            .get("limit")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .clamp(1, 20) as usize;
        if self.store.is_empty() {
            return Ok(ToolOutput::error(
                "tool_search: no deferred tools are configured in this session",
            ));
        }
        let hits = self.store.search_and_activate(&query, limit);
        if hits.is_empty() {
            let available = self.store.names().join(", ");
            return Ok(ToolOutput::error(format!(
                "tool_search: no deferred tool matches query {query:?}. Deferred tools available: {available}"
            )));
        }
        let tools_json: Vec<serde_json::Value> = hits
            .iter()
            .map(|h| {
                serde_json::json!({
                    "name": h.entry.exposed_name,
                    "description": h.entry.description,
                    "parameters": h.entry.parameters,
                    "already_active": h.already_active,
                })
            })
            .collect();
        let fresh: Vec<&str> = hits
            .iter()
            .filter(|h| !h.already_active)
            .map(|h| h.entry.exposed_name.as_str())
            .collect();
        // Unambiguous best hit (sole hit, or strictly ahead of the
        // runner-up): name the exact next call with a one-line
        // example so the model switches recipient immediately
        // instead of searching again (T28 F1 — the live loop spent
        // 25 steps re-searching already-active tools).
        let example = unambiguous_example(&hits);
        let text = if fresh.is_empty() {
            let mut text = format!(
                "tool_search: matched tool(s) were already active and are callable NOW by \
                 their full name: {}. Call one of them directly in your next step — do not \
                 search again for them.",
                hits.iter()
                    .map(|h| h.entry.exposed_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if let Some(example) = example {
                text.push_str(&format!(" Next step: call {example}."));
            }
            text
        } else {
            let mut text = format!(
                "tool_search: activated deferred tool(s) {} — callable by their full name \
                 from the next step; schemas:",
                fresh.join(", ")
            );
            if let Some(example) = example {
                text.push_str(&format!(
                    " Next step: call {example} now — do not call tool_search again for it."
                ));
            }
            text
        };
        Ok(ToolOutput {
            content: serde_json::json!({ "text": text, "tools": tools_json }),
            is_error: false,
        })
    }
}

/// Gated proxy around any [`Tool`] whose full schema is held in [`DeferredStore`]
/// until `tool_search` activates it (used by `HarnessProfile::Smart` to cut
/// prefix bloat by ~60% without removing capabilities).
pub struct DeferredBuiltinTool {
    inner: Arc<dyn Tool>,
    store: Arc<DeferredStore>,
    full_def: ToolDefinition,
}

impl DeferredBuiltinTool {
    /// Register `inner`'s schema into `store` and return a deferred wrapper.
    #[must_use]
    pub fn new(inner: Arc<dyn Tool>, store: Arc<DeferredStore>) -> Self {
        let full_def = inner.definition();
        store.register(DeferredEntry {
            exposed_name: full_def.name.clone(),
            upstream_name: full_def.name.clone(),
            server_name: "builtin".to_owned(),
            description: full_def.description.clone(),
            parameters: full_def.parameters.clone(),
        });
        Self {
            inner,
            store,
            full_def,
        }
    }
}

#[async_trait]
impl Tool for DeferredBuiltinTool {
    fn is_deferred_proxy(&self) -> bool {
        true
    }

    fn is_hidden_deferred(&self) -> bool {
        !self.store.is_activated(&self.full_def.name)
    }

    fn deferred_store(&self) -> Option<Arc<DeferredStore>> {
        Some(Arc::clone(&self.store))
    }

    fn definition(&self) -> ToolDefinition {
        if self.store.is_activated(&self.full_def.name) {
            self.full_def.clone()
        } else {
            ToolDefinition {
                name: self.full_def.name.clone(),
                description: format!(
                    "Deferred built-in tool. Activate via `tool_search` with query {:?} before calling.",
                    self.full_def.name
                ),
                parameters: serde_json::json!({ "type": "object" }),
                requires_approval: self.full_def.requires_approval,
                mutates: self.full_def.mutates,
            }
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        if !self.store.is_activated(&self.full_def.name) {
            return Ok(ToolOutput::error(format!(
                "tool `{}` is deferred; call `tool_search` with query {:?} first to activate it",
                self.full_def.name, self.full_def.name
            )));
        }
        self.inner.run(ctx, arguments).await
    }

    fn capabilities(&self) -> ToolCapabilities {
        self.inner.capabilities()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolContext;

    fn entry(name: &str, desc: &str) -> DeferredEntry {
        DeferredEntry {
            exposed_name: format!("mcp.fake.{name}"),
            upstream_name: name.to_owned(),
            server_name: "fake".to_owned(),
            description: desc.to_owned(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    fn store() -> Arc<DeferredStore> {
        let s = Arc::new(DeferredStore::new());
        s.register(entry("echo", "Echo the text argument back"));
        s.register(entry("fail", "Always report a tool-level error"));
        s
    }

    #[test]
    fn search_scores_names_and_activates() {
        let s = store();
        assert!(!s.is_activated("mcp.fake.echo"));
        let hits = s.search_and_activate("echo", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.exposed_name, "mcp.fake.echo");
        assert!(!hits[0].already_active);
        assert!(s.is_activated("mcp.fake.echo"));
        assert!(!s.is_activated("mcp.fake.fail"));
        // Second search reports already_active.
        let hits = s.search_and_activate("echo text", 5);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].already_active);
        assert!(s.search_and_activate("unrelated", 5).is_empty());
        assert!(s.search_and_activate("  ", 5).is_empty());
    }

    #[test]
    fn activate_names_activates_only_held_names_once() {
        let s = store();
        assert_eq!(s.activate_names(&["mcp.fake.echo", "mcp.fake.absent"]), 1);
        assert!(s.is_activated("mcp.fake.echo"));
        assert!(!s.is_activated("mcp.fake.fail"));
        // Re-activation is a no-op (fresh count 0, generation stable).
        let gen0 = s.generation();
        assert_eq!(s.activate_names(&["mcp.fake.echo"]), 0);
        assert_eq!(s.generation(), gen0);
        assert_eq!(s.activate_names(&["mcp.fake.fail"]), 1);
        assert!(s.generation() > gen0);
    }

    #[tokio::test]
    async fn tool_search_activates_and_returns_full_schema() {
        let s = store();
        let tool = ToolSearchTool::new(s.clone());
        assert_eq!(tool.definition().name, "tool_search");
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "deferred-test".into(),
        };
        let out = tool
            .run(&ctx, serde_json::json!({"query": "echo text"}))
            .await
            .expect("search run");
        assert!(!out.is_error, "{out:?}");
        assert_eq!(out.content["tools"][0]["name"], "mcp.fake.echo");
        assert!(s.is_activated("mcp.fake.echo"));
    }

    #[tokio::test]
    async fn tool_search_empty_query_and_no_match_are_honest_errors() {
        let s = store();
        let tool = ToolSearchTool::new(s);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "deferred-test".into(),
        };
        let out = tool.run(&ctx, serde_json::json!({})).await.expect("run");
        assert!(out.is_error);
        let out = tool
            .run(&ctx, serde_json::json!({"query": "zzzznothing"}))
            .await
            .expect("run");
        assert!(out.is_error);
        assert!(
            out.content["error"]
                .as_str()
                .expect("error")
                .contains("mcp.fake.echo"),
            "{out:?}"
        );
        // Empty store: honest "nothing configured", not a fake hit.
        let tool = ToolSearchTool::new(Arc::new(DeferredStore::new()));
        let out = tool
            .run(&ctx, serde_json::json!({"query": "echo"}))
            .await
            .expect("run");
        assert!(out.is_error);
        assert!(
            out.content["error"]
                .as_str()
                .expect("error")
                .contains("no deferred")
        );
    }
}
