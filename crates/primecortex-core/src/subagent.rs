//! Recursive parallel & background subagent orchestration (`subagent.delegate` + `subagent.manage`).
//!
//! Features:
//! - True recursive subagent trees (subagents spawning sub-subagents up to `max_depth`, default 3, hard cap 4)
//! - Inherited `read_only` security invariant (a read-only child can only spawn read-only grandchildren)
//! - Synchronous parallel fan-out (`background: false`) AND non-blocking background spawns (`background: true`)
//! - Live lifecycle management via `subagent.manage`: `list`, `wait`, `steer`, `continue`, `stop`
//! - Hierarchical cancellation: stopping a subagent cancels its entire descendant subtree via child tokens

use crate::agent::{Agent, AgentConfig};
use async_trait::async_trait;
use primecortex_provider::Provider;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{Message, Result, ToolDefinition, ToolOutput};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Default recursion cap for nested subagents:
/// depth 0 (root) -> depth 1 (child) -> depth 2 (grandchild) -> depth 3 (great-grandchild).
pub const DEFAULT_SUBAGENT_MAX_DEPTH: u8 = 3;

/// Hard safety ceiling for configured `max_depth`.
pub const HARD_SUBAGENT_MAX_DEPTH: u8 = 4;

/// Maximum tasks accepted in a single `subagent.delegate` invocation.
pub const MAX_SUBAGENT_TASKS_PER_CALL: usize = 6;

/// Lifecycle status of a tracked subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
    Stopped,
}

/// Serializable point-in-time snapshot of a subagent (for `list`, `wait`, TUI, and Web UI).
#[derive(Debug, Clone, Serialize)]
pub struct SubagentSnapshot {
    pub id: String,
    pub parent_id: Option<String>,
    pub depth: u8,
    pub max_depth: u8,
    pub read_only: bool,
    pub goal: String,
    pub status: SubagentStatus,
    pub steps: usize,
    pub tools_run: Vec<String>,
    pub elapsed_ms: u64,
    pub summary: String,
    pub error: Option<String>,
    pub child_ids: Vec<String>,
}

struct SubagentRecord {
    id: String,
    parent_id: Option<String>,
    depth: u8,
    max_depth: u8,
    read_only: bool,
    goal: String,
    status: SubagentStatus,
    steps: usize,
    tools_run: Vec<String>,
    started_at: Instant,
    finished_elapsed_ms: Option<u64>,
    summary: String,
    error: Option<String>,
    child_ids: Vec<String>,
    history: Vec<Message>,
    steer_queue: Arc<Mutex<VecDeque<String>>>,
    cancel: CancellationToken,
    // Kept so `continue` can resume the exact same child with preserved history & config.
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
    session_id: String,
}

impl SubagentRecord {
    fn snapshot(&self) -> SubagentSnapshot {
        let elapsed_ms = self.finished_elapsed_ms.unwrap_or_else(|| {
            u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        SubagentSnapshot {
            id: self.id.clone(),
            parent_id: self.parent_id.clone(),
            depth: self.depth,
            max_depth: self.max_depth,
            read_only: self.read_only,
            goal: self.goal.clone(),
            status: self.status,
            steps: self.steps,
            tools_run: self.tools_run.clone(),
            elapsed_ms,
            summary: self.summary.clone(),
            error: self.error.clone(),
            child_ids: self.child_ids.clone(),
        }
    }
}

/// Shared registry & runtime coordinator for all subagents spawned inside a session/server.
#[derive(Default)]
pub struct SubagentManager {
    inner: Mutex<SubagentInner>,
    notify: Notify,
}

#[derive(Default)]
struct SubagentInner {
    records: HashMap<String, SubagentRecord>,
    order: Vec<String>,
}

impl SubagentManager {
    /// Create a fresh empty subagent manager.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// List all tracked subagents in creation order (includes parent/child links for tree rendering).
    #[must_use]
    pub fn list(&self) -> Vec<SubagentSnapshot> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .order
            .iter()
            .filter_map(|id| guard.records.get(id).map(SubagentRecord::snapshot))
            .collect()
    }

    /// Fetch a single subagent snapshot by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<SubagentSnapshot> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.records.get(id).map(SubagentRecord::snapshot)
    }

    /// Count currently running subagents.
    #[must_use]
    pub fn active_count(&self) -> usize {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .records
            .values()
            .filter(|r| r.status == SubagentStatus::Running)
            .count()
    }

    /// Queue a live mid-turn steering message into a running subagent.
    pub fn steer(&self, id: &str, message: &str) -> std::result::Result<SubagentSnapshot, String> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err("steer message must not be empty".to_owned());
        }
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(rec) = guard.records.get(id) else {
            return Err(format!("subagent `{id}` not found"));
        };
        if rec.status != SubagentStatus::Running {
            return Err(format!(
                "subagent `{id}` is not running (status: {:?}); use action `continue` instead",
                rec.status
            ));
        }
        if let Ok(mut q) = rec.steer_queue.lock() {
            q.push_back(trimmed.to_owned());
        }
        Ok(rec.snapshot())
    }

    /// Cancel a running subagent and its entire descendant subtree.
    pub fn stop(&self, id: &str) -> std::result::Result<SubagentSnapshot, String> {
        let snap = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(rec) = guard.records.get_mut(id) else {
                return Err(format!("subagent `{id}` not found"));
            };
            rec.cancel.cancel();
            if rec.status == SubagentStatus::Running {
                rec.status = SubagentStatus::Stopped;
                rec.finished_elapsed_ms =
                    Some(u64::try_from(rec.started_at.elapsed().as_millis()).unwrap_or(u64::MAX));
            }
            rec.snapshot()
        };
        self.notify.notify_waiters();
        Ok(snap)
    }

    /// Wait until one subagent (or all running subagents when `ids` is empty) finishes or timeout expires.
    pub async fn wait(&self, ids: &[String], timeout: Duration) -> (Vec<SubagentSnapshot>, bool) {
        let deadline = Instant::now() + timeout;
        loop {
            let (snaps, done) = {
                let guard = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let target_ids: Vec<&String> = if ids.is_empty() {
                    guard.order.iter().collect()
                } else {
                    ids.iter().collect()
                };
                let mut snaps = Vec::with_capacity(target_ids.len());
                let mut all_done = true;
                for id in target_ids {
                    if let Some(rec) = guard.records.get(id) {
                        if rec.status == SubagentStatus::Running {
                            all_done = false;
                        }
                        snaps.push(rec.snapshot());
                    }
                }
                (snaps, all_done)
            };
            if done {
                return (snaps, false);
            }
            let now = Instant::now();
            if now >= deadline {
                return (snaps, true);
            }
            let remaining = deadline.saturating_duration_since(now);
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_millis(250)),
                self.notify.notified(),
            )
            .await;
        }
    }

    /// Spawn a new child subagent (non-blocking). Returns the newly assigned subagent ID.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        self: &Arc<Self>,
        parent_id: Option<String>,
        depth: u8,
        max_depth: u8,
        read_only: bool,
        goal: String,
        prompt: String,
        provider: Arc<dyn Provider>,
        base_tools: Arc<ToolRegistry>,
        mut cfg: AgentConfig,
        cwd: String,
        session_id: String,
        parent_cancel: CancellationToken,
    ) -> String {
        let id = format!("sub-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let child_cancel = parent_cancel.child_token();
        let steer_queue = Arc::new(Mutex::new(VecDeque::new()));

        let mut child_reg = ToolRegistry::new();
        for def in base_tools.definitions() {
            if def.name == "subagent.delegate"
                || def.name == "subagent.manage"
                || def.name == "clarify"
            {
                continue;
            }
            if read_only && (def.requires_approval || def.mutates) {
                continue;
            }
            if let Some(t) = base_tools.get(&def.name) {
                child_reg.register(t);
            }
        }
        let child_tools_base = Arc::new(child_reg);

        cfg.guardrails.max_steps = cfg.guardrails.max_steps.clamp(2, 16);
        let recursion_note = if depth < max_depth {
            format!(
                "You MAY spawn further nested subagents via `subagent.delegate` (remaining depth: {}) \
                 and control them via `subagent.manage` when independent parallel subtasks warrant it.",
                max_depth.saturating_sub(depth)
            )
        } else {
            "You are at the maximum recursion depth and must solve the goal directly without spawning further subagents."
                .to_owned()
        };
        let ro_note = if read_only {
            " You are running in read-only mode: do not modify files or run mutating actions."
        } else {
            ""
        };
        cfg.system = format!(
            "You are an isolated PrimeCortex subagent (id: {id}, depth {depth}/{max_depth}).\n\
             Focus strictly on the assigned goal using the available tools, verify facts directly, \
             and return a concise, factual summary with exact paths/results.\n\
             {recursion_note}{ro_note}"
        );

        let child_tools = attach_subagent_tools(
            &child_tools_base,
            Arc::clone(&provider),
            cfg.clone(),
            Arc::clone(self),
            Some(id.clone()),
            depth,
            max_depth,
            read_only,
            child_cancel.clone(),
        );

        let rec = SubagentRecord {
            id: id.clone(),
            parent_id: parent_id.clone(),
            depth,
            max_depth,
            read_only,
            goal,
            status: SubagentStatus::Running,
            steps: 0,
            tools_run: Vec::new(),
            started_at: Instant::now(),
            finished_elapsed_ms: None,
            summary: String::new(),
            error: None,
            child_ids: Vec::new(),
            history: Vec::new(),
            steer_queue: Arc::clone(&steer_queue),
            cancel: child_cancel.clone(),
            provider: Arc::clone(&provider),
            tools: Arc::clone(&child_tools),
            cfg: cfg.clone(),
            cwd: cwd.clone(),
            session_id: format!("{session_id}-{id}"),
        };

        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pid) = &parent_id
                && let Some(parent_rec) = guard.records.get_mut(pid)
            {
                parent_rec.child_ids.push(id.clone());
            }
            guard.order.push(id.clone());
            guard.records.insert(id.clone(), rec);
        }

        let mgr = Arc::clone(self);
        let run_id = id.clone();
        let child_ctx = ToolContext {
            cwd,
            session_id: format!("{session_id}-{run_id}"),
        };
        tokio::spawn(async move {
            let agent = Agent::new(provider, child_tools, cfg).with_steer_queue(steer_queue);
            let mut history = Vec::new();
            let result = agent
                .run_turn_cancellable(&mut history, prompt, &child_ctx, child_cancel.clone())
                .await;
            mgr.finish_run(&run_id, history, result);
        });

        id
    }

    /// Resume a finished subagent with a follow-up prompt in its preserved conversation history.
    pub fn continue_subagent(
        self: &Arc<Self>,
        id: &str,
        message: &str,
    ) -> std::result::Result<String, String> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err("continue message must not be empty".to_owned());
        }
        let (provider, tools, cfg, history, steer_queue, cancel, child_ctx) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(rec) = guard.records.get_mut(id) else {
                return Err(format!("subagent `{id}` not found"));
            };
            if rec.status == SubagentStatus::Running {
                return Err(format!(
                    "subagent `{id}` is still running; use action `steer` instead"
                ));
            }
            let fresh_cancel = CancellationToken::new();
            rec.cancel = fresh_cancel.clone();
            rec.status = SubagentStatus::Running;
            rec.error = None;
            rec.finished_elapsed_ms = None;
            rec.started_at = Instant::now();
            (
                Arc::clone(&rec.provider),
                Arc::clone(&rec.tools),
                rec.cfg.clone(),
                rec.history.clone(),
                Arc::clone(&rec.steer_queue),
                fresh_cancel,
                ToolContext {
                    cwd: rec.cwd.clone(),
                    session_id: rec.session_id.clone(),
                },
            )
        };

        let mgr = Arc::clone(self);
        let run_id = id.to_owned();
        let prompt = trimmed.to_owned();
        tokio::spawn(async move {
            let agent = Agent::new(provider, tools, cfg).with_steer_queue(steer_queue);
            let mut history = history;
            let result = agent
                .run_turn_cancellable(&mut history, prompt, &child_ctx, cancel)
                .await;
            mgr.finish_run(&run_id, history, result);
        });
        Ok(id.to_owned())
    }

    fn finish_run(
        &self,
        id: &str,
        history: Vec<Message>,
        result: Result<crate::agent::TurnOutcome>,
    ) {
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(rec) = guard.records.get_mut(id) {
                let elapsed =
                    u64::try_from(rec.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                rec.finished_elapsed_ms = Some(elapsed);
                rec.history = history;
                match result {
                    Ok(out) => {
                        rec.steps = rec.steps.saturating_add(out.steps);
                        rec.tools_run.extend(out.tools_run);
                        rec.summary = out.text;
                        if out.cancelled || rec.cancel.is_cancelled() {
                            rec.status = SubagentStatus::Stopped;
                        } else {
                            rec.status = SubagentStatus::Completed;
                        }
                    }
                    Err(e) => {
                        if rec.cancel.is_cancelled() {
                            rec.status = SubagentStatus::Stopped;
                        } else {
                            rec.status = SubagentStatus::Failed;
                            rec.error = Some(e.to_string());
                        }
                    }
                }
            }
        }
        self.notify.notify_waiters();
    }
}

/// Clone `registry` and attach `subagent.delegate` (when `depth < max_depth`) and `subagent.manage`.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn attach_subagent_tools(
    registry: &Arc<ToolRegistry>,
    provider: Arc<dyn Provider>,
    cfg: AgentConfig,
    manager: Arc<SubagentManager>,
    parent_id: Option<String>,
    depth: u8,
    max_depth: u8,
    force_read_only: bool,
    cancel: CancellationToken,
) -> Arc<ToolRegistry> {
    let capped_max = max_depth.min(HARD_SUBAGENT_MAX_DEPTH);
    let mut next = (**registry).clone();
    let defer_store = if next.has_deferred_proxies() {
        next.get("tool_search").and_then(|t| t.deferred_store())
    } else {
        None
    };
    if depth < capped_max {
        let delegate: Arc<dyn Tool> = Arc::new(SubagentDelegateTool {
            provider,
            base_tools: Arc::clone(registry),
            base_cfg: cfg,
            manager: Arc::clone(&manager),
            parent_id,
            depth,
            max_depth: capped_max,
            force_read_only,
            cancel,
        });
        let wrapped = match &defer_store {
            Some(store) => Arc::new(primecortex_tools::DeferredBuiltinTool::new(
                delegate,
                Arc::clone(store),
            )) as Arc<dyn Tool>,
            None => delegate,
        };
        next.register_replacing("subagent.delegate", wrapped);
    }
    let manage: Arc<dyn Tool> = Arc::new(SubagentManageTool { manager });
    let wrapped_manage = match &defer_store {
        Some(store) => Arc::new(primecortex_tools::DeferredBuiltinTool::new(
            manage,
            Arc::clone(store),
        )) as Arc<dyn Tool>,
        None => manage,
    };
    next.register_replacing("subagent.manage", wrapped_manage);
    Arc::new(next)
}

/// Convenience wrapper matching the original signature (uses a fresh [`SubagentManager`] and [`DEFAULT_SUBAGENT_MAX_DEPTH`]).
#[must_use]
pub fn with_subagent_tool(
    registry: &Arc<ToolRegistry>,
    provider: Arc<dyn Provider>,
    cfg: AgentConfig,
    depth: u8,
) -> Arc<ToolRegistry> {
    if depth >= DEFAULT_SUBAGENT_MAX_DEPTH {
        return Arc::clone(registry);
    }
    attach_subagent_tools(
        registry,
        provider,
        cfg,
        SubagentManager::new(),
        None,
        depth,
        DEFAULT_SUBAGENT_MAX_DEPTH,
        false,
        CancellationToken::new(),
    )
}

/// `subagent.delegate` — spawn 1..6 isolated parallel or background subagents,
/// with true recursive delegation (subagents can spawn sub-subagents up to `max_depth`).
pub struct SubagentDelegateTool {
    provider: Arc<dyn Provider>,
    base_tools: Arc<ToolRegistry>,
    base_cfg: AgentConfig,
    manager: Arc<SubagentManager>,
    parent_id: Option<String>,
    depth: u8,
    max_depth: u8,
    force_read_only: bool,
    cancel: CancellationToken,
}

#[async_trait]
impl Tool for SubagentDelegateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "subagent.delegate".to_owned(),
            description: format!(
                "Spawn 1 to {MAX_SUBAGENT_TASKS_PER_CALL} isolated parallel subagents \
                 (current depth {}/{}, recursive sub-subagents supported). \
                 Set `background: true` to return subagent IDs immediately and control/collect them \
                 via `subagent.manage` (`list`, `wait`, `steer`, `continue`, `stop`).",
                self.depth, self.max_depth
            ),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "background": {
                        "type": "boolean",
                        "description": "If true, spawn asynchronously and return subagent IDs immediately instead of waiting."
                    },
                    "tasks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_SUBAGENT_TASKS_PER_CALL,
                        "items": {
                            "type": "object",
                            "properties": {
                                "goal": {
                                    "type": "string",
                                    "description": "Specific, self-contained goal for this subagent."
                                },
                                "context": {
                                    "type": "string",
                                    "description": "Optional background paths, constraints, or findings."
                                },
                                "read_only": {
                                    "type": "boolean",
                                    "description": "If true, restrict this subagent (and any nested sub-subagents it spawns) to read-only tools."
                                },
                                "max_steps": {
                                    "type": "integer",
                                    "minimum": 2,
                                    "maximum": 16,
                                    "description": "Optional step cap for this subagent."
                                }
                            },
                            "required": ["goal"]
                        }
                    }
                },
                "required": ["tasks"]
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        if self.depth >= self.max_depth {
            return Ok(ToolOutput::error(format!(
                "subagent recursion depth limit ({}) reached",
                self.max_depth
            )));
        }
        let Some(tasks) = arguments.get("tasks").and_then(|v| v.as_array()) else {
            return Ok(ToolOutput::error("missing required `tasks` array"));
        };
        if tasks.is_empty() || tasks.len() > MAX_SUBAGENT_TASKS_PER_CALL {
            return Ok(ToolOutput::error(format!(
                "tasks must contain between 1 and {MAX_SUBAGENT_TASKS_PER_CALL} items"
            )));
        }
        let background = arguments
            .get("background")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        let mut spawned_ids = Vec::with_capacity(tasks.len());
        for item in tasks {
            let goal = item
                .get("goal")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            if goal.is_empty() {
                return Ok(ToolOutput::error("every task must have a non-empty `goal`"));
            }
            let extra_ctx = item
                .get("context")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let req_ro = item
                .get("read_only")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let read_only = self.force_read_only || req_ro;
            let mut child_cfg = self.base_cfg.clone();
            if let Some(steps) = item.get("max_steps").and_then(serde_json::Value::as_u64) {
                child_cfg.guardrails.max_steps = usize::try_from(steps).unwrap_or(12).clamp(2, 16);
            }
            let prompt = if extra_ctx.is_empty() {
                goal.clone()
            } else {
                format!("Goal:\n{goal}\n\nContext:\n{extra_ctx}")
            };

            let id = self.manager.spawn(
                self.parent_id.clone(),
                self.depth + 1,
                self.max_depth,
                read_only,
                goal,
                prompt,
                Arc::clone(&self.provider),
                Arc::clone(&self.base_tools),
                child_cfg,
                ctx.cwd.clone(),
                ctx.session_id.clone(),
                self.cancel.clone(),
            );
            spawned_ids.push(id);
        }

        if background {
            let snapshots: Vec<SubagentSnapshot> = spawned_ids
                .iter()
                .filter_map(|id| self.manager.get(id))
                .collect();
            return Ok(ToolOutput::ok(serde_json::json!({
                "mode": "background",
                "count": spawned_ids.len(),
                "subagent_ids": spawned_ids,
                "subagents": snapshots,
            })));
        }

        let (snapshots, timed_out) = self
            .manager
            .wait(&spawned_ids, Duration::from_secs(180))
            .await;
        let results: Vec<serde_json::Value> = snapshots
            .into_iter()
            .enumerate()
            .map(|(index, s)| {
                serde_json::json!({
                    "index": index,
                    "subagent_id": s.id,
                    "parent_id": s.parent_id,
                    "depth": s.depth,
                    "goal": s.goal,
                    "ok": s.status == SubagentStatus::Completed,
                    "status": s.status,
                    "steps": s.steps,
                    "tools_run": s.tools_run,
                    "elapsed_ms": s.elapsed_ms,
                    "child_ids": s.child_ids,
                    "summary": s.summary,
                    "error": s.error,
                })
            })
            .collect();
        Ok(ToolOutput::ok(serde_json::json!({
            "mode": "parallel",
            "count": results.len(),
            "timed_out": timed_out,
            "results": results,
        })))
    }
}

/// `subagent.manage` — inspect, wait on, live-steer, continue, or recursively stop subagents.
pub struct SubagentManageTool {
    manager: Arc<SubagentManager>,
}

#[async_trait]
impl Tool for SubagentManageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "subagent.manage".to_owned(),
            description: "Inspect or control spawned subagents (and nested sub-subagents): \
                `list` shows the full subagent tree, `wait` awaits completion, `steer` injects \
                live mid-turn guidance into a running subagent, `continue` sends a follow-up \
                into a finished subagent's preserved conversation, and `stop` cancels a subagent \
                and all of its nested children."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "wait", "steer", "continue", "stop"],
                        "description": "Control action to perform."
                    },
                    "subagent_id": {
                        "type": "string",
                        "description": "Target subagent ID (required for steer/continue/stop; optional for wait)."
                    },
                    "message": {
                        "type": "string",
                        "description": "Guidance text for `steer` or follow-up instruction for `continue`."
                    },
                    "background": {
                        "type": "boolean",
                        "description": "For `continue`: if true return immediately instead of waiting for completion."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 300000,
                        "description": "Timeout in milliseconds for `wait` / synchronous `continue` (default 120000)."
                    }
                },
                "required": ["action"]
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, _ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let action = arguments
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let subagent_id = arguments
            .get("subagent_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let timeout_ms = arguments
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(120_000)
            .clamp(100, 300_000);

        match action {
            "list" => {
                let items = self.manager.list();
                Ok(ToolOutput::ok(serde_json::json!({
                    "count": items.len(),
                    "active": self.manager.active_count(),
                    "subagents": items,
                })))
            }
            "wait" => {
                let ids: Vec<String> = subagent_id.map(|s| vec![s.to_owned()]).unwrap_or_default();
                let (items, timed_out) = self
                    .manager
                    .wait(&ids, Duration::from_millis(timeout_ms))
                    .await;
                Ok(ToolOutput::ok(serde_json::json!({
                    "count": items.len(),
                    "timed_out": timed_out,
                    "subagents": items,
                })))
            }
            "steer" => {
                let Some(id) = subagent_id else {
                    return Ok(ToolOutput::error("`subagent_id` is required for `steer`"));
                };
                let msg = arguments
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match self.manager.steer(id, msg) {
                    Ok(snap) => Ok(ToolOutput::ok(serde_json::json!({
                        "steered": true,
                        "subagent": snap,
                    }))),
                    Err(e) => Ok(ToolOutput::error(e)),
                }
            }
            "continue" => {
                let Some(id) = subagent_id else {
                    return Ok(ToolOutput::error(
                        "`subagent_id` is required for `continue`",
                    ));
                };
                let msg = arguments
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let background = arguments
                    .get("background")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if let Err(e) = self.manager.continue_subagent(id, msg) {
                    return Ok(ToolOutput::error(e));
                }
                if background {
                    return Ok(ToolOutput::ok(serde_json::json!({
                        "continued": true,
                        "mode": "background",
                        "subagent": self.manager.get(id),
                    })));
                }
                let (items, timed_out) = self
                    .manager
                    .wait(&[id.to_owned()], Duration::from_millis(timeout_ms))
                    .await;
                Ok(ToolOutput::ok(serde_json::json!({
                    "continued": true,
                    "timed_out": timed_out,
                    "subagent": items.into_iter().next(),
                })))
            }
            "stop" => {
                let Some(id) = subagent_id else {
                    return Ok(ToolOutput::error("`subagent_id` is required for `stop`"));
                };
                match self.manager.stop(id) {
                    Ok(snap) => Ok(ToolOutput::ok(serde_json::json!({
                        "stopped": true,
                        "subagent": snap,
                    }))),
                    Err(e) => Ok(ToolOutput::error(e)),
                }
            }
            other => Ok(ToolOutput::error(format!(
                "unknown subagent.manage action `{other}` (expected list, wait, steer, continue, stop)"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream::{self, Stream};
    use primecortex_provider::{CompletionRequest, ProviderEvent, ToolCallRequest};
    use std::pin::Pin;

    struct ScriptedProvider {
        turns: Mutex<VecDeque<Vec<ProviderEvent>>>,
    }

    impl ScriptedProvider {
        fn new(turns: Vec<Vec<ProviderEvent>>) -> Self {
            Self {
                turns: Mutex::new(turns.into()),
            }
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn slug(&self) -> &str {
            "scripted"
        }

        fn default_model(&self) -> &str {
            "scripted-model"
        }

        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
            let mut events = self
                .turns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()
                .unwrap_or_default();
            events.push(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: None,
                completion_tokens: None,
            });
            let wrapped: Vec<Result<ProviderEvent>> = events.into_iter().map(Ok).collect();
            Ok(Box::pin(stream::iter(wrapped)))
        }
    }

    fn test_ctx() -> ToolContext {
        ToolContext {
            cwd: ".".to_owned(),
            session_id: "sess-sub-test".to_owned(),
        }
    }

    #[tokio::test]
    async fn recursive_subagents_spawn_grandchildren_and_record_tree() {
        // Call 1 (depth 1 child): invokes `subagent.delegate` to spawn a depth-2 grandchild.
        // Call 2 (depth 2 grandchild): returns "grandchild-answer".
        // Call 3 (depth 1 child after grandchild finishes): returns "child-synthesized".
        let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(vec![
            vec![ProviderEvent::ToolCall(ToolCallRequest {
                id: "tc-grand".to_owned(),
                name: "subagent.delegate".to_owned(),
                arguments: serde_json::json!({
                    "tasks": [{"goal": "compute grandchild leaf", "read_only": true}]
                }),
            })],
            vec![ProviderEvent::TextDelta("grandchild-answer".to_owned())],
            vec![ProviderEvent::TextDelta("child-synthesized".to_owned())],
        ]));

        let mgr = SubagentManager::new();
        let base = Arc::new(ToolRegistry::new());
        let reg = attach_subagent_tools(
            &base,
            Arc::clone(&provider),
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            false,
            CancellationToken::new(),
        );
        let delegate = reg.get("subagent.delegate").expect("delegate registered");
        let out = delegate
            .run(
                &test_ctx(),
                serde_json::json!({
                    "tasks": [{"goal": "delegate to grandchild"}]
                }),
            )
            .await
            .expect("delegate run");
        assert!(!out.is_error, "unexpected error: {:?}", out.content);
        assert_eq!(out.content["results"][0]["summary"], "child-synthesized");
        let child_id = out.content["results"][0]["subagent_id"]
            .as_str()
            .expect("child id")
            .to_owned();
        let child_ids = out.content["results"][0]["child_ids"]
            .as_array()
            .expect("child_ids");
        assert_eq!(child_ids.len(), 1, "child must have spawned 1 grandchild");

        // Verify the full tree in SubagentManager.
        let tree = mgr.list();
        assert_eq!(tree.len(), 2);
        let grand = tree
            .iter()
            .find(|s| s.depth == 2)
            .expect("depth-2 grandchild");
        assert_eq!(grand.parent_id.as_deref(), Some(child_id.as_str()));
        assert_eq!(grand.summary, "grandchild-answer");
        assert!(grand.read_only);
    }

    #[tokio::test]
    async fn background_spawn_wait_continue_and_depth_cap() {
        let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(vec![
            vec![ProviderEvent::TextDelta("first-pass".to_owned())],
            vec![ProviderEvent::TextDelta("second-pass-continued".to_owned())],
        ]));

        let mgr = SubagentManager::new();
        let base = Arc::new(ToolRegistry::new());
        let reg = attach_subagent_tools(
            &base,
            Arc::clone(&provider),
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            false,
            CancellationToken::new(),
        );

        let delegate = reg.get("subagent.delegate").expect("delegate");
        let manage = reg.get("subagent.manage").expect("manage");

        let bg = delegate
            .run(
                &test_ctx(),
                serde_json::json!({
                    "background": true,
                    "tasks": [{"goal": "work in background"}]
                }),
            )
            .await
            .expect("bg spawn");
        assert_eq!(bg.content["mode"], "background");
        let sid = bg.content["subagent_ids"][0]
            .as_str()
            .expect("sid")
            .to_owned();

        let waited = manage
            .run(
                &test_ctx(),
                serde_json::json!({
                    "action": "wait",
                    "subagent_id": sid,
                    "timeout_ms": 5000
                }),
            )
            .await
            .expect("wait");
        assert_eq!(waited.content["subagents"][0]["summary"], "first-pass");

        let cont = manage
            .run(
                &test_ctx(),
                serde_json::json!({
                    "action": "continue",
                    "subagent_id": sid,
                    "message": "now refine your answer",
                    "timeout_ms": 5000
                }),
            )
            .await
            .expect("continue");
        assert_eq!(cont.content["subagent"]["summary"], "second-pass-continued");

        // Depth cap: at depth == max_depth, subagent.delegate is NOT attached.
        let deep = attach_subagent_tools(
            &base,
            provider,
            AgentConfig::default(),
            mgr,
            None,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            false,
            CancellationToken::new(),
        );
        assert!(!deep.contains("subagent.delegate"));
        assert!(deep.contains("subagent.manage"));
    }

    #[tokio::test]
    async fn read_only_inherits_to_grandchildren() {
        let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(vec![
            // Child tries to request read_only: false for grandchild — must be forced to true!
            vec![ProviderEvent::ToolCall(ToolCallRequest {
                id: "tc-ro".to_owned(),
                name: "subagent.delegate".to_owned(),
                arguments: serde_json::json!({
                    "tasks": [{"goal": "try write", "read_only": false}]
                }),
            })],
            vec![ProviderEvent::TextDelta("leaf".to_owned())],
            vec![ProviderEvent::TextDelta("done".to_owned())],
        ]));
        let mgr = SubagentManager::new();
        let base = Arc::new(ToolRegistry::new());
        let reg = attach_subagent_tools(
            &base,
            provider,
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            true,
            CancellationToken::new(),
        );
        let delegate = reg.get("subagent.delegate").expect("delegate");
        let _ = delegate
            .run(
                &test_ctx(),
                serde_json::json!({"tasks": [{"goal": "ro child", "read_only": false}]}),
            )
            .await
            .expect("run");
        for item in mgr.list() {
            assert!(
                item.read_only,
                "every descendant of a read_only subagent must stay read_only"
            );
        }
    }

    struct SlowProvider;

    #[async_trait]
    impl Provider for SlowProvider {
        fn slug(&self) -> &str {
            "slow"
        }

        fn default_model(&self) -> &str {
            "slow-model"
        }

        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(Box::pin(stream::iter(vec![Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: None,
                completion_tokens: None,
            })])))
        }
    }

    #[tokio::test]
    async fn live_steer_running_subagent_rejects_continue_and_stop_cancels_cleanly() {
        let provider: Arc<dyn Provider> = Arc::new(SlowProvider);
        let mgr = SubagentManager::new();
        let base = Arc::new(ToolRegistry::new());
        let reg = attach_subagent_tools(
            &base,
            provider,
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            false,
            CancellationToken::new(),
        );
        let delegate = reg.get("subagent.delegate").expect("delegate");
        let manage = reg.get("subagent.manage").expect("manage");

        let bg = delegate
            .run(
                &test_ctx(),
                serde_json::json!({
                    "background": true,
                    "tasks": [{"goal": "long running analysis"}]
                }),
            )
            .await
            .expect("bg spawn");
        let sid = bg.content["subagent_ids"][0]
            .as_str()
            .expect("sid")
            .to_owned();
        assert_eq!(mgr.active_count(), 1);

        // Steering a running subagent succeeds.
        let steered = manage
            .run(
                &test_ctx(),
                serde_json::json!({
                    "action": "steer",
                    "subagent_id": sid,
                    "message": "focus on error handling"
                }),
            )
            .await
            .expect("steer");
        assert!(!steered.is_error);
        assert_eq!(steered.content["steered"], true);

        // Continuing a still-running subagent is rejected cleanly.
        let bad_cont = manage
            .run(
                &test_ctx(),
                serde_json::json!({
                    "action": "continue",
                    "subagent_id": sid,
                    "message": "too early"
                }),
            )
            .await
            .expect("bad cont");
        assert!(bad_cont.is_error);

        // Short wait times out honestly.
        let waited = manage
            .run(
                &test_ctx(),
                serde_json::json!({
                    "action": "wait",
                    "subagent_id": sid,
                    "timeout_ms": 120
                }),
            )
            .await
            .expect("wait timeout");
        assert_eq!(waited.content["timed_out"], true);

        // Stop transitions status to Stopped and drops active count to 0.
        let stopped = manage
            .run(
                &test_ctx(),
                serde_json::json!({
                    "action": "stop",
                    "subagent_id": sid
                }),
            )
            .await
            .expect("stop");
        assert!(!stopped.is_error);
        assert_eq!(stopped.content["subagent"]["status"], "stopped");
        assert_eq!(mgr.active_count(), 0);
    }

    #[tokio::test]
    async fn parallel_six_task_fanout_and_input_validation_guards() {
        let provider: Arc<dyn Provider> = Arc::new(
            primecortex_provider::fake::FakeProvider::text_only("ok-worker"),
        );
        let mgr = SubagentManager::new();
        let base = Arc::new(ToolRegistry::new());
        // Requesting depth 99 must be capped at HARD_SUBAGENT_MAX_DEPTH (4).
        let reg = attach_subagent_tools(
            &base,
            provider,
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            99,
            false,
            CancellationToken::new(),
        );
        let delegate = reg.get("subagent.delegate").expect("delegate");
        let manage = reg.get("subagent.manage").expect("manage");

        // 6 concurrent tasks succeed.
        let tasks: Vec<_> = (0..MAX_SUBAGENT_TASKS_PER_CALL)
            .map(|i| serde_json::json!({"goal": format!("worker {i}"), "read_only": true}))
            .collect();
        let out = delegate
            .run(&test_ctx(), serde_json::json!({"tasks": tasks}))
            .await
            .expect("6 tasks");
        assert!(!out.is_error);
        assert_eq!(out.content["count"], MAX_SUBAGENT_TASKS_PER_CALL);
        let list = mgr.list();
        assert_eq!(list.len(), MAX_SUBAGENT_TASKS_PER_CALL);
        assert!(list.iter().all(|s| s.max_depth == HARD_SUBAGENT_MAX_DEPTH));

        // 7 tasks (> MAX) rejected cleanly.
        let too_many: Vec<_> = (0..=MAX_SUBAGENT_TASKS_PER_CALL)
            .map(|i| serde_json::json!({"goal": format!("worker {i}")}))
            .collect();
        let rej = delegate
            .run(&test_ctx(), serde_json::json!({"tasks": too_many}))
            .await
            .expect("too many");
        assert!(rej.is_error);

        // Unknown subagent_id and unknown action return clean tool errors.
        let unk_stop = manage
            .run(
                &test_ctx(),
                serde_json::json!({"action": "stop", "subagent_id": "sub-missing"}),
            )
            .await
            .expect("unk stop");
        assert!(unk_stop.is_error);
        let unk_act = manage
            .run(&test_ctx(), serde_json::json!({"action": "explode"}))
            .await
            .expect("unk action");
        assert!(unk_act.is_error);
    }
}
