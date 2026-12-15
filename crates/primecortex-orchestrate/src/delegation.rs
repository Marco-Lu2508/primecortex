//! Non-blocking delegation (Codeg-parity handoffs): mentioning an
//! agent in the web composer hands the task to that agent and
//! returns a handle immediately; the result is collected later as
//! a task card in the timeline / `GET …/delegations`.
//!
//! Honesty rules:
//! - Mentioning an agent that is **not installed** fails at handoff
//!   time with an honest `Unsupported` (no fake delegation).
//! - `primecortex` (self) delegates in-process through the real
//!   [`crate::wave`] machinery against the runner's provider —
//!   the same code path the web chat uses.
//! - Foreign agents delegate over real ACP stdio: spawn the binary,
//!   `initialize`, `session/new`, `session/prompt`, collect the
//!   final text. Any wire failure is recorded as a failed task
//!   card with the reason, never a fabricated success.
//! - Depth is bounded (1..=8, default 1): a delegated task may
//!   itself delegate only while `depth < max_depth`.

use crate::catalog::{AgentEntry, catalog_entry, not_installed_error};
use primecortex_core::{Agent, AgentConfig, TurnOutcome};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{Message, PrimeCortexError, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Default delegation depth (the lead may hand off once).
pub const DEFAULT_DELEGATION_DEPTH: u8 = 1;
/// Hard cap on delegation depth (Codeg range 1..=8).
pub const MAX_DELEGATION_DEPTH: u8 = 8;
/// Per-delegation wall-clock bound for foreign ACP agents.
const FOREIGN_TIMEOUT_SECS: u64 = 300;

/// Lifecycle of one delegation task (the timeline task row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationStatus {
    /// Handed off, worker still running.
    Running,
    /// Worker finished with a clean stop.
    Completed,
    /// Worker finished without a clean stop / unsupported target.
    Failed,
    /// Parent cancelled the task.
    Cancelled,
}

impl DelegationStatus {
    /// Stable label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl From<&crate::wave::ChildStatus> for DelegationStatus {
    /// The one status vocabulary: a wave child's terminal status
    /// maps onto the delegation card status (anything not cleanly
    /// completed or cancelled is a failure card).
    fn from(status: &crate::wave::ChildStatus) -> Self {
        match status {
            crate::wave::ChildStatus::Completed => Self::Completed,
            crate::wave::ChildStatus::Cancelled => Self::Cancelled,
            crate::wave::ChildStatus::Incomplete(_)
            | crate::wave::ChildStatus::Failed(_)
            | crate::wave::ChildStatus::TimedOut { .. }
            | crate::wave::ChildStatus::Panicked(_) => Self::Failed,
        }
    }
}

impl From<&crate::wave::ChildOutcome> for DelegationStatus {
    fn from(outcome: &crate::wave::ChildOutcome) -> Self {
        (&outcome.status).into()
    }
}

/// One delegation record (handle + eventual result).
#[derive(Debug, Clone)]
pub struct Delegation {
    /// Opaque handle returned to the caller at handoff time.
    pub id: String,
    /// Owning (lead) session the handoff was issued from.
    pub session_id: String,
    /// Target agent catalog id.
    pub agent_id: String,
    /// Personal-assistant name used, when delegated via one.
    pub assistant: Option<String>,
    /// Task text handed to the worker.
    pub task: String,
    /// Delegation depth of this task (1 = direct from the lead).
    pub depth: u8,
    /// Current lifecycle status.
    pub status: DelegationStatus,
    /// Worker result text (truncated for the card), when finished.
    pub result: Option<String>,
    /// Failure reason, when failed.
    pub error: Option<String>,
    /// Unix seconds when handed off.
    pub started_at: i64,
    /// Unix seconds when finished, when finished.
    pub finished_at: Option<i64>,
}

impl Delegation {
    /// JSON shape for the web UI (`task card` + polling endpoint).
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "session_id": self.session_id,
            "agent_id": self.agent_id,
            "assistant": self.assistant,
            "task": self.task,
            "depth": self.depth,
            "status": self.status.label(),
            "result": self.result,
            "error": self.error,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
        })
    }
}

/// In-memory delegation registry (handles, results, counters).
/// One instance lives in the web server state; the background-work
/// counter reads it.
#[derive(Default)]
pub struct DelegationHub {
    tasks: Mutex<HashMap<String, Delegation>>,
    /// CLI-10: per-delegation cancellation tokens, registered at
    /// handoff and fired by `cancel` so the worker actually stops
    /// (self-delegation via the wave token, foreign ACP via the
    /// prompt-wait race that kills the child process).
    cancels: Mutex<HashMap<String, CancellationToken>>,
}

impl DelegationHub {
    /// New empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of still-running delegations (background counter).
    pub async fn running_count(&self) -> usize {
        let map = self.tasks.lock().await;
        map.values()
            .filter(|d| d.status == DelegationStatus::Running)
            .count()
    }

    /// All delegations, newest first.
    pub async fn list(&self) -> Vec<Delegation> {
        let map = self.tasks.lock().await;
        let mut all: Vec<Delegation> = map.values().cloned().collect();
        all.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        all
    }

    /// One delegation by handle.
    pub async fn get(&self, id: &str) -> Option<Delegation> {
        self.tasks.lock().await.get(id).cloned()
    }

    /// Cancel a running delegation: marks the card cancelled AND
    /// fires the worker's cancellation token (CLI-10) so the worker
    /// stops spending tokens instead of running to completion
    /// behind a "cancelled" card. A worker that finishes afterwards
    /// does not overwrite the cancel.
    pub async fn cancel(&self, id: &str) -> bool {
        let cancelled = {
            let mut map = self.tasks.lock().await;
            match map.get_mut(id) {
                Some(d) if d.status == DelegationStatus::Running => {
                    d.status = DelegationStatus::Cancelled;
                    d.finished_at = Some(now_ts());
                    true
                }
                _ => false,
            }
        };
        if cancelled && let Some(token) = self.cancels.lock().await.remove(id) {
            token.cancel();
        }
        cancelled
    }

    async fn register_cancel(&self, id: &str, token: CancellationToken) {
        self.cancels.lock().await.insert(id.to_owned(), token);
    }

    async fn insert_running(&self, d: Delegation) {
        self.tasks.lock().await.insert(d.id.clone(), d);
    }

    async fn finish(
        &self,
        id: &str,
        status: DelegationStatus,
        result: Option<String>,
        error: Option<String>,
    ) {
        {
            let mut map = self.tasks.lock().await;
            if let Some(d) = map.get_mut(id)
                && d.status == DelegationStatus::Running
            {
                d.status = status;
                d.result = result;
                d.error = error;
                d.finished_at = Some(now_ts());
            }
        }
        // CLI-10: the worker is done (or was cancelled); its token
        // must not leak for a later delegation id reuse.
        self.cancels.lock().await.remove(id);
    }
}

fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Terminal result of one shared child turn (see
/// [`spawn_child_turn`]).
pub(crate) enum ChildTurnResult {
    /// The turn finished. A cancelled turn surfaces here as
    /// `Ok(outcome)` with `outcome.cancelled == true` (the core
    /// loop honours the token and returns promptly); `Err` is the
    /// agent/provider error, unchanged.
    Finished(Result<TurnOutcome>),
    /// The caller-supplied timeout fired; the turn future was
    /// dropped at the deadline, as every per-mechanism race did
    /// before consolidation. Carries the timeout that fired.
    TimedOut(Duration),
}

/// Build the one child-agent shape every spawn mechanism uses:
/// provider/tools/config plus the Code Mode gate stamped with the
/// child's session id. Approver inheritance, cancellation-token
/// propagation into nested subagents, and per-parent budgets stay
/// core's job (`SubagentManager`/`SubagentApprovers` in
/// `primecortex-core/src/subagent.rs`) — a child built here carries
/// no approver of its own (fail-closed on gated tools), exactly as
/// the wave/team/RLM builders did before consolidation.
pub(crate) fn child_agent(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    session_id: &str,
) -> Agent {
    Agent::new(provider, tools, cfg).with_codemode_gate(session_id.to_owned())
}

/// Run one child turn on an already-built agent, under `cancel`
/// and an optional `timeout`. This is the one place limits live:
/// the token is handed to the core loop (which publishes it for
/// nested subagents and reports `cancelled` outcomes), and the
/// timeout races the turn future, dropping it at the deadline.
pub(crate) async fn spawn_child_turn_on(
    agent: &Agent,
    history: &mut Vec<Message>,
    goal: String,
    ctx: &ToolContext,
    cancel: CancellationToken,
    timeout: Option<Duration>,
) -> ChildTurnResult {
    let run = agent.run_turn_cancellable(history, goal, ctx, cancel);
    match timeout {
        None => ChildTurnResult::Finished(run.await),
        Some(d) => match tokio::time::timeout(d, run).await {
            Ok(result) => ChildTurnResult::Finished(result),
            Err(_) => ChildTurnResult::TimedOut(d),
        },
    }
}

/// Build a child agent (see [`child_agent`]) and run one turn on
/// it under `cancel`/`timeout` (see [`spawn_child_turn_on`]).
/// `history` is the child's in-progress conversation (callers that
/// fold bus steers in, or keep persistent RLM history, pass theirs).
#[allow(
    clippy::too_many_arguments,
    reason = "child wiring (provider/tools/config/cwd/session/goal/history/token/timeout) — the spawn substrate every mechanism shares"
)]
pub(crate) async fn spawn_child_turn(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
    session_id: String,
    goal: String,
    history: &mut Vec<Message>,
    cancel: CancellationToken,
    timeout: Option<Duration>,
) -> ChildTurnResult {
    let agent = child_agent(provider, tools, cfg, &session_id);
    let ctx = ToolContext { cwd, session_id };
    spawn_child_turn_on(&agent, history, goal, &ctx, cancel, timeout).await
}

/// Everything a handoff needs (hub + catalog + self runtime).
pub struct DelegationContext {
    /// Delegation registry.
    pub hub: Arc<DelegationHub>,
    /// Catalog snapshot (probed at request time by the caller).
    pub catalog: Vec<AgentEntry>,
    /// Self provider (used for the in-process `primecortex` target).
    pub provider: Arc<dyn Provider>,
    /// Tool registry for self-delegation turns.
    pub tools: Arc<ToolRegistry>,
    /// Agent config for self-delegation turns.
    pub cfg: AgentConfig,
    /// Workspace cwd for worker turns.
    pub cwd: String,
    /// Configured maximum depth (1..=8, clamped).
    pub max_depth: u8,
    /// Optional Personal Assistant whose standing instructions and
    /// default options apply to this handoff.
    pub assistant: Option<crate::assistants::PersonalAssistant>,
}

impl DelegationContext {
    /// Clamp a requested/configured depth into the honest 1..=8 range.
    #[must_use]
    pub fn clamp_depth(depth: u8) -> u8 {
        depth.clamp(1, MAX_DELEGATION_DEPTH)
    }
}

/// Hand one task to `agent_id` without blocking. Returns the
/// running [`Delegation`] handle immediately; the worker runs in a
/// spawned task and lands its result in the hub.
///
/// Errors (before any spawn): unknown agent id, agent not
/// installed, or depth beyond the configured maximum.
pub async fn handoff(
    ctx: &DelegationContext,
    session_id: &str,
    agent_id: &str,
    task: &str,
    depth: u8,
) -> Result<Delegation> {
    let depth = DelegationContext::clamp_depth(depth);
    let max_depth = DelegationContext::clamp_depth(ctx.max_depth);
    if depth > max_depth {
        return Err(PrimeCortexError::InvalidInput(format!(
            "delegation depth {depth} exceeds the configured maximum {max_depth} \
             (range 1..={MAX_DELEGATION_DEPTH})"
        )));
    }
    let Some(entry) = catalog_entry(&ctx.catalog, agent_id) else {
        return Err(PrimeCortexError::NotFound(format!(
            "unknown agent {agent_id:?} (see GET /api/agents)"
        )));
    };
    if !entry.installed() {
        return Err(not_installed_error(entry));
    }
    let entry = entry.clone();

    let effective_task = match &ctx.assistant {
        Some(a) if !a.standing_instructions.trim().is_empty() => format!(
            "{}\n\nStanding instructions: {}",
            task,
            a.standing_instructions.trim()
        ),
        _ => task.to_owned(),
    };
    let delegation = Delegation {
        id: format!("del-{}", Uuid::new_v4()),
        session_id: session_id.to_owned(),
        agent_id: agent_id.to_owned(),
        assistant: ctx.assistant.as_ref().map(|a| a.name.clone()),
        task: effective_task.clone(),
        depth,
        status: DelegationStatus::Running,
        result: None,
        error: None,
        started_at: now_ts(),
        finished_at: None,
    };
    ctx.hub.insert_running(delegation.clone()).await;
    // CLI-10: register the worker's cancellation token BEFORE the
    // handle escapes, so `cancel` can always reach the worker.
    let cancel = CancellationToken::new();
    ctx.hub
        .register_cancel(&delegation.id, cancel.clone())
        .await;

    let hub = ctx.hub.clone();
    let id_clone = delegation.id.clone();
    let provider = ctx.provider.clone();
    let tools = ctx.tools.clone();
    let cfg = ctx.cfg.clone();
    let cwd = ctx.cwd.clone();
    tokio::spawn(async move {
        let (status, result, error) =
            run_delegation(&entry, &effective_task, provider, tools, cfg, &cwd, cancel).await;
        hub.finish(&id_clone, status, result, error).await;
    });
    Ok(delegation)
}

/// Execute one handoff (self in-process, foreign over ACP stdio).
/// `cancel` is the delegation's hub token (CLI-10): the self path
/// hands it to the wave, the foreign path races it against the
/// stdio round-trip and kills the child process on cancel.
async fn run_delegation(
    entry: &AgentEntry,
    task: &str,
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: &str,
    cancel: CancellationToken,
) -> (DelegationStatus, Option<String>, Option<String>) {
    if entry.id == "primecortex" {
        let label = format!("delegate:{}", entry.id);
        let outcomes = crate::wave::run_wave_with(
            provider,
            tools,
            cfg,
            cwd.to_owned(),
            vec![crate::wave::ChildTask {
                label,
                goal: task.to_owned(),
                isolation: crate::wave::IsolationMode::Shared,
            }],
            cancel,
            crate::wave::WaveConfig::unbounded(),
        )
        .await;
        return match outcomes.into_iter().next() {
            Some(o) if o.ok() => (
                DelegationStatus::Completed,
                Some(truncate(&o.summary, 8_000)),
                None,
            ),
            Some(o) => {
                let status = DelegationStatus::from(&o);
                (
                    status,
                    None,
                    Some(format!(
                        "worker {}: {}",
                        o.status.kind(),
                        truncate(&o.summary, 500)
                    )),
                )
            }
            None => (
                DelegationStatus::Failed,
                None,
                Some("wave returned no outcome".to_owned()),
            ),
        };
    }
    // Foreign ACP agent: real stdio round-trip.
    match run_foreign_acp(entry, task, cancel).await {
        Ok(text) => (
            DelegationStatus::Completed,
            Some(truncate(&text, 8_000)),
            None,
        ),
        Err(e) => (
            DelegationStatus::Failed,
            None,
            Some(truncate(&e.to_string(), 500)),
        ),
    }
}

/// `initialize` + `session/new` + `session/prompt` against a foreign
/// ACP binary over stdio; returns the assistant text.
///
/// CLI-3: a spec-conformant agent streams its answer as
/// `session/update` `agent_message_chunk` notifications and its
/// prompt result carries no text field — so the prompt wait
/// accumulates chunk text (falling back to any result text field)
/// and answers agent→client requests instead of ignoring them:
/// `session/request_permission` is denied (this delegation has no
/// interactive user to ask; deny-by-default matches the local
/// no-approver posture), every other request gets `-32601`.
/// CLI-10: `cancel` races the whole round-trip; on cancel the
/// child process tree is killed exactly as on timeout.
async fn run_foreign_acp(
    entry: &AgentEntry,
    task: &str,
    cancel: CancellationToken,
) -> Result<String> {
    use tokio::io::BufReader;
    let Some(path) = entry.found_path.clone() else {
        return Err(not_installed_error(entry));
    };
    let mut cmd = tokio::process::Command::new(&path);
    cmd.args(&entry.launch.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY (process-group): `pre_exec` only calls `setpgid`,
        // which is async-signal-safe; no Rust object state is touched.
        unsafe {
            cmd.as_std_mut().pre_exec(|| {
                if libc_setpgid() != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| PrimeCortexError::Tool(format!("spawn {}: {e}", entry.id)))?;
    let pid = child.id().map(|v| v as i32);
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| PrimeCortexError::Tool(format!("{}: no stdin pipe", entry.id)))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PrimeCortexError::Tool(format!("{}: no stdout pipe", entry.id)))?;
    let mut reader = BufReader::new(stdout);
    let mut streamed = String::new();

    let work = async {
        // initialize
        write_rpc(
            &mut stdin,
            1,
            "initialize",
            serde_json::json!({"protocolVersion": 1}),
        )
        .await?;
        let init = read_rpc_responding(&mut reader, &mut stdin, 1, entry, None).await?;
        if init.get("error").is_some() {
            return Err(PrimeCortexError::Tool(format!(
                "{} refused initialize: {}",
                entry.id,
                truncate(&init.to_string(), 300)
            )));
        }
        // session/new
        write_rpc(&mut stdin, 2, "session/new", serde_json::json!({"cwd": std::env::current_dir().ok().and_then(|p| p.to_str().map(ToOwned::to_owned))})).await?;
        let created = read_rpc_responding(&mut reader, &mut stdin, 2, entry, None).await?;
        let session_id = created
            .pointer("/result/sessionId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("default")
            .to_owned();
        // session/prompt
        write_rpc(
            &mut stdin,
            3,
            "session/prompt",
            serde_json::json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": task}],
            }),
        )
        .await?;
        let prompted =
            read_rpc_responding(&mut reader, &mut stdin, 3, entry, Some(&mut streamed)).await?;
        extract_acp_reply(&prompted, &streamed)
    };
    enum ForeignOutcome {
        Done(Result<String>),
        TimedOut,
        Cancelled,
    }
    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => ForeignOutcome::Cancelled,
        r = tokio::time::timeout(Duration::from_secs(FOREIGN_TIMEOUT_SECS), work) => match r {
            Ok(res) => ForeignOutcome::Done(res),
            Err(_) => ForeignOutcome::TimedOut,
        },
    };
    match outcome {
        ForeignOutcome::Done(r) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            r
        }
        ForeignOutcome::TimedOut | ForeignOutcome::Cancelled => {
            let cancelled = matches!(outcome, ForeignOutcome::Cancelled);
            // Never signal an unknown/invalid pid: `unwrap_or(-1)`
            // here used to mean `kill(-1, 9)` (every process of the
            // user). Only a real spawned-child pid (> 1) is signalled.
            if let Some(pid) = pid.filter(|p| *p > 1) {
                kill_process_tree(pid);
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            if cancelled {
                Err(PrimeCortexError::Tool(format!(
                    "{} delegation cancelled",
                    entry.id
                )))
            } else {
                Err(PrimeCortexError::Tool(format!(
                    "{} timed out after {FOREIGN_TIMEOUT_SECS}s",
                    entry.id
                )))
            }
        }
    }
}

async fn write_rpc<W>(stdin: &mut W, id: i64, method: &str, params: serde_json::Value) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    write_json_line(
        stdin,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        }),
    )
    .await
}

/// Write one JSON-RPC frame as a newline-terminated line + flush.
async fn write_json_line<W>(stdin: &mut W, value: &serde_json::Value) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt as _;
    let line = value.to_string();
    stdin
        .write_all(format!("{line}\n").as_bytes())
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("write rpc: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("flush rpc: {e}")))
}

/// Read frames until the response carrying `expect_id`, answering
/// agent→client requests on the way (CLI-3) and, when `streamed`
/// is given, accumulating `agent_message_chunk` text into it (the
/// spec-conformant reply channel). Responses to other ids and
/// non-message notifications are ignored; unparseable lines are
/// skipped as log noise, exactly as before.
async fn read_rpc_responding<R, W>(
    reader: &mut R,
    stdin: &mut W,
    expect_id: i64,
    entry: &AgentEntry,
    mut streamed: Option<&mut String>,
) -> Result<serde_json::Value>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncBufReadExt as _;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("{} read: {e}", entry.id)))?;
        if n == 0 {
            return Err(PrimeCortexError::Tool(format!(
                "{} closed the stream (no reply to id {expect_id})",
                entry.id
            )));
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue; // log/noise line on stdout: skip, keep waiting
        };
        if v.get("method").is_none()
            && v.get("id").and_then(serde_json::Value::as_i64) == Some(expect_id)
        {
            return Ok(v);
        }
        match v.get("method").and_then(|m| m.as_str()) {
            Some(method) if v.get("id").is_some() => {
                // Agent→client request: answer it now or the agent
                // waits (until the foreign timeout) for a reply
                // this path previously never sent.
                answer_agent_request(stdin, &v, method).await?;
            }
            Some(_) => {
                if let Some(buffer) = streamed.as_mut() {
                    accumulate_agent_chunk(&v, buffer);
                }
            }
            None => {}
        }
    }
}

/// Append one `agent_message_chunk` notification's text to `buffer`
/// (other update kinds — tool cards, thoughts — are not reply text).
fn accumulate_agent_chunk(frame: &serde_json::Value, buffer: &mut String) {
    let Some(update) = frame.pointer("/params/update") else {
        return;
    };
    if update.get("sessionUpdate").and_then(|v| v.as_str()) != Some("agent_message_chunk") {
        return;
    }
    if let Some(text) = update
        .pointer("/content/text")
        .and_then(|v| v.as_str())
        .or_else(|| update.get("text").and_then(|v| v.as_str()))
    {
        buffer.push_str(text);
    }
}

/// Answer one agent→client request from the delegation loop
/// (CLI-3). Permission asks are denied deny-by-default: a headless
/// delegation has no interactive user, so it must never silently
/// allow — it picks the agent's own reject option when offered
/// (else the spec `cancelled` outcome). Every other request is
/// `-32601` (unsupported here, honestly).
async fn answer_agent_request<W>(
    stdin: &mut W,
    request: &serde_json::Value,
    method: &str,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let id = request
        .get("id")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if method == "session/request_permission" {
        let reject = request
            .pointer("/params/options")
            .and_then(|v| v.as_array())
            .and_then(|options| {
                options.iter().find(|option| {
                    option
                        .get("kind")
                        .and_then(|k| k.as_str())
                        .is_some_and(|kind| kind.starts_with("reject"))
                })
            })
            .and_then(|option| option.get("optionId"))
            .cloned();
        let result = match reject {
            Some(option_id) => serde_json::json!({
                "outcome": {"outcome": "selected", "optionId": option_id},
            }),
            None => serde_json::json!({"outcome": {"outcome": "cancelled"}}),
        };
        return write_json_line(
            stdin,
            &serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
        )
        .await;
    }
    write_json_line(
        stdin,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("delegation client cannot answer {method}"),
            },
        }),
    )
    .await
}

/// Assistant text from a `session/prompt` exchange: result text
/// fields when the agent puts them there (PrimeCortex does,
/// non-spec), else the accumulated `agent_message_chunk` text the
/// prompt wait collected (CLI-3 — the spec-conformant channel),
/// else an explicit "no text in reply" failure — never a
/// fabricated summary.
fn extract_acp_reply(prompted: &serde_json::Value, streamed: &str) -> Result<String> {
    if let Some(err) = prompted.get("error") {
        return Err(PrimeCortexError::Tool(format!(
            "session/prompt failed: {}",
            truncate(&err.to_string(), 300)
        )));
    }
    for pointer in [
        "/result/text",
        "/result/output",
        "/result/_meta/text",
        "/result/_meta/primecortex/text",
    ] {
        if let Some(s) = prompted
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
        {
            return Ok(s.to_owned());
        }
    }
    // Spec-conformant agents answer only in streamed chunks (their
    // prompt result is just a stopReason): the accumulated chunk
    // text collected during the prompt wait is the reply.
    if !streamed.trim().is_empty() {
        return Ok(streamed.to_owned());
    }
    let stop = prompted
        .pointer("/result/stopReason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    Err(PrimeCortexError::Tool(format!(
        "agent answered (stopReason={stop}) but carried no text field in the prompt \
         result and streamed no agent_message_chunk text"
    )))
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>())
    }
}

#[cfg(unix)]
fn libc_setpgid() -> i32 {
    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    // SAFETY: plain FFI call with constant args; no Rust state touched.
    unsafe { setpgid(0, 0) }
}

#[cfg(unix)]
fn kill_process_tree(pid: i32) {
    // Refuse pid <= 1: `kill(1, 9)` targets init, `kill(-1, 9)`
    // targets every process of the caller, `kill(0, 9)` the whole
    // process group. None of those is ever a delegation worker.
    if pid <= 1 {
        return;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: FFI kill with constant signal numbers; ESRCH tolerated.
    unsafe {
        let _ = kill(-pid, 9);
        let _ = kill(pid, 9);
    }
}

#[cfg(not(unix))]
fn kill_process_tree(pid: i32) {
    let _ = pid;
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtin_registry;

    fn ctx_with(catalog: Vec<AgentEntry>) -> DelegationContext {
        DelegationContext {
            hub: Arc::new(DelegationHub::new()),
            catalog,
            provider: Arc::new(FakeProvider::text_only("worker done")),
            tools: Arc::new(builtin_registry()),
            cfg: AgentConfig::default(),
            cwd: "/tmp".to_owned(),
            max_depth: DEFAULT_DELEGATION_DEPTH,
            assistant: None,
        }
    }

    #[tokio::test]
    async fn handoff_to_self_completes_as_task_card() {
        let catalog = crate::catalog::probe_catalog_with(Some(""));
        // Force-install self by planting the current exe path.
        let mut catalog = catalog;
        if let Some(pc) = catalog.iter_mut().find(|e| e.id == "primecortex") {
            pc.found_path = Some("/bin/true".to_owned());
        }
        let ctx = ctx_with(catalog);
        let d = handoff(&ctx, "lead-1", "primecortex", "summarize the state", 1)
            .await
            .expect("handoff must return a handle immediately");
        assert_eq!(d.agent_id, "primecortex");
        assert_eq!(d.status, DelegationStatus::Running);
        // Poll the hub like the UI does (bounded).
        let mut final_d = d.clone();
        for _ in 0..100 {
            final_d = ctx.hub.get(&d.id).await.expect("task card");
            if final_d.status != DelegationStatus::Running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(final_d.status, DelegationStatus::Completed, "{final_d:?}");
        assert_eq!(final_d.result.as_deref(), Some("worker done"));
        assert_eq!(ctx.hub.running_count().await, 0);
    }

    #[tokio::test]
    async fn handoff_to_uninstalled_agent_is_honest_unsupported() {
        let catalog = crate::catalog::probe_catalog_with(Some(""));
        let ctx = ctx_with(catalog);
        let err = handoff(&ctx, "lead-1", "codex", "do a thing", 1)
            .await
            .expect_err("uninstalled agent must be refused at handoff");
        assert!(
            matches!(err, PrimeCortexError::Unsupported(_)),
            "got: {err:?}"
        );
        assert!(format!("{err}").contains("not installed"), "got: {err}");
        assert_eq!(ctx.hub.running_count().await, 0);
        assert!(
            ctx.hub.list().await.is_empty(),
            "no task card for refused handoffs"
        );
    }

    #[tokio::test]
    async fn handoff_beyond_configured_depth_is_refused() {
        let mut catalog = crate::catalog::probe_catalog_with(Some(""));
        if let Some(pc) = catalog.iter_mut().find(|e| e.id == "primecortex") {
            pc.found_path = Some("/bin/true".to_owned());
        }
        let ctx = ctx_with(catalog);
        let err = handoff(&ctx, "lead-1", "primecortex", "nested", 2)
            .await
            .expect_err("depth 2 exceeds configured max 1");
        assert!(
            matches!(err, PrimeCortexError::InvalidInput(_)),
            "got: {err:?}"
        );
        assert!(format!("{err}").contains("depth 2"), "got: {err}");
    }

    /// Stream that never yields; dropping it flips `dropped` (our
    /// stand-in for "the core loop abandoned this turn").
    struct HangingStream {
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl futures::Stream for HangingStream {
        type Item = primecortex_types::Result<primecortex_provider::ProviderEvent>;

        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Pending
        }
    }

    impl Drop for HangingStream {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    struct HangingProvider {
        started: Arc<std::sync::atomic::AtomicBool>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl primecortex_provider::Provider for HangingProvider {
        fn slug(&self) -> &str {
            "hanging"
        }

        fn default_model(&self) -> &str {
            "hanging-model"
        }

        async fn stream(
            &self,
            _req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            self.started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::pin(HangingStream {
                dropped: Arc::clone(&self.dropped),
            }))
        }
    }

    /// CLI-10: `DelegationHub::cancel` must actually stop the worker
    /// (its provider stream is dropped), not only flip the card.
    #[tokio::test]
    async fn hub_cancel_actually_stops_the_worker() {
        let mut catalog = crate::catalog::probe_catalog_with(Some(""));
        if let Some(pc) = catalog.iter_mut().find(|e| e.id == "primecortex") {
            pc.found_path = Some("/bin/true".to_owned());
        }
        let mut ctx = ctx_with(catalog);
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        ctx.provider = Arc::new(HangingProvider {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        });
        let d = handoff(&ctx, "lead-1", "primecortex", "hang forever", 1)
            .await
            .expect("handoff returns a handle");
        for _ in 0..200 {
            if started.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            started.load(std::sync::atomic::Ordering::SeqCst),
            "worker started"
        );
        assert!(ctx.hub.cancel(&d.id).await, "running delegation cancels");
        let mut stopped = false;
        for _ in 0..200 {
            if dropped.load(std::sync::atomic::Ordering::SeqCst) {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(stopped, "cancel must drop the worker's in-flight turn");
        let card = ctx.hub.get(&d.id).await.expect("card");
        assert_eq!(card.status, DelegationStatus::Cancelled);
    }

    /// CLI-3: a spec-conformant foreign agent streams
    /// `agent_message_chunk` updates and answers with no `text`
    /// field in the prompt result. The reply text lives in the
    /// chunks (accumulated during the prompt wait), and the
    /// agent→client permission request mid-stream must be answered
    /// (denied) instead of hanging the read until the timeout.
    #[tokio::test]
    async fn foreign_prompt_reply_comes_from_streamed_chunks() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let entry = crate::catalog::AgentEntry {
            id: "foreign".to_owned(),
            label: "Foreign".to_owned(),
            launch: crate::catalog::AgentLaunch {
                binary: "foreign".to_owned(),
                args: Vec::new(),
            },
            found_path: Some("foreign".to_owned()),
            acp_probe: None,
        };
        let payload = concat!(
            "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"Hello \"}}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":99,\"method\":\"session/request_permission\",\"params\":{\"sessionId\":\"s\",\"toolCall\":{\"toolCallId\":\"t1\",\"title\":\"shell.run\"},\"options\":[{\"optionId\":\"allow_once\",\"kind\":\"allow_once\"},{\"optionId\":\"reject_once\",\"kind\":\"reject_once\"}]}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"sessionId\":\"s\",\"update\":{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"world\"}}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"stopReason\":\"end_turn\"}}\n",
        );
        let (mut write_end, read_end) = tokio::io::duplex(64 * 1024);
        write_end.write_all(payload.as_bytes()).await.expect("seed");
        let mut reader = tokio::io::BufReader::new(read_end);
        // The delegation client's stdin side: answers written here
        // are what the foreign agent would read back.
        let (mut stdin, mut client_read) = tokio::io::duplex(64 * 1024);
        let mut streamed = String::new();
        let prompted = read_rpc_responding(&mut reader, &mut stdin, 3, &entry, Some(&mut streamed))
            .await
            .expect("prompt response frame");
        assert_eq!(streamed, "Hello world", "chunks accumulate in order");
        let reply = extract_acp_reply(&prompted, &streamed)
            .expect("streamed agent_message_chunk text must be the reply");
        assert_eq!(reply, "Hello world");
        // The mid-stream permission request was answered with the
        // agent's own reject option (deny-by-default), id echoed.
        drop(stdin);
        let mut answers = String::new();
        client_read
            .read_to_string(&mut answers)
            .await
            .expect("read answers");
        assert!(answers.contains("\"id\":99"), "answers: {answers}");
        assert!(
            answers.contains("reject_once"),
            "permission ask must be denied with its reject option: {answers}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_process_tree_refuses_invalid_pids() {
        // Guard: these calls must be no-ops (the test process itself
        // would be the victim if the guard regressed to kill(0/-1, 9)).
        kill_process_tree(-1);
        kill_process_tree(0);
        kill_process_tree(1);
    }

    #[cfg(unix)]
    #[test]
    fn kill_process_tree_still_kills_a_real_child() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let pid = i32::try_from(child.id()).expect("child pid fits i32");
        assert!(pid > 1);
        kill_process_tree(pid);
        let mut exited = false;
        for _ in 0..50 {
            if let Some(_status) = child.try_wait().expect("try_wait") {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(exited, "signalled child must exit");
    }
}
