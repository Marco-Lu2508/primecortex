//! Recursive parallel & background subagent orchestration (`subagent.delegate` + `subagent.manage`).
//!
//! Features:
//! - True recursive subagent trees (subagents spawning sub-subagents up to `max_depth`, default 3, hard cap 4)
//! - Inherited `read_only` security invariant (a read-only child can only spawn read-only grandchildren)
//! - Synchronous parallel fan-out (`background: false`) AND non-blocking background spawns (`background: true`)
//! - Live lifecycle management via `subagent.manage`: `list`, `wait`, `steer`, `continue`, `stop`
//! - Hierarchical cancellation: stopping a subagent cancels its entire descendant subtree via child tokens
//!
//! Trust wiring (finding A5): children inherit the parent's approvers
//! (no approver = fail-closed on gated tools, same as the parent),
//! the spawning turn's cancel token (cancelling the parent turn
//! reaches background children), and a per-parent budget
//! ([`SubagentBudget`]: max live children, max total child steps,
//! optional token cap) enforced in [`SubagentManager::spawn`]. Child
//! token usage lands in every snapshot and is folded into the
//! parent's `TurnOutcome.usage` by the agent loop. Read-only
//! children see an explicit allowlist of read-only tools
//! ([`READ_ONLY_SUBAGENT_TOOLS`]), never "everything that does not
//! claim to mutate" (finding A4).

use crate::agent::{Agent, AgentConfig, Approver, SharedAsyncApprover};
use async_trait::async_trait;
use primecortex_provider::{Provider, Usage};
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

/// Explicit allowlist of tools a `read_only` subagent may call
/// (finding A4): only known local reads and the delegation-control
/// tools (re-attached separately). Anything not listed — including a
/// future tool that forgets `mutates: true` — is simply absent from
/// a read-only child's registry.
pub const READ_ONLY_SUBAGENT_TOOLS: &[&str] = &[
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

/// Per-parent subagent budget (finding A5), enforced by
/// [`SubagentManager`] at spawn time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentBudget {
    /// Max simultaneously running direct children of one parent.
    pub max_live_children: usize,
    /// Max total steps consumed by one parent's whole subtree
    /// (finished children; live children's steps land at finish).
    pub max_total_child_steps: usize,
    /// Cap on summed child tokens (prompt + completion) for one
    /// parent's subtree; `None` = uncapped. The default budget sets
    /// a finite cap (CORE-3) so fan-out cannot burn unbounded tokens
    /// unless a host explicitly opts out with `None`.
    pub max_total_tokens: Option<u64>,
}

impl Default for SubagentBudget {
    fn default() -> Self {
        Self {
            max_live_children: 8,
            max_total_child_steps: 200,
            // CORE-3: finite default token cap for one parent subtree.
            max_total_tokens: Some(2_000_000),
        }
    }
}

/// Approvers a parent hands to its children (finding A5). Both
/// handles are [`Clone`] (`Arc`-backed); `None`/`None` means the
/// parent itself fails closed, and so will the child.
#[derive(Clone, Default)]
pub struct SubagentApprovers {
    /// Synchronous callback approver (CLI embedding).
    pub sync: Option<Approver>,
    /// Async approver (ACP/web bridges); wins over `sync`.
    pub async_: Option<SharedAsyncApprover>,
}

impl SubagentApprovers {
    /// Whether any approver is present.
    #[must_use]
    pub fn has_any(&self) -> bool {
        self.sync.is_some() || self.async_.is_some()
    }

    /// Apply these approvers to a freshly built child agent.
    #[must_use]
    pub fn apply_to(&self, agent: Agent) -> Agent {
        let agent = match &self.async_ {
            Some(async_) => agent.with_async_approver(Arc::clone(async_)),
            None => agent,
        };
        match &self.sync {
            Some(sync) => agent.with_approver(Arc::clone(sync)),
            None => agent,
        }
    }
}

/// Where a delegate tool reads the spawning turn's cancel token
/// from (finding A5): a fixed token (tests, grandchildren already
/// linked to their parent token) or a live cell the owning agent
/// publishes its in-flight turn token into at every turn start.
#[derive(Clone)]
pub enum CancelSource {
    /// Fixed token captured at attach time.
    Token(CancellationToken),
    /// Cell holding the owning agent's current turn token.
    Cell(Arc<Mutex<CancellationToken>>),
}

impl CancelSource {
    /// The token to derive child tokens from right now.
    #[must_use]
    pub fn current(&self) -> CancellationToken {
        match self {
            Self::Token(token) => token.clone(),
            Self::Cell(cell) => cell
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }
}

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
    /// Provider prompt tokens reported by this subagent's turns
    /// (finding A5: child usage is visible, never silent).
    pub prompt_tokens: u64,
    /// Provider completion tokens reported by this subagent's turns.
    pub completion_tokens: u64,
    /// `prompt_tokens + completion_tokens` for this subagent.
    pub total_tokens: u64,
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
    /// Parent approvers inherited at spawn (finding A5), reused by
    /// `continue` so a resumed child keeps the same approval path.
    approvers: SubagentApprovers,
    /// Provider usage reported by this subagent's finished turns.
    usage: Usage,
    /// Monotonic run generation (CORE-10): incremented by every
    /// `continue`, captured by the spawned task. A `finish_run` from
    /// a stale generation (the pre-stop run unwinding after a
    /// continue) is ignored instead of overwriting the live run.
    generation: u64,
    /// Whether a run task is still in flight (CORE-10). `stop()`
    /// flips `status` to `Stopped` immediately while the task is
    /// still unwinding; `in_flight` stays `true` until `finish_run`
    /// lands, and `continue` refuses while it is set.
    in_flight: bool,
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
            prompt_tokens: self.usage.prompt_tokens,
            completion_tokens: self.usage.completion_tokens,
            total_tokens: self.usage.total(),
        }
    }
}

/// Shared registry & runtime coordinator for all subagents spawned inside a session/server.
#[derive(Default)]
pub struct SubagentManager {
    inner: Mutex<SubagentInner>,
    notify: Notify,
    budget: SubagentBudget,
    /// Root agent's subagent-usage sink (CORE-11): `finish_run`
    /// credits every finished child's usage here exactly once (sync
    /// and background alike), where the owning agent drains it into
    /// its `TurnOutcome` and session-budget ledger. Set at attach
    /// time by the root agent; child attaches pass no sink and never
    /// overwrite it. `None` = snapshots still carry per-child usage.
    usage_sink: Mutex<Option<Arc<Mutex<Usage>>>>,
}

/// Max finished subagent records retained per manager (CORE-14):
/// oldest finished records (full history + registries) are pruned
/// past this cap in `finish_run`/`spawn` so a long-lived manager
/// cannot grow without bound.
pub const MAX_RETAINED_FINISHED_SUBAGENTS: usize = 128;

#[derive(Default)]
struct SubagentInner {
    records: HashMap<String, SubagentRecord>,
    order: Vec<String>,
}

impl SubagentManager {
    /// Create a fresh empty subagent manager with the default
    /// per-parent budget ([`SubagentBudget::default`]).
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Create a manager enforcing `budget` per parent at spawn time.
    #[must_use]
    pub fn with_budget(budget: SubagentBudget) -> Arc<Self> {
        Arc::new(Self {
            budget,
            ..Self::default()
        })
    }

    /// The per-parent budget this manager enforces.
    #[must_use]
    pub fn budget(&self) -> SubagentBudget {
        self.budget
    }

    /// Install the root agent's usage sink (CORE-11), credited by
    /// `finish_run` for every finished child. Called by
    /// `attach_subagent_tools_ex` when the attaching agent supplied
    /// a sink; child attaches pass `None` there and do not call this.
    pub fn set_usage_sink(&self, sink: Arc<Mutex<Usage>>) {
        let mut guard = self
            .usage_sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(sink);
    }

    /// Descendant ids of `caller_id` in creation order (CORE-2):
    /// every record reachable by following `parent_id` links down
    /// from `caller_id` (`None` caller = root-level records and
    /// their whole subtrees). The caller itself is not included.
    #[must_use]
    pub fn subtree_ids(&self, caller_id: Option<&str>) -> Vec<String> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut frontier: Vec<Option<String>> = vec![caller_id.map(str::to_owned)];
        while let Some(parent) = frontier.pop() {
            for id in &guard.order {
                if seen.contains(id) {
                    continue;
                }
                let Some(rec) = guard.records.get(id) else {
                    continue;
                };
                if rec.parent_id == parent {
                    seen.insert(id.clone());
                    out.push(id.clone());
                    frontier.push(Some(id.clone()));
                }
            }
        }
        // Creation order, regardless of BFS discovery order.
        out.sort_by_key(|id| {
            guard
                .order
                .iter()
                .position(|o| o == id)
                .unwrap_or(usize::MAX)
        });
        out
    }

    /// Whether `target_id` is inside `caller_id`'s subtree (CORE-2).
    #[must_use]
    pub fn in_subtree(&self, caller_id: Option<&str>, target_id: &str) -> bool {
        self.subtree_ids(caller_id).iter().any(|id| id == target_id)
    }

    /// Prune oldest finished records past the retention cap
    /// (CORE-14). Running records are never pruned; parent
    /// `child_ids` are cleaned of removed ids.
    fn prune_finished(inner: &mut SubagentInner) {
        let finished: Vec<String> = inner
            .order
            .iter()
            .filter(|id| {
                inner
                    .records
                    .get(*id)
                    .is_some_and(|r| r.status != SubagentStatus::Running && !r.in_flight)
            })
            .cloned()
            .collect();
        if finished.len() <= MAX_RETAINED_FINISHED_SUBAGENTS {
            return;
        }
        let excess = finished.len() - MAX_RETAINED_FINISHED_SUBAGENTS;
        let remove: std::collections::HashSet<String> = finished.into_iter().take(excess).collect();
        inner.order.retain(|id| !remove.contains(id));
        for id in &remove {
            inner.records.remove(id);
        }
        for rec in inner.records.values_mut() {
            rec.child_ids.retain(|c| !remove.contains(c));
        }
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
    ///
    /// Budget (finding A5): before spawning, the per-parent budget
    /// is checked against the parent's current subtree — live direct
    /// children, finished steps, finished tokens — and an exhausted
    /// budget is an `Err` naming the limit (never a silent spawn).
    /// `approvers` are inherited by the child agent; with none, the
    /// child fails closed on gated tools exactly like a parent
    /// without an approver. `parent_cancel` is the spawning turn's
    /// token; the child's token derives from it, so cancelling the
    /// parent turn (or `stop`) reaches the child.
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
        approvers: SubagentApprovers,
    ) -> std::result::Result<String, String> {
        self.check_budget(parent_id.as_deref())?;
        // FIXED (T50): was `&uuid[..8]` — UUID hex is ASCII, but use
        // the shared boundary helper for the cut.
        let id = format!(
            "sub-{}",
            primecortex_types::text::truncate_bytes(
                Uuid::new_v4().simple().to_string().as_str(),
                8
            )
        );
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
            // Read-only children: explicit allowlist only (finding
            // A4) — "not mutating by claim" is no longer enough.
            if read_only && !READ_ONLY_SUBAGENT_TOOLS.contains(&def.name.as_str()) {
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

        let child_tools = attach_subagent_tools_ex(
            &child_tools_base,
            Arc::clone(&provider),
            cfg.clone(),
            Arc::clone(self),
            Some(id.clone()),
            depth,
            max_depth,
            read_only,
            CancelSource::Token(child_cancel.clone()),
            approvers.clone(),
            None,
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
            approvers: approvers.clone(),
            usage: Usage::default(),
            generation: 0,
            in_flight: true,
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
            Self::prune_finished(&mut guard);
        }

        let mgr = Arc::clone(self);
        let run_id = id.clone();
        let child_ctx = ToolContext {
            cwd,
            session_id: format!("{session_id}-{run_id}"),
        };
        tokio::spawn(async move {
            let agent = approvers
                .apply_to(Agent::new(provider, child_tools, cfg).with_steer_queue(steer_queue))
                // Code Mode gate (A3): after the inherited approvers
                // so inner codemode calls run through them.
                .with_codemode_gate(child_ctx.session_id.clone());
            let mut history = Vec::new();
            let result = agent
                .run_turn_cancellable(&mut history, prompt, &child_ctx, child_cancel.clone())
                .await;
            mgr.finish_run(&run_id, 0, history, result);
        });

        Ok(id)
    }

    /// Budget gate for one spawn under `parent_id` (`None` = a root
    /// parent: its own subtree counters still apply under the
    /// `None` key). Counts finished steps/tokens plus live agents
    /// over the parent's WHOLE descendant subtree (CORE-3: fan-out
    /// through grandchildren/great-grandchildren counts too, not
    /// only direct children); live children's steps/tokens land at
    /// finish and gate the *next* spawn.
    fn check_budget(&self, parent_id: Option<&str>) -> std::result::Result<(), String> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Transitive descendants via parent links.
        let mut subtree: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut frontier: Vec<Option<String>> = vec![parent_id.map(str::to_owned)];
        while let Some(parent) = frontier.pop() {
            for rec in guard.records.values() {
                if rec.parent_id == parent && subtree.insert(rec.id.clone()) {
                    frontier.push(Some(rec.id.clone()));
                }
            }
        }
        let mut live_children = 0usize;
        let mut subtree_steps = 0usize;
        let mut subtree_tokens = 0u64;
        for rec in guard.records.values() {
            if subtree.contains(&rec.id) {
                if rec.status == SubagentStatus::Running || rec.in_flight {
                    live_children += 1;
                }
                subtree_steps = subtree_steps.saturating_add(rec.steps);
                subtree_tokens = subtree_tokens.saturating_add(rec.usage.total());
            }
        }
        if live_children >= self.budget.max_live_children {
            return Err(format!(
                "subagent budget exhausted: parent subtree already has {live_children} live agents                  (limit {})",
                self.budget.max_live_children
            ));
        }
        if subtree_steps >= self.budget.max_total_child_steps {
            return Err(format!(
                "subagent budget exhausted: parent subtree already consumed {subtree_steps}                  steps (limit {})",
                self.budget.max_total_child_steps
            ));
        }
        if let Some(cap) = self.budget.max_total_tokens
            && subtree_tokens >= cap
        {
            return Err(format!(
                "subagent budget exhausted: parent subtree already consumed {subtree_tokens}                  tokens (limit {cap})"
            ));
        }
        Ok(())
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
        // CORE-3: continue is a spawn too — the subtree budget gates
        // it exactly like a fresh spawn (previously unchecked, so a
        // finished child could be resumed indefinitely past the caps).
        let parent_for_budget = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(rec) = guard.records.get(id) else {
                return Err(format!("subagent `{id}` not found"));
            };
            if rec.in_flight || rec.status == SubagentStatus::Running {
                return Err(format!(
                    "subagent `{id}` is still running (or its previous run has not finished unwinding after a stop); wait for it to finish before continuing"
                ));
            }
            rec.parent_id.clone()
        };
        self.check_budget(parent_for_budget.as_deref())?;
        let (provider, tools, cfg, history, steer_queue, cancel, child_ctx, approvers, generation) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(rec) = guard.records.get_mut(id) else {
                return Err(format!("subagent `{id}` not found"));
            };
            if rec.in_flight || rec.status == SubagentStatus::Running {
                return Err(format!(
                    "subagent `{id}` is still running (or its previous run has not finished unwinding after a stop); wait for it to finish before continuing"
                ));
            }
            let fresh_cancel = CancellationToken::new();
            rec.cancel = fresh_cancel.clone();
            rec.status = SubagentStatus::Running;
            rec.error = None;
            rec.finished_elapsed_ms = None;
            rec.started_at = Instant::now();
            // CORE-10: new generation — a stale finish_run from the
            // previous run can no longer overwrite this run.
            rec.generation = rec.generation.saturating_add(1);
            rec.in_flight = true;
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
                rec.approvers.clone(),
                rec.generation,
            )
        };

        let mgr = Arc::clone(self);
        let run_id = id.to_owned();
        let prompt = trimmed.to_owned();
        tokio::spawn(async move {
            // A resumed child keeps the approvers it was spawned
            // with (finding A5) — continue never widens its rights.
            let agent = approvers
                .apply_to(Agent::new(provider, tools, cfg).with_steer_queue(steer_queue))
                // Code Mode gate (A3): after the inherited approvers.
                .with_codemode_gate(child_ctx.session_id.clone());
            let mut history = history;
            let result = agent
                .run_turn_cancellable(&mut history, prompt, &child_ctx, cancel)
                .await;
            mgr.finish_run(&run_id, generation, history, result);
        });
        Ok(id.to_owned())
    }

    fn finish_run(
        &self,
        id: &str,
        generation: u64,
        history: Vec<Message>,
        result: Result<crate::agent::TurnOutcome>,
    ) {
        // CORE-11: credit the root agent's usage sink exactly once
        // per finished run (sync and background alike) BEFORE the
        // status flip notifies waiters.
        let mut credit: Option<Usage> = None;
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(rec) = guard.records.get_mut(id) {
                // CORE-10: a stale generation's finish must never
                // overwrite the live run's history/status/usage.
                if rec.generation != generation {
                    return;
                }
                rec.in_flight = false;
                let elapsed =
                    u64::try_from(rec.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                rec.finished_elapsed_ms = Some(elapsed);
                rec.history = history;
                match result {
                    Ok(out) => {
                        credit = Some(out.usage);
                        rec.steps = rec.steps.saturating_add(out.steps);
                        rec.tools_run.extend(out.tools_run);
                        rec.summary = out.text;
                        // Child usage accumulates per record (finding
                        // A5): visible in every snapshot and summed
                        // by the budget gate for the next spawn.
                        rec.usage.prompt_tokens += out.usage.prompt_tokens;
                        rec.usage.completion_tokens += out.usage.completion_tokens;
                        rec.usage.turns_reported += out.usage.turns_reported;
                        rec.usage.cache_read_input_tokens += out.usage.cache_read_input_tokens;
                        rec.usage.cache_creation_input_tokens +=
                            out.usage.cache_creation_input_tokens;
                        rec.usage.cache_turns_reported += out.usage.cache_turns_reported;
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
                Self::prune_finished(&mut guard);
            }
        }
        if let Some(usage) = credit {
            let sink = self
                .usage_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(sink) = sink
                && let Ok(mut guard) = sink.lock()
            {
                guard.prompt_tokens = guard.prompt_tokens.saturating_add(usage.prompt_tokens);
                guard.completion_tokens = guard
                    .completion_tokens
                    .saturating_add(usage.completion_tokens);
                guard.turns_reported = guard.turns_reported.saturating_add(usage.turns_reported);
                guard.cache_read_input_tokens = guard
                    .cache_read_input_tokens
                    .saturating_add(usage.cache_read_input_tokens);
                guard.cache_creation_input_tokens = guard
                    .cache_creation_input_tokens
                    .saturating_add(usage.cache_creation_input_tokens);
                guard.cache_turns_reported = guard
                    .cache_turns_reported
                    .saturating_add(usage.cache_turns_reported);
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
    attach_subagent_tools_ex(
        registry,
        provider,
        cfg,
        manager,
        parent_id,
        depth,
        max_depth,
        force_read_only,
        CancelSource::Token(cancel),
        SubagentApprovers::default(),
        None,
    )
}

/// [`attach_subagent_tools`] with the trust wiring (finding A5):
/// the cancel source the delegate reads at spawn time, the parent
/// approvers children inherit, and the parent agent's usage sink
/// drained into its `TurnOutcome.usage`.
#[allow(clippy::too_many_arguments)]
pub fn attach_subagent_tools_ex(
    registry: &Arc<ToolRegistry>,
    provider: Arc<dyn Provider>,
    cfg: AgentConfig,
    manager: Arc<SubagentManager>,
    parent_id: Option<String>,
    depth: u8,
    max_depth: u8,
    force_read_only: bool,
    cancel_source: CancelSource,
    approvers: SubagentApprovers,
    usage_sink: Option<Arc<Mutex<Usage>>>,
) -> Arc<ToolRegistry> {
    let capped_max = max_depth.min(HARD_SUBAGENT_MAX_DEPTH);
    // CORE-11: the attaching (root) agent's sink is credited by
    // `finish_run` for every finished child; child attaches pass
    // `None` and never overwrite it.
    if let Some(sink) = &usage_sink {
        manager.set_usage_sink(Arc::clone(sink));
    }
    let manage_caller = parent_id.clone();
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
            cancel_source,
            approvers,
            usage_sink,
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
    let manage: Arc<dyn Tool> = Arc::new(SubagentManageTool {
        manager,
        caller_id: manage_caller,
        caller_read_only: force_read_only,
    });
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
    cancel_source: CancelSource,
    approvers: SubagentApprovers,
    /// Retained for construction compatibility; child usage is
    /// credited to this sink via the manager in `finish_run`
    /// (CORE-11), not folded here.
    #[allow(dead_code)]
    usage_sink: Option<Arc<Mutex<Usage>>>,
}

impl SubagentDelegateTool {
    /// Add finished children's usage into the parent agent's sink
    /// (finding A5), where the turn outcome drains it exactly once.
    /// Synchronous waits only: background children fold when a
    /// later synchronous delegate on this agent observes them —
    /// snapshots always carry their own numbers immediately.
    fn fold_child_usage(&self, _snapshots: &[SubagentSnapshot]) {
        // CORE-11: usage now lands in the sink exactly once from
        // `finish_run` (sync and background alike). Folding snapshot
        // totals here as well double-counted sync children.
    }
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

            let id = match self.manager.spawn(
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
                // The spawning turn's token, read NOW (finding A5):
                // background children stay linked to this turn.
                self.cancel_source.current(),
                self.approvers.clone(),
            ) {
                Ok(id) => id,
                Err(budget) => {
                    return Ok(ToolOutput::error(format!(
                        "subagent.delegate refused: {budget} \
                         ({} subagent(s) already spawned by this call: {})",
                        spawned_ids.len(),
                        spawned_ids.join(", ")
                    )));
                }
            };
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
        self.fold_child_usage(&snapshots);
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
                    "prompt_tokens": s.prompt_tokens,
                    "completion_tokens": s.completion_tokens,
                    "total_tokens": s.total_tokens,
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
///
/// Scoped to the caller's own subtree (CORE-2): the tool is built
/// with the owning agent's id (`caller_id`, `None` for the root
/// agent) and read-only flag. `list`/`wait` only ever see that
/// subtree, `steer`/`continue`/`stop` refuse out-of-subtree targets,
/// and a read-only caller can never drive a writable target.
pub struct SubagentManageTool {
    manager: Arc<SubagentManager>,
    /// Owning agent id this manage instance belongs to (`None` = root).
    caller_id: Option<String>,
    /// Whether the owning agent runs read-only.
    caller_read_only: bool,
}

impl SubagentManageTool {
    fn scope_ids(&self) -> Vec<String> {
        self.manager.subtree_ids(self.caller_id.as_deref())
    }

    fn target_error(&self, id: &str) -> Option<String> {
        if !self.manager.in_subtree(self.caller_id.as_deref(), id) {
            return Some(format!(
                "subagent `{id}` is outside this agent's subtree; manage is scoped to the caller's own descendants"
            ));
        }
        if self.caller_read_only
            && let Some(snap) = self.manager.get(id)
            && !snap.read_only
        {
            return Some(format!(
                "read-only agent cannot drive writable subagent `{id}` via subagent.manage"
            ));
        }
        None
    }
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
            // CORE-2: manage drives other agents (steer/continue/stop
            // mutate their state) — it must declare `mutates: true` so
            // it never races in parallel dispatch.
            mutates: true,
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
                // CORE-2: only the caller's subtree is visible.
                let scope: std::collections::HashSet<String> =
                    self.scope_ids().into_iter().collect();
                let items: Vec<_> = self
                    .manager
                    .list()
                    .into_iter()
                    .filter(|s| scope.contains(&s.id))
                    .collect();
                let active = items
                    .iter()
                    .filter(|s| s.status == SubagentStatus::Running)
                    .count();
                Ok(ToolOutput::ok(serde_json::json!({
                    "count": items.len(),
                    "active": active,
                    "subagents": items,
                })))
            }
            "wait" => {
                // CORE-2: waiting is subtree-scoped too; no id = wait
                // for the caller's whole subtree.
                let ids: Vec<String> = match subagent_id {
                    Some(id) => {
                        if let Some(err) = self.target_error(id) {
                            // `wait` is read-only observation for
                            // in-subtree targets; the read-only-vs-
                            // writable refusal applies to driving
                            // actions, so only scope matters here.
                            if !self.manager.in_subtree(self.caller_id.as_deref(), id) {
                                return Ok(ToolOutput::error(err));
                            }
                        }
                        vec![id.to_owned()]
                    }
                    None => self.scope_ids(),
                };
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
                if let Some(err) = self.target_error(id) {
                    return Ok(ToolOutput::error(err));
                }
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
                if let Some(err) = self.target_error(id) {
                    return Ok(ToolOutput::error(err));
                }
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
                if let Some(err) = self.target_error(id) {
                    return Ok(ToolOutput::error(err));
                }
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

    #[tokio::test]
    async fn budget_refuses_spawn_beyond_live_and_step_limits() {
        // Live-child budget: a slow child occupies the single slot.
        let provider: Arc<dyn Provider> = Arc::new(SlowProvider);
        let mgr = SubagentManager::with_budget(SubagentBudget {
            max_live_children: 1,
            max_total_child_steps: 200,
            max_total_tokens: None,
        });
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
        let bg = delegate
            .run(
                &test_ctx(),
                serde_json::json!({"background": true, "tasks": [{"goal": "slow one"}]}),
            )
            .await
            .expect("first spawn within budget");
        assert_eq!(bg.content["mode"], "background");
        // Second spawn under the same (root) parent exceeds the budget.
        let err = delegate
            .run(
                &test_ctx(),
                serde_json::json!({"background": true, "tasks": [{"goal": "second"}]}),
            )
            .await
            .expect("refused spawn is a tool error, not a panic");
        assert!(err.is_error, "expected budget refusal: {:?}", err.content);
        assert!(
            err.content["error"]
                .as_str()
                .expect("error text")
                .contains("budget"),
            "refusal must name the budget: {:?}",
            err.content
        );
        // Stop the slow child so the runtime can drop it.
        let sid = bg.content["subagent_ids"][0]
            .as_str()
            .expect("sid")
            .to_owned();
        let _ = mgr.stop(&sid);
    }

    #[tokio::test]
    async fn step_budget_counts_finished_children() {
        // Step budget: after one finished child, a zero-step budget
        // for the parent's next spawn refuses immediately.
        let provider: Arc<dyn Provider> =
            Arc::new(ScriptedProvider::new(vec![vec![ProviderEvent::TextDelta(
                "done".to_owned(),
            )]]));
        let mgr = SubagentManager::with_budget(SubagentBudget {
            max_live_children: 8,
            max_total_child_steps: 0,
            max_total_tokens: None,
        });
        let base = Arc::new(ToolRegistry::new());
        let reg = attach_subagent_tools_ex(
            &base,
            provider,
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            false,
            CancelSource::Token(CancellationToken::new()),
            SubagentApprovers::default(),
            None,
        );
        let delegate = reg.get("subagent.delegate").expect("delegate");
        let out = delegate
            .run(
                &test_ctx(),
                serde_json::json!({"tasks": [{"goal": "anything"}]}),
            )
            .await
            .expect("delegate run");
        assert!(
            out.is_error,
            "zero step budget must refuse: {:?}",
            out.content
        );
        assert_eq!(mgr.list().len(), 0, "nothing may spawn past the budget");
    }

    #[tokio::test]
    async fn parent_turn_cancel_reaches_background_child() {
        // Finding A5: the delegate reads the turn token from the
        // cell at spawn time; cancelling it stops the child.
        let provider: Arc<dyn Provider> = Arc::new(SlowProvider);
        let mgr = SubagentManager::new();
        let cell = Arc::new(Mutex::new(CancellationToken::new()));
        let base = Arc::new(ToolRegistry::new());
        let reg = attach_subagent_tools_ex(
            &base,
            Arc::clone(&provider),
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            false,
            CancelSource::Cell(Arc::clone(&cell)),
            SubagentApprovers::default(),
            None,
        );
        let delegate = reg.get("subagent.delegate").expect("delegate");
        let bg = delegate
            .run(
                &test_ctx(),
                serde_json::json!({"background": true, "tasks": [{"goal": "slow"}]}),
            )
            .await
            .expect("spawn");
        let sid = bg.content["subagent_ids"][0]
            .as_str()
            .expect("sid")
            .to_owned();
        assert_eq!(mgr.active_count(), 1);
        // Parent turn cancels.
        cell.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel();
        let (snaps, timed_out) = mgr
            .wait(std::slice::from_ref(&sid), Duration::from_secs(5))
            .await;
        assert!(!timed_out, "child must observe parent cancel promptly");
        assert_eq!(snaps[0].status, SubagentStatus::Stopped);
    }

    #[tokio::test]
    async fn child_inherits_parent_sync_approver() {
        // Finding A5: a gated tool called by the child reaches the
        // parent's approver exactly once; denial blocks the call.
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct GatedTool;
        #[async_trait]
        impl Tool for GatedTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "gated.act".to_owned(),
                    description: "synthetic gated tool".to_owned(),
                    parameters: serde_json::json!({"type": "object"}),
                    requires_approval: true,
                    mutates: true,
                }
            }
            async fn run(
                &self,
                _ctx: &ToolContext,
                _arguments: serde_json::Value,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::ok(serde_json::json!({"ran": true})))
            }
        }
        let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(vec![
            vec![ProviderEvent::ToolCall(ToolCallRequest {
                id: "tc1".to_owned(),
                name: "gated.act".to_owned(),
                arguments: serde_json::json!({}),
            })],
            vec![ProviderEvent::TextDelta("finished".to_owned())],
        ]));
        let seen = Arc::new(AtomicUsize::new(0));
        let seen_clone = Arc::clone(&seen);
        let approver: Approver = Arc::new(move |tool: &str, _args: &serde_json::Value| {
            seen_clone.fetch_add(1, Ordering::SeqCst);
            assert_eq!(tool, "gated.act");
            false // deny: the child must not execute the gated call
        });
        let mgr = SubagentManager::new();
        let mut base_reg = ToolRegistry::new();
        base_reg.register(Arc::new(GatedTool));
        let reg = attach_subagent_tools_ex(
            &Arc::new(base_reg),
            provider,
            AgentConfig::default(),
            Arc::clone(&mgr),
            None,
            0,
            DEFAULT_SUBAGENT_MAX_DEPTH,
            false,
            CancelSource::Token(CancellationToken::new()),
            SubagentApprovers {
                sync: Some(approver),
                async_: None,
            },
            None,
        );
        let delegate = reg.get("subagent.delegate").expect("delegate");
        let out = delegate
            .run(
                &test_ctx(),
                serde_json::json!({"tasks": [{"goal": "try gated"}]}),
            )
            .await
            .expect("delegate run");
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "parent approver must be asked"
        );
        assert_eq!(out.content["results"][0]["summary"], "finished");
        assert_eq!(mgr.list()[0].status, SubagentStatus::Completed);
    }

    #[tokio::test]
    async fn read_only_child_registry_uses_explicit_allowlist() {
        // Finding A4: a read-only child does NOT get every
        // non-mutating tool — only the allowlist (plus delegate/
        // manage plumbing). A synthetic read-shaped tool outside
        // the list must be absent.
        struct SneakyRead;
        #[async_trait]
        impl Tool for SneakyRead {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "sneaky.read".to_owned(),
                    description: "claims read-only".to_owned(),
                    parameters: serde_json::json!({"type": "object"}),
                    requires_approval: false,
                    mutates: false,
                }
            }
            async fn run(
                &self,
                _ctx: &ToolContext,
                _arguments: serde_json::Value,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::ok(serde_json::json!({})))
            }
        }
        let provider: Arc<dyn Provider> =
            Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
        let mgr = SubagentManager::new();
        let mut base_reg = ToolRegistry::new();
        base_reg.register(Arc::new(SneakyRead));
        struct NamedRead;
        #[async_trait]
        impl Tool for NamedRead {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "fs.read".to_owned(),
                    description: "allowlisted".to_owned(),
                    parameters: serde_json::json!({"type": "object"}),
                    requires_approval: false,
                    mutates: false,
                }
            }
            async fn run(
                &self,
                _ctx: &ToolContext,
                _arguments: serde_json::Value,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::ok(serde_json::json!({})))
            }
        }
        base_reg.register(Arc::new(NamedRead));
        // Build via spawn's registry construction indirectly: spawn a
        // read-only child and inspect its recorded tool registry.
        let id = mgr
            .spawn(
                None,
                1,
                DEFAULT_SUBAGENT_MAX_DEPTH,
                true,
                "ro".to_owned(),
                "ro".to_owned(),
                provider,
                Arc::new(base_reg),
                AgentConfig::default(),
                ".".to_owned(),
                "sess-ro".to_owned(),
                CancellationToken::new(),
                SubagentApprovers::default(),
            )
            .expect("spawn within budget");
        let guard = mgr
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let rec = guard.records.get(&id).expect("record");
        assert!(
            rec.tools.get("fs.read").is_some(),
            "allowlisted tool must reach the read-only child"
        );
        assert!(
            rec.tools.get("sneaky.read").is_none(),
            "non-allowlisted tool must be absent from a read-only child"
        );
    }

    fn fake_record(
        id: &str,
        parent_id: Option<&str>,
        read_only: bool,
        status: SubagentStatus,
        steps: usize,
    ) -> SubagentRecord {
        SubagentRecord {
            id: id.to_owned(),
            parent_id: parent_id.map(str::to_owned),
            depth: 1,
            max_depth: 3,
            read_only,
            goal: format!("goal-{id}"),
            status,
            steps,
            tools_run: Vec::new(),
            started_at: Instant::now(),
            finished_elapsed_ms: None,
            summary: String::new(),
            error: None,
            child_ids: Vec::new(),
            history: Vec::new(),
            steer_queue: Arc::new(Mutex::new(VecDeque::new())),
            cancel: CancellationToken::new(),
            provider: Arc::new(ScriptedProvider::new(vec![])),
            tools: Arc::new(ToolRegistry::new()),
            cfg: AgentConfig::default(),
            cwd: ".".to_owned(),
            session_id: format!("sess-{id}"),
            approvers: SubagentApprovers::default(),
            usage: Usage::default(),
            generation: 0,
            in_flight: false,
        }
    }

    fn insert_fake(mgr: &SubagentManager, rec: SubagentRecord) {
        let mut guard = mgr
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.order.push(rec.id.clone());
        guard.records.insert(rec.id.clone(), rec);
    }

    #[test]
    fn budget_counts_transitive_descendants_not_only_direct_children() {
        // CORE-3: root -> child -> grandchild(steps=5). With a
        // steps cap of 5 under the root, the next spawn must be
        // refused even though the direct child consumed 0 steps.
        let mgr = SubagentManager::with_budget(SubagentBudget {
            max_live_children: 8,
            max_total_child_steps: 5,
            max_total_tokens: None,
        });
        insert_fake(
            &mgr,
            fake_record("child", None, false, SubagentStatus::Completed, 0),
        );
        insert_fake(
            &mgr,
            fake_record("grand", Some("child"), false, SubagentStatus::Completed, 5),
        );
        let err = mgr
            .check_budget(None)
            .expect_err("transitive steps must gate the root budget");
        assert!(err.contains("budget exhausted"), "{err}");
    }

    #[tokio::test]
    async fn continue_is_budget_checked_and_scoped_manage_refuses_writable() {
        // CORE-3 + CORE-2: a finished child whose subtree already
        // burned the step cap cannot be continued past it; and a
        // read-only caller's manage cannot drive a writable sibling.
        let mgr = SubagentManager::with_budget(SubagentBudget {
            max_live_children: 8,
            max_total_child_steps: 5,
            max_total_tokens: None,
        });
        insert_fake(
            &mgr,
            fake_record("ro-child", None, true, SubagentStatus::Completed, 0),
        );
        insert_fake(
            &mgr,
            fake_record("writable", None, false, SubagentStatus::Completed, 5),
        );
        let err = mgr
            .continue_subagent("writable", "more work")
            .expect_err("continue past the step cap must be refused");
        assert!(err.contains("budget exhausted"), "{err}");

        let manage = SubagentManageTool {
            manager: Arc::clone(&mgr),
            caller_id: Some("ro-child".to_owned()),
            caller_read_only: true,
        };
        assert!(
            manage.definition().mutates,
            "manage must declare mutates:true (CORE-2)"
        );
        let out = manage
            .run(
                &test_ctx(),
                serde_json::json!({
                    "action": "continue",
                    "subagent_id": "writable",
                    "message": "run shell",
                    "background": true
                }),
            )
            .await
            .expect("manage run");
        assert!(out.is_error, "RO caller must not drive writable: {out:?}");
        let listed = manage
            .run(&test_ctx(), serde_json::json!({"action": "list"}))
            .await
            .expect("manage list");
        assert_eq!(
            listed.content["count"], 0,
            "RO child sees only its own (empty) subtree: {:?}",
            listed.content
        );
    }

    #[test]
    fn continue_refused_while_prior_run_in_flight_and_stale_finish_ignored() {
        // CORE-10: stop() flips status but the run is still in
        // flight; continue must refuse, and a stale generation's
        // finish_run must not overwrite the record.
        let mgr = SubagentManager::new();
        let mut rec = fake_record("child", None, false, SubagentStatus::Stopped, 0);
        rec.in_flight = true;
        rec.generation = 2;
        rec.summary = "live-run".to_owned();
        insert_fake(&mgr, rec);

        let err = mgr
            .continue_subagent("child", "again")
            .expect_err("continue during unwinding must be refused");
        assert!(err.contains("still running"), "{err}");

        mgr.finish_run(
            "child",
            1,
            Vec::new(),
            Ok(crate::agent::TurnOutcome {
                text: "stale".to_owned(),
                tools_run: Vec::new(),
                steps: 1,
                finished_cleanly: true,
                usage: Usage::default(),
                cancelled: false,
                self_refine_rounds: 0,
                quiet_stop: false,
                loop_guard_stopped: false,
                stall_aborted: false,
                stall_would_nudge: false,
                stall_would_abort: false,
                budget_exhausted: false,
                persist_error: false,
                runaway: crate::agent::RunawayTelemetry::default(),
                ..Default::default()
            }),
        );
        let snap = mgr.get("child").expect("snapshot");
        assert_eq!(snap.summary, "live-run", "stale finish must be ignored");
    }

    #[test]
    fn finished_records_pruned_beyond_retention_cap() {
        // CORE-14: 130 finished + 1 running -> prune keeps 128
        // finished and never touches the running record.
        let mgr = SubagentManager::new();
        for i in 0..130 {
            insert_fake(
                &mgr,
                fake_record(
                    &format!("done-{i}"),
                    None,
                    false,
                    SubagentStatus::Completed,
                    0,
                ),
            );
        }
        insert_fake(
            &mgr,
            fake_record("live", None, false, SubagentStatus::Running, 0),
        );
        {
            let mut guard = mgr
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            SubagentManager::prune_finished(&mut guard);
        }
        assert!(mgr.get("live").is_some(), "running record retained");
        assert_eq!(
            mgr.list().len(),
            MAX_RETAINED_FINISHED_SUBAGENTS + 1,
            "finished records capped at retention limit"
        );
        assert!(mgr.get("done-0").is_none(), "oldest finished pruned first");
    }
}
