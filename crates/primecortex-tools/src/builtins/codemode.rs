//! Cloudflare-style Code Mode (`codemode.search` + `codemode.execute`) in pure Rust.
//!
//! Follows the exact two-tool Cloudflare Code Mode pattern:
//! - **`codemode.search`**: runs a sandboxed Rhai script against the full tool/MCP
//!   catalog (`search(q)`, `list()`, `schema(name)`). All tool schemas stay inside
//!   the sandbox; only the compact return value enters the model context.
//! - **`codemode.execute`**: runs a sandboxed Rhai script that composes multiple
//!   registered tools (builtin + MCP) via `call(name, args_map)`, filters/aggregates
//!   intermediate results in memory, and returns only the final value.
//!
//! Security & runtime properties:
//! - **100 % pure Rust** (`rhai` with `no_os`): zero Node, zero Python, zero
//!   filesystem/env/network access from inside the script.
//! - **Hard resource bounds**: max 50,000 VM operations, max 32 nested call frames,
//!   max 32 tool invocations per script, wall-clock script timeout
//!   (default 120 s), 30 KB output cap.
//! - **Credentials stay in the Rust host**: scripts only receive `call(name, args)`.
//! - **Inner calls are gated**: scripts reach only *active* tools (never
//!   unactivated deferred ones), `codemode.search` cannot activate tools,
//!   and without a [`crate::registry::CallGate`] wired by the core, inner
//!   calls to approval-gated or mutating tools are refused.

use crate::registry::{CallGate, GateVerdict};
use crate::{Tool, ToolContext, ToolRegistry};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolCall, ToolDefinition, ToolOutput};
use rhai::{Dynamic, Engine, Map};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// Max VM operations per Code Mode script (guards against infinite loops).
const MAX_OPERATIONS: u64 = 50_000;
/// Max nested Rhai function call frames.
const MAX_CALL_LEVELS: usize = 32;
/// Max string size created inside the sandbox (bytes).
const MAX_STRING_SIZE: usize = 256 * 1024;
/// Max array size created inside the sandbox.
const MAX_ARRAY_SIZE: usize = 4_096;
/// Max map entries created inside the sandbox.
const MAX_MAP_SIZE: usize = 2_048;
/// Max host tool calls allowed from a single `codemode.execute` script.
const MAX_TOOL_CALLS: usize = 32;
/// Max serialized result characters returned to the model.
const MAX_RESULT_CHARS: usize = 30_000;
/// Default whole-script wall-clock limit for `codemode.execute` (seconds).
pub const DEFAULT_SCRIPT_TIMEOUT_SECS: u64 = 120;

/// Sets a script's cancellation flag when dropped: dropping the
/// `codemode.execute` future (agent cancel) cancels the detached
/// blocking script at its next inner-call boundary instead of
/// letting it keep mutating the workspace unseen (TOOLS-6).
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Build a tightly bounded pure-Rust Rhai sandbox engine.
fn sandbox_engine() -> Engine {
    let mut engine = Engine::new();
    engine.set_max_operations(MAX_OPERATIONS);
    engine.set_max_call_levels(MAX_CALL_LEVELS);
    engine.set_max_string_size(MAX_STRING_SIZE);
    engine.set_max_array_size(MAX_ARRAY_SIZE);
    engine.set_max_map_size(MAX_MAP_SIZE);
    engine
}

fn json_to_dynamic(v: &serde_json::Value) -> Dynamic {
    rhai::serde::to_dynamic(v).unwrap_or(Dynamic::UNIT)
}

fn dynamic_to_json(d: Dynamic) -> serde_json::Value {
    rhai::serde::from_dynamic::<serde_json::Value>(&d)
        .unwrap_or_else(|_| serde_json::Value::String(d.to_string()))
}

fn def_to_summary_json(d: &ToolDefinition) -> serde_json::Value {
    serde_json::json!({
        "name": d.name,
        "description": d.description,
        "requires_approval": d.requires_approval,
        "mutates": d.mutates,
    })
}

fn def_to_full_json(d: &ToolDefinition) -> serde_json::Value {
    serde_json::json!({
        "name": d.name,
        "description": d.description,
        "parameters": d.parameters,
        "requires_approval": d.requires_approval,
        "mutates": d.mutates,
    })
}

fn register_catalog_fns(engine: &mut Engine, registry: Arc<ToolRegistry>) {
    let reg_list = Arc::clone(&registry);
    engine.register_fn("list", move || -> Dynamic {
        let items: Vec<serde_json::Value> = reg_list
            .all_catalog_definitions()
            .iter()
            .map(def_to_summary_json)
            .collect();
        json_to_dynamic(&serde_json::Value::Array(items))
    });

    let reg_search = Arc::clone(&registry);
    engine.register_fn("search", move |query: &str| -> Dynamic {
        let items: Vec<serde_json::Value> = reg_search
            .search_catalog(query, 25)
            .iter()
            .map(def_to_summary_json)
            .collect();
        json_to_dynamic(&serde_json::Value::Array(items))
    });

    let reg_search_lim = Arc::clone(&registry);
    engine.register_fn("search", move |query: &str, limit: i64| -> Dynamic {
        let lim = usize::try_from(limit.clamp(1, 100)).unwrap_or(10);
        let items: Vec<serde_json::Value> = reg_search_lim
            .search_catalog(query, lim)
            .iter()
            .map(def_to_summary_json)
            .collect();
        json_to_dynamic(&serde_json::Value::Array(items))
    });

    let reg_schema = Arc::clone(&registry);
    engine.register_fn("schema", move |name: &str| -> Dynamic {
        match reg_schema
            .all_catalog_definitions()
            .into_iter()
            .find(|d| d.name == name)
        {
            Some(def) => json_to_dynamic(&def_to_full_json(&def)),
            None => Dynamic::UNIT,
        }
    });

    // NOTE: no `activate()` helper is registered — neither
    // `codemode.search` nor `codemode.execute` may activate deferred
    // tools. Activation stays with the model-facing `tool_search`
    // tool (and the core's approval flow), never with a script.
}

/// `codemode.search` — Cloudflare Code Mode discovery tool.
///
/// Runs a pure-Rust sandboxed script over the complete active + deferred tool catalog
/// (`list()`, `search(query)`, `schema(name)`), keeping thousands
/// of tool schemas out of the model context window. Scripts cannot
/// activate deferred tools — use `tool_search` for that.
pub struct CodeModeSearchTool {
    registry: Arc<ToolRegistry>,
}

impl CodeModeSearchTool {
    /// Construct a `codemode.search` tool bound to `registry`.
    #[must_use]
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl Tool for CodeModeSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "codemode.search".to_owned(),
            description: "Cloudflare-style Code Mode discovery: run a small sandboxed Rhai \
                script against the full tool & MCP catalog without loading schemas into context. \
                Available helpers: `list()`, `search(query)`, `search(query, limit)`, \
                `schema(tool_name)`. Discovery only — scripts cannot activate deferred tools \
                (use `tool_search`). Return only the compact data you need."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Rhai expression/script returning the discovered tools or schemas (e.g. `search(\"github\").map(|t| t.name)`)."
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let code = arguments
            .get("code")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PrimeCortexError::InvalidInput("codemode.search: code required".into()))?
            .to_owned();
        let registry = Arc::clone(&self.registry);
        let value = tokio::task::spawn_blocking(move || -> Result<serde_json::Value> {
            let mut engine = sandbox_engine();
            register_catalog_fns(&mut engine, registry);
            let res: Dynamic = engine
                .eval(&code)
                .map_err(|e| PrimeCortexError::Tool(format!("codemode.search error: {e}")))?;
            Ok(dynamic_to_json(res))
        })
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("codemode.search join error: {e}")))??;

        let serialized = serde_json::to_string(&value).unwrap_or_default();
        if serialized.len() > MAX_RESULT_CHARS {
            let truncated: String = serialized.chars().take(MAX_RESULT_CHARS).collect();
            return Ok(ToolOutput::ok(serde_json::json!({
                "truncated": true,
                "result_preview": truncated,
            })));
        }
        Ok(ToolOutput::ok(serde_json::json!({ "result": value })))
    }
}

/// `codemode.execute` — Cloudflare Code Mode programmatic execution tool.
///
/// Runs a sandboxed Rhai script that composes multiple builtin & MCP tools via
/// `call(tool_name, #{ ... })`, filters/aggregates intermediate results inside
/// the sandbox, and returns only the final distilled output.
pub struct CodeModeExecuteTool {
    registry: Arc<ToolRegistry>,
    gate: Option<Arc<dyn CallGate>>,
    script_timeout: Duration,
}

impl CodeModeExecuteTool {
    /// Construct a `codemode.execute` tool bound to `registry` with no
    /// [`CallGate`] (inner calls to approval-gated or mutating tools
    /// are refused) and the default script timeout.
    #[must_use]
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            registry,
            gate: None,
            script_timeout: Duration::from_secs(DEFAULT_SCRIPT_TIMEOUT_SECS),
        }
    }

    /// Wire the call gate consulted before every inner tool call
    /// (builder style; the core supplies its real policy here).
    #[must_use]
    pub fn with_gate(mut self, gate: Arc<dyn CallGate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Override the whole-script wall-clock timeout (default
    /// [`DEFAULT_SCRIPT_TIMEOUT_SECS`] seconds; zero disables it —
    /// only for tests that pin the op-count bound instead).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.script_timeout = timeout;
        self
    }
}

#[async_trait]
impl Tool for CodeModeExecuteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "codemode.execute".to_owned(),
            description: "Cloudflare-style Code Mode execution: run a pure-Rust sandboxed Rhai \
                script that composes multiple builtin or MCP tools in loops/filters and returns \
                only the final aggregated result. Helpers: `invoke(tool_name, #{ arg: val })` \
                (alias `tool_call`), `search(query)`, `schema(tool_name)`, `list()`. Max 32 tool \
                calls per script; credentials stay in the host."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Rhai script composing tool calls and returning the final value."
                    }
                },
                "required": ["code"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let code = arguments
            .get("code")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("codemode.execute: code required".into())
            })?
            .to_owned();

        let registry = Arc::clone(&self.registry);
        let gate = self.gate.clone();
        let script_timeout = self.script_timeout;
        let ctx_owned = ctx.clone();
        let handle = tokio::runtime::Handle::current();
        let call_counter = Arc::new(AtomicUsize::new(0));
        let counter_for_out = Arc::clone(&call_counter);
        // Cancellation flag shared with the detached blocking script:
        // set on timeout (below) or when this future is dropped
        // (agent cancel) via the drop guard, so a timed-out script
        // stops at its next inner-call boundary (TOOLS-6).
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_guard = CancelOnDrop(Arc::clone(&cancelled));
        let cancelled_for_blocking = Arc::clone(&cancelled);

        let blocking = tokio::task::spawn_blocking(move || -> Result<serde_json::Value> {
            let mut engine = sandbox_engine();
            let cancelled_progress = Arc::clone(&cancelled_for_blocking);
            engine.on_progress(move |_| {
                if cancelled_progress.load(Ordering::SeqCst) {
                    Some("codemode.execute cancelled".into())
                } else {
                    None
                }
            });
            register_catalog_fns(&mut engine, Arc::clone(&registry));

            let reg_call = Arc::clone(&registry);
            let ctx_call = ctx_owned.clone();
            let rt = handle.clone();
            let calls = Arc::clone(&call_counter);
            let cancelled_call = Arc::clone(&cancelled_for_blocking);
            let run_host_tool =
                move |name: &str,
                      args: Map|
                      -> std::result::Result<Dynamic, Box<rhai::EvalAltResult>> {
                    if name == "codemode.execute" {
                        return Err("recursive codemode.execute is forbidden".into());
                    }
                    if cancelled_call.load(Ordering::SeqCst) {
                        return Err(format!(
                            "codemode.execute cancelled before inner call to `{name}`"
                        )
                        .into());
                    }
                    let count = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if count > MAX_TOOL_CALLS {
                        return Err(
                            format!("exceeded max {MAX_TOOL_CALLS} tool calls per script").into(),
                        );
                    }
                    // Active tools only: `get` (never `get_any`), so an
                    // unactivated deferred tool is unreachable from a
                    // script even though `codemode.search` can see its
                    // schema in the catalog.
                    let Some(tool) = reg_call.get(name) else {
                        return Err(format!(
                            "unknown or not active tool: {name} \
                             (activate deferred tools with tool_search first)"
                        )
                        .into());
                    };
                    let def = tool.definition();
                    let args_json = dynamic_to_json(Dynamic::from_map(args));
                    match &gate {
                        Some(gate) => {
                            let gate = Arc::clone(gate);
                            let def_for_gate = def.clone();
                            let args_for_gate = args_json.clone();
                            let verdict = rt.block_on(async move {
                                gate.authorize(&def_for_gate, &args_for_gate).await
                            });
                            if let GateVerdict::Deny(reason) = verdict {
                                return Err(format!(
                                    "call gate denied inner call to `{name}`: {reason}"
                                )
                                .into());
                            }
                        }
                        None => {
                            if def.requires_approval || def.mutates {
                                return Err(format!(
                                    "codemode.execute: refusing inner call to `{name}` \
                                     without a CallGate (requires_approval={}, mutates={}); \
                                     wire one with CodeModeExecuteTool::with_gate",
                                    def.requires_approval, def.mutates
                                )
                                .into());
                            }
                        }
                    }
                    if cancelled_call.load(Ordering::SeqCst) {
                        return Err(format!(
                            "codemode.execute cancelled before inner call to `{name}`"
                        )
                        .into());
                    }
                    let call_req = ToolCall {
                        id: format!("codemode-{count}"),
                        name: name.to_owned(),
                        arguments: args_json,
                    };
                    let out = rt
                        .block_on(async {
                            super::browser_session::check_takeover(&ctx_call, &call_req.name)?;
                            tool.run(&ctx_call, call_req.arguments).await
                        })
                        .map_err(|e| format!("tool {name} failed: {e}"))?;
                    Ok(json_to_dynamic(&out.content))
                };
            let run_host_tool_alias = run_host_tool.clone();
            engine.register_fn("invoke", run_host_tool);
            engine.register_fn("tool_call", run_host_tool_alias);

            let res: Dynamic = engine
                .eval(&code)
                .map_err(|e| PrimeCortexError::Tool(format!("codemode.execute error: {e}")))?;
            Ok(dynamic_to_json(res))
        });
        let value = if script_timeout.is_zero() {
            blocking
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("codemode.execute join error: {e}")))?
        } else {
            match tokio::time::timeout(script_timeout, blocking).await {
                Ok(joined) => joined.map_err(|e| {
                    PrimeCortexError::Tool(format!("codemode.execute join error: {e}"))
                })?,
                Err(_) => {
                    cancelled.store(true, Ordering::SeqCst);
                    return Err(PrimeCortexError::Tool(format!(
                        "codemode.execute: script timed out after {}s \
                         (wall-clock limit; pending inner calls are cancelled)",
                        script_timeout.as_secs()
                    )));
                }
            }
        }?;
        // NOTE: both branches above end in `?` on the *join* result,
        // yielding the blocking task's own `Result<Value>`; the `?`
        // after the `if` propagates inner script errors.

        let calls_made = counter_for_out.load(Ordering::SeqCst);
        let serialized = serde_json::to_string(&value).unwrap_or_default();
        if serialized.len() > MAX_RESULT_CHARS {
            let truncated: String = serialized.chars().take(MAX_RESULT_CHARS).collect();
            return Ok(ToolOutput::ok(serde_json::json!({
                "tool_calls_made": calls_made,
                "truncated": true,
                "result_preview": truncated,
            })));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "tool_calls_made": calls_made,
            "result": value,
        })))
    }
}

/// Register both Cloudflare Code Mode tools (`codemode.search` and `codemode.execute`)
/// into `registry`. The tools hold a live view of `registry` (shared
/// tool map, `live_view`), so tools registered into
/// `registry` afterwards stay visible to Code Mode (TOOLS-16) — while
/// ordinary `clone()`s of the registry remain independent copies.
pub fn register_codemode_tools(registry: &mut ToolRegistry) {
    let shared = Arc::new(registry.live_view());
    registry.register(Arc::new(CodeModeSearchTool::new(Arc::clone(&shared))));
    registry.register(Arc::new(CodeModeExecuteTool::new(shared)));
}

/// Register both Code Mode tools with `gate` wired into
/// `codemode.execute` (the core's real inner-call policy). Same
/// live-shared registry behaviour as [`register_codemode_tools`].
pub fn register_codemode_tools_with_gate(registry: &mut ToolRegistry, gate: Arc<dyn CallGate>) {
    let shared = Arc::new(registry.live_view());
    registry.register(Arc::new(CodeModeSearchTool::new(Arc::clone(&shared))));
    registry.register(Arc::new(CodeModeExecuteTool::new(shared).with_gate(gate)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::{ReadFileTool, WriteFileTool};

    #[tokio::test]
    async fn codemode_search_discovers_hidden_deferred_tools_without_prompt_leak() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        reg.register_deferred(Arc::new(WriteFileTool));
        register_codemode_tools(&mut reg);

        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-cm".into(),
        };
        let out = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "1".into(),
                    name: "codemode.search".into(),
                    arguments: serde_json::json!({
                        "code": r#"search("write").map(|t| t.name)"#
                    }),
                },
            )
            .await
            .expect("search ok");
        let names = out.content["result"].as_array().expect("array");
        assert!(names.iter().any(|v| v.as_str() == Some("fs.write")));
    }

    #[tokio::test]
    async fn codemode_execute_composes_tool_calls_and_blocks_infinite_loops() {
        let dir = std::env::temp_dir().join(format!("pc-codemode-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("a.txt"), "hello").expect("write a");
        std::fs::write(dir.join("b.txt"), "world").expect("write b");

        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        register_codemode_tools(&mut reg);

        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-cm-exec".into(),
        };
        let out = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "2".into(),
                    name: "codemode.execute".into(),
                    arguments: serde_json::json!({
                        "code": r#"
                            let files = ["a.txt", "b.txt"];
                            let parts = [];
                            for f in files {
                                let r = invoke("fs.read", #{ path: f });
                                let s = r.content;
                                s.trim();
                                parts.push(s);
                            }
                            parts
                        "#
                    }),
                },
            )
            .await
            .expect("exec ok");
        assert_eq!(out.content["tool_calls_made"], 2);
        let res = out.content["result"].as_array().expect("arr");
        assert_eq!(res[0], "hello");
        assert_eq!(res[1], "world");

        // Infinite loop must abort cleanly via MAX_OPERATIONS.
        let err = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "3".into(),
                    name: "codemode.execute".into(),
                    arguments: serde_json::json!({ "code": "loop {}" }),
                },
            )
            .await
            .expect_err("loop must abort");
        assert!(err.to_string().contains("codemode.execute error"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct AllowGate;
    #[async_trait]
    impl CallGate for AllowGate {
        async fn authorize(&self, _def: &ToolDefinition, _args: &serde_json::Value) -> GateVerdict {
            GateVerdict::Allow
        }
    }

    struct DenyGate;
    #[async_trait]
    impl CallGate for DenyGate {
        async fn authorize(&self, _def: &ToolDefinition, _args: &serde_json::Value) -> GateVerdict {
            GateVerdict::Deny("test policy denies".to_owned())
        }
    }

    struct SlowTool;
    #[async_trait]
    impl Tool for SlowTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "test.slow".to_owned(),
                description: "sleeps".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<ToolOutput> {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Ok(ToolOutput::ok(serde_json::json!("slow-done")))
        }
    }

    fn gate_test_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("pc-codemode-gate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir.canonicalize().expect("canonical")
    }

    async fn exec_code(reg: &ToolRegistry, ctx: &ToolContext, code: &str) -> Result<ToolOutput> {
        reg.dispatch(
            ctx,
            &ToolCall {
                id: "gate-1".into(),
                name: "codemode.execute".into(),
                arguments: serde_json::json!({ "code": code }),
            },
        )
        .await
    }

    #[tokio::test]
    async fn codemode_without_gate_refuses_mutating_inner_calls() {
        let dir = gate_test_dir("nogate");
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(WriteFileTool));
        register_codemode_tools(&mut reg);
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-nogate".into(),
        };
        let err = exec_code(
            &reg,
            &ctx,
            r#"invoke("fs.write", #{ path: "x.txt", content: "hi" })"#,
        )
        .await
        .expect_err("mutating inner call without a gate must be refused");
        let msg = err.to_string();
        assert!(msg.contains("CallGate"), "got: {msg}");
        assert!(!dir.join("x.txt").exists(), "file must not be written");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn codemode_gate_allows_and_denies_inner_calls() {
        let dir = gate_test_dir("gate");
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-gate".into(),
        };
        // Allow gate: mutating inner call runs.
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(WriteFileTool));
        register_codemode_tools_with_gate(&mut reg, Arc::new(AllowGate));
        let out = exec_code(
            &reg,
            &ctx,
            r#"invoke("fs.write", #{ path: "x.txt", content: "hi" })"#,
        )
        .await
        .expect("gate-allowed write must run");
        assert_eq!(out.content["tool_calls_made"], 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("x.txt")).expect("read"),
            "hi"
        );

        // Deny gate: even a read-only inner call is refused with reason.
        let mut reg2 = ToolRegistry::new();
        reg2.register(Arc::new(ReadFileTool));
        register_codemode_tools_with_gate(&mut reg2, Arc::new(DenyGate));
        let err = exec_code(&reg2, &ctx, r#"invoke("fs.read", #{ path: "x.txt" })"#)
            .await
            .expect_err("deny gate must refuse");
        assert!(err.to_string().contains("test policy denies"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn codemode_inner_calls_reach_only_active_tools() {
        let dir = gate_test_dir("active");
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s-active".into(),
        };
        let mut reg = ToolRegistry::new();
        reg.register_deferred(Arc::new(WriteFileTool));
        register_codemode_tools_with_gate(&mut reg, Arc::new(AllowGate));
        // Unactivated deferred tool: refused before the gate is consulted.
        let err = exec_code(
            &reg,
            &ctx,
            r#"invoke("fs.write", #{ path: "x.txt", content: "hi" })"#,
        )
        .await
        .expect_err("unactivated deferred tool must be unreachable");
        assert!(err.to_string().contains("not active"), "got: {err}");
        assert!(!dir.join("x.txt").exists());
        // After activation the same script runs (gate allows).
        assert!(reg.activate_deferred("fs.write"));
        let out = exec_code(
            &reg,
            &ctx,
            r#"invoke("fs.write", #{ path: "x.txt", content: "hi" })"#,
        )
        .await
        .expect("activated tool must run under allow gate");
        assert_eq!(out.content["tool_calls_made"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn codemode_search_cannot_activate_deferred_tools() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        reg.register_deferred(Arc::new(WriteFileTool));
        register_codemode_tools(&mut reg);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-noactivate".into(),
        };
        let out = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "a1".into(),
                    name: "codemode.search".into(),
                    arguments: serde_json::json!({
                        "code": r#"activate("fs.write")"#
                    }),
                },
            )
            .await;
        // Script must fail (no activate helper) or at least not activate.
        if let Ok(out) = &out {
            assert!(out.is_error, "activate attempt must not succeed: {out:?}");
        }
        assert_eq!(reg.hidden_deferred_count(), 1, "still hidden");
        assert!(!reg.contains("fs.write"), "must stay unactivated");
    }

    #[tokio::test]
    async fn codemode_execute_script_timeout_bounds_wall_clock() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SlowTool));
        let shared = Arc::new(reg.clone());
        reg.register(Arc::new(
            CodeModeExecuteTool::new(shared).with_timeout(Duration::from_millis(100)),
        ));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-timeout".into(),
        };
        let started = std::time::Instant::now();
        let err = exec_code(&reg, &ctx, r#"invoke("test.slow", #{})"#)
            .await
            .expect_err("slow script must hit the wall-clock timeout");
        assert!(err.to_string().contains("timed out"), "got: {err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout must bound the call, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn codemode_sees_tools_registered_after_codemode_creation() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        register_codemode_tools(&mut reg);
        // Eager MCP-style registration AFTER the codemode tools were
        // built (TOOLS-16): the catalog snapshot must see it.
        reg.try_register(Arc::new(WriteFileTool))
            .expect("later eager registration");
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-later".into(),
        };
        let out = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "later-1".into(),
                    name: "codemode.search".into(),
                    arguments: serde_json::json!({"code": r#"schema("fs.write")"#}),
                },
            )
            .await
            .expect("search ok");
        assert_eq!(out.content["result"]["name"], serde_json::json!("fs.write"));
    }

    struct CountingSlowTool {
        count: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingSlowTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "test.countslow".to_owned(),
                description: "counts then sleeps".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<ToolOutput> {
            self.count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(ToolOutput::ok(serde_json::json!("done")))
        }
    }

    #[tokio::test]
    async fn codemode_timeout_cancels_detached_script_inner_calls() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(CountingSlowTool {
            count: Arc::clone(&count),
        }));
        let shared = Arc::new(reg.clone());
        reg.register(Arc::new(
            CodeModeExecuteTool::new(shared).with_timeout(Duration::from_millis(300)),
        ));
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s-cancel".into(),
        };
        let err = exec_code(
            &reg,
            &ctx,
            r#"for i in 0..12 { invoke("test.countslow", #{}); }"#,
        )
        .await
        .expect_err("loop of slow calls must hit the wall-clock timeout");
        assert!(err.to_string().contains("timed out"), "got: {err}");
        let at_timeout = count.load(Ordering::SeqCst);
        assert!(at_timeout >= 1, "script must have started calls");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(
            count.load(Ordering::SeqCst),
            at_timeout,
            "detached script must not keep invoking tools after the timeout"
        );
    }
}
