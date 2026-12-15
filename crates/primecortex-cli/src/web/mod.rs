//! `primecortex web` — the real HTTP surface served by the same
//! binary: a small honest web UI plus an OpenAI-compatible API
//! (`/v1/chat/completions`, `/v1/models`) so Open WebUI / LibreChat /
//! LobeChat can talk to PrimeCortex.
//!
//! Security posture (stated, not hidden):
//! - The server binds loopback (`127.0.0.1`) by default; `--host`
//!   can widen it, which the CLI warns about loudly.
//! - When `PRIMECORTEX_WEB_TOKEN` is set, every `/api/*` and
//!   `/v1/*` request must carry it as `Authorization: Bearer <token>`
//!   or `X-PrimeCortex-Token`. `/health` stays open (probe) and the
//!   static HTML shell is served ungated so the browser can load —
//!   the API behind it is what is gated. Without a token the API is
//!   open to whoever can reach the bind address: loopback-only is
//!   the containment, and the startup banner says so.
//! - There is **no HTTPS in this binary**. Put a reverse proxy with
//!   TLS in front for anything beyond loopback.
//!
//! Turn execution is delegated to a [`TurnRunner`] seam: the CLI
//! wires the real provider/tool registry; tests wire the fake
//! provider. Approvals for gated tools arrive over the SSE event
//! `approval_requested` and are answered via
//! `POST /api/sessions/:id/approve` (the browser buttons).

pub mod auth;
pub mod live;
pub mod media_api;
pub mod proactive_api;
pub mod settings_api;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxPath, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{delete, get, post};
use futures::StreamExt;
use primecortex_core::{
    Agent, AsyncApprover, SessionSink, SessionStore, TurnObserver, TurnOutcome,
};
use primecortex_orchestrate::{
    AssistantStore, BotTeam, DelegationHub, PersonalAssistant, PluginStore, RoutineSpec,
    RoutineStore, RoutineTrigger, TeamStore, probe_catalog, run_team, verify_webhook_hmac,
};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{
    ContentPart, Message, PrimeCortexError, Role, Session, SessionId, SessionState,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};

/// Env var holding the optional web API bearer token.
pub const WEB_TOKEN_ENV: &str = "PRIMECORTEX_WEB_TOKEN";

/// Embedded single-file frontend (no build toolchain).
const INDEX_HTML: &str = include_str!("index.html");

/// Crisp SVG browser favicon served at `/favicon.svg` and `/favicon.ico`.
const FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#0f0f11"/><rect x="3" y="3" width="58" height="58" rx="13" fill="none" stroke="#2a2a32" stroke-width="2"/><path d="M32 13L49 23v18L32 51 15 41V23l17-10z" fill="none" stroke="#f2f2f5" stroke-width="3.6" stroke-linejoin="round"/><path d="M25 27l6 5-6 5M34 37h7" fill="none" stroke="#f2f2f5" stroke-width="3.6" stroke-linecap="round" stroke-linejoin="round"/></svg>"##;

/// Replayable broadcast handle for a detached background agent turn so closing the browser
/// never interrupts execution and reopening re-attaches to the live SSE stream seamlessly.
pub struct LiveTurnStream {
    replay: std::sync::Mutex<Vec<String>>,
    tx: tokio::sync::broadcast::Sender<String>,
    finished: std::sync::atomic::AtomicBool,
}

impl LiveTurnStream {
    fn new() -> Arc<Self> {
        let (tx, _) = tokio::sync::broadcast::channel(512);
        Arc::new(Self {
            replay: std::sync::Mutex::new(Vec::new()),
            tx,
            finished: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn push_frame(&self, frame: String) {
        if let Ok(mut buf) = self.replay.lock()
            && buf.len() < 4000
        {
            buf.push(frame.clone());
        }
        let _ = self.tx.send(frame);
    }

    fn finish(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn is_finished(&self) -> bool {
        self.finished.load(std::sync::atomic::Ordering::Acquire)
    }

    fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

/// Hard cap on one chat turn inside the web server (seconds — 1 hour so long multi-step
/// browser/coding tasks never cut off mid-run; users can stop any turn live).
const TURN_TIMEOUT_SECS: u64 = 3600;

/// Env var for the delegation depth cap (`1..=8`, default 1).
pub const WEB_DELEGATION_DEPTH_ENV: &str = "PRIMECORTEX_WEB_DELEGATION_DEPTH";

/// Delegation depth from env (clamped 1..=8; default 1).
#[must_use]
pub fn delegation_depth_from_env() -> u8 {
    let parsed = std::env::var(WEB_DELEGATION_DEPTH_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u8>().ok())
        .unwrap_or(primecortex_orchestrate::DEFAULT_DELEGATION_DEPTH);
    primecortex_orchestrate::DelegationContext::clamp_depth(parsed)
}

// ---------------------------------------------------------------------------
// Remote control (local variant, wave 6.6): paired devices over SSE
// ---------------------------------------------------------------------------

/// One paired remote device (second tab / phone on loopback).
/// Pairing is by a one-time code shown in the primary browser;
/// the device then holds a long-lived credential that can be
/// revoked server-side. There is no cloud and no discovery:
/// everything is loopback/token.
#[derive(Debug, Clone)]
pub struct RemoteDevice {
    /// Stable device id.
    pub id: String,
    /// Human label (user-supplied at pairing, defaulted).
    pub label: String,
    /// Long-lived device credential (shown once at pairing).
    pub credential: String,
    /// Unix seconds when paired.
    pub paired_at: i64,
    /// Whether this device may send steer messages (paired = true;
    /// the primary browser session is always allowed).
    pub can_steer: bool,
}

/// Registry of paired devices + live SSE subscribers per session.
#[derive(Default)]
pub struct RemoteHub {
    devices: Mutex<HashMap<String, RemoteDevice>>,
    /// Live transcript subscribers: session id -> sender clones.
    subscribers: Mutex<HashMap<SessionId, Vec<mpsc::Sender<TurnUiEvent>>>>,
    /// Steer inbox per session: messages queued for the running
    /// turn (consumed at the next step boundary by the runner
    /// wrapper; when no turn runs they persist as the next prompt).
    steer_inbox: Mutex<HashMap<SessionId, Vec<SteerMessage>>>,
    /// Active mid-turn steering queues per running session.
    live_queues:
        Mutex<HashMap<SessionId, Arc<std::sync::Mutex<std::collections::VecDeque<String>>>>>,
    /// Active cancellation tokens per running session (for `POST /api/sessions/{id}/cancel`).
    cancel_tokens: Mutex<HashMap<SessionId, tokio_util::sync::CancellationToken>>,
}

/// One steer message from a paired device (or the primary tab).
#[derive(Debug, Clone)]
pub struct SteerMessage {
    /// Sending device label (or `browser` for the primary tab).
    pub from: String,
    /// Message text.
    pub text: String,
    /// Unix seconds when sent.
    pub at: i64,
}

impl RemoteHub {
    /// New empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Generate a fresh one-time pairing code (6 digits, shown in
    /// the primary browser; the second device enters it once).
    #[must_use]
    pub fn new_pairing_code() -> String {
        let n = uuid::Uuid::new_v4().as_u128() % 1_000_000;
        format!("{n:06}")
    }

    /// Pair a device with a one-time code. The caller (primary
    /// browser flow) must have shown the code first; this function
    /// only records the pairing once the code matches the pending
    /// code registered via [`Self::begin_pairing`].
    pub async fn pair(&self, pending_code: &str, label: Option<String>) -> Option<RemoteDevice> {
        // Code check happens in the handler (single pending code);
        // here we only mint the credential + record.
        let _ = pending_code;
        let device = RemoteDevice {
            id: format!("dev-{}", uuid::Uuid::new_v4()),
            label: label
                .filter(|l| !l.trim().is_empty())
                .unwrap_or_else(|| "remote device".to_owned()),
            credential: format!("pcdev-{}", uuid::Uuid::new_v4()),
            paired_at: chrono::Utc::now().timestamp(),
            can_steer: true,
        };
        self.devices
            .lock()
            .await
            .insert(device.id.clone(), device.clone());
        Some(device)
    }

    /// All paired devices (credentials redacted for listing).
    pub async fn list(&self) -> Vec<serde_json::Value> {
        let map = self.devices.lock().await;
        map.values()
            .map(|d| {
                serde_json::json!({
                    "id": d.id,
                    "label": d.label,
                    "paired_at": d.paired_at,
                    "can_steer": d.can_steer,
                    "credential": "[hidden — shown once at pairing]",
                })
            })
            .collect()
    }

    /// Revoke a device (credential stops working immediately).
    pub async fn revoke(&self, id: &str) -> bool {
        self.devices.lock().await.remove(id).is_some()
    }

    /// Whether `credential` belongs to a live paired device.
    pub async fn credential_valid(&self, credential: &str) -> bool {
        let map = self.devices.lock().await;
        map.values().any(|d| d.credential == credential)
    }

    /// Subscribe to live transcript events of one session.
    pub async fn subscribe(&self, session_id: SessionId, tx: mpsc::Sender<TurnUiEvent>) {
        self.subscribers
            .lock()
            .await
            .entry(session_id)
            .or_default()
            .push(tx);
    }

    /// Non-blocking fan-out for synchronous observer callbacks
    /// (called from the agent loop; never awaits): try_lock the
    /// subscriber map and try_send to each live channel.
    pub fn broadcast_blocking(&self, session_id: SessionId, event: TurnUiEvent) {
        if let Ok(mut map) = self.subscribers.try_lock()
            && let Some(senders) = map.get_mut(&session_id)
        {
            senders.retain(|tx| tx.try_send(event.clone()).is_ok());
        }
    }

    /// Fan one event out to all live subscribers of a session
    /// (best-effort: full/dead channels are dropped).
    pub async fn broadcast(&self, session_id: SessionId, event: TurnUiEvent) {
        let mut map = self.subscribers.lock().await;
        if let Some(senders) = map.get_mut(&session_id) {
            senders.retain(|tx| tx.try_send(event.clone()).is_ok());
        }
    }

    /// Queue a steer message for a session.
    pub async fn queue_steer(&self, session_id: SessionId, msg: SteerMessage) {
        self.steer_inbox
            .lock()
            .await
            .entry(session_id)
            .or_default()
            .push(msg);
    }

    /// Drain queued steer messages for a session.
    pub async fn drain_steer(&self, session_id: SessionId) -> Vec<SteerMessage> {
        self.steer_inbox
            .lock()
            .await
            .remove(&session_id)
            .unwrap_or_default()
    }

    /// Register the active `steer_queue` of a running turn.
    pub async fn register_live_queue(
        &self,
        session_id: SessionId,
        q: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    ) {
        self.live_queues.lock().await.insert(session_id, q);
    }

    /// Unregister the active `steer_queue` after a turn completes.
    pub async fn unregister_live_queue(&self, session_id: SessionId) {
        self.live_queues.lock().await.remove(&session_id);
        self.cancel_tokens.lock().await.remove(&session_id);
    }

    /// Register a cancellation token for a running turn.
    pub async fn register_cancel(
        &self,
        session_id: SessionId,
        token: tokio_util::sync::CancellationToken,
    ) {
        self.cancel_tokens.lock().await.insert(session_id, token);
    }

    /// Cancel an active turn for `session_id` if running.
    pub async fn cancel_turn(&self, session_id: SessionId) -> bool {
        if let Some(tok) = self.cancel_tokens.lock().await.get(&session_id).cloned() {
            tok.cancel();
            return true;
        }
        false
    }

    /// Inject a steering message directly into the running turn if active.
    pub async fn push_live_steer(&self, session_id: SessionId, text: &str) -> bool {
        let q_opt = self.live_queues.lock().await.get(&session_id).cloned();
        if let Some(q) = q_opt
            && let Ok(mut guard) = q.lock()
        {
            guard.push_back(text.to_owned());
            return true;
        }
        false
    }

    /// Pending pairing code cell (one at a time, handler-owned via
    /// [`WebState::pending_pairing_code`]).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }
}

// ---------------------------------------------------------------------------
// Turn runner seam
// ---------------------------------------------------------------------------

/// Attachment descriptor passed from the Web UI into a chat turn.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct WebAttachmentInput {
    #[serde(default)]
    pub id: Option<String>,
    pub filename: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub data_base64: Option<String>,
}

/// Runs one user turn against a session history and streams the
/// observable events (text deltas, tool boundaries, approval asks)
/// to `tx`. The production implementation drives the real
/// [`Agent`]; tests drive the fake provider through the same code.
pub trait TurnRunner: Send + Sync {
    /// Run one turn; returns the outcome (text, tools, usage).
    /// `persist` distinguishes real web sessions (sink writes the
    /// store) from the stateless OpenAI surface (never persists
    /// under its ephemeral correlation id).
    #[allow(clippy::too_many_arguments)]
    fn run_turn<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>>;

    /// Run one turn carrying optional user attachments (images, PDFs, Office docs, audio/video).
    /// Default delegates to `run_turn` so test runners stay unchanged.
    #[allow(clippy::too_many_arguments)]
    fn run_turn_with_attachments<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        _attachments: Vec<WebAttachmentInput>,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        self.run_turn(session_id, history, text, events, approvals, cwd, persist)
    }
}

/// One UI-visible turn event (serialized as an SSE frame).
#[derive(Debug, Clone)]
pub enum TurnUiEvent {
    /// Assistant text delta from the provider.
    TextDelta(String),
    /// Reasoning/thinking delta from the provider.
    ThinkingDelta(String),
    /// A tool call started (approved/allowed).
    ToolStarted {
        /// Tool name.
        tool: String,
        /// JSON arguments (compact display string is produced by JS).
        arguments: serde_json::Value,
    },
    /// A tool call finished.
    ToolFinished {
        /// Tool name.
        tool: String,
        /// Whether the tool reported failure.
        is_error: bool,
    },
    /// Truncated tool execution output preview.
    ToolResult {
        /// Tool name.
        tool: String,
        /// Whether the tool reported failure.
        is_error: bool,
        /// Output preview text.
        preview: String,
    },
    /// A gated tool waits for the user's answer.
    ApprovalRequested {
        /// Approval correlation id (answered via `/approve`).
        approval_id: String,
        /// Tool name being gated.
        tool: String,
        /// JSON arguments awaiting approval.
        arguments: serde_json::Value,
    },
    /// The turn finished cleanly (or cancelled): final summary frame.
    Done {
        /// Full assistant text of the turn.
        text: String,
        /// Tool names run, in order.
        tools_run: Vec<String>,
        /// Model/tool rounds consumed.
        steps: usize,
        /// Whether the model stopped cleanly.
        finished_cleanly: bool,
        /// Machine-readable stop reason (`completed`, `max_steps`, `stall_aborted`, `cancelled`, `quiet_stop`).
        stop_reason: String,
        /// Whether the turn was cancelled.
        cancelled: bool,
        /// Prompt tokens reported by the provider.
        prompt_tokens: u64,
        /// Completion tokens reported by the provider.
        completion_tokens: u64,
    },
    /// The turn failed (provider/transport error).
    Error {
        /// Human-readable error text (never credentials).
        message: String,
    },
    /// One Self-Refine feedback round (Hermes-style) arrived.
    SelfRefineFeedback {
        /// Refine round index (1-based).
        round: usize,
        /// Feedback text from the model.
        feedback: String,
        /// Parsed verdict: continue refining?
        continue_: bool,
    },
    /// A paired remote device steered the session (live on SSE).
    RemoteSteer {
        /// Sending device label.
        from: String,
        /// Steer text.
        text: String,
    },
    /// A delegation task card appeared/updated in the timeline.
    DelegationUpdated {
        /// Delegation handle id.
        id: String,
        /// Target agent id.
        agent_id: String,
        /// Lifecycle label (`running`/`completed`/`failed`/`cancelled`).
        status: String,
        /// Worker result text, when finished.
        result: Option<String>,
        /// Failure reason, when failed.
        error: Option<String>,
    },
}

/// Agent-backed [`TurnRunner`]: builds one [`Agent`] per turn with
/// the SSE observer + approval hub wired in, plus an optional
/// persistence sink bound to the session (title derived from the
/// first user message, same rule as the CLI repl sink).
pub struct AgentTurnRunner {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    /// Agent configuration (system prompt, reasoning, guardrails).
    pub cfg: primecortex_core::AgentConfig,
    /// Optional session store for persistence (`None` = ephemeral).
    pub store: Option<Arc<SessionStore>>,
    /// Optional remote hub for live fan-out to paired devices.
    pub remote: Option<Arc<RemoteHub>>,
    /// Optional data directory for live provider/plugin switching.
    pub data_dir: Option<std::path::PathBuf>,
    /// Shared recursive subagent manager (exposed via `/api/subagents`).
    pub subagents: Arc<primecortex_core::SubagentManager>,
    /// Shared proactive inbox store (optional).
    pub inbox: Option<Arc<primecortex_orchestrate::InboxStore>>,
    /// Shared team knowledge sync store (optional).
    pub team_sync: Option<Arc<primecortex_vault::TeamSyncStore>>,
    /// When true (`--fake` flag), never swap to a live provider from `providers.json`.
    pub fake_locked: bool,
}

impl AgentTurnRunner {
    /// Build a runner without persistence (tests, ephemeral mode).
    #[must_use]
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: primecortex_core::AgentConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            cfg,
            store: None,
            remote: None,
            data_dir: None,
            subagents: primecortex_core::SubagentManager::new(),
            inbox: None,
            team_sync: None,
            fake_locked: false,
        }
    }

    /// Attach a shared proactive inbox store so `notify.user` is registered on every turn.
    #[must_use]
    pub fn with_inbox(mut self, inbox: Arc<primecortex_orchestrate::InboxStore>) -> Self {
        self.inbox = Some(inbox);
        self
    }

    /// Attach a shared team knowledge sync store so `team.share` / `team.recall` are registered.
    #[must_use]
    pub fn with_team_sync(mut self, team_sync: Arc<primecortex_vault::TeamSyncStore>) -> Self {
        self.team_sync = Some(team_sync);
        self
    }

    /// Share a [`primecortex_core::SubagentManager`] with the web server state.
    #[must_use]
    pub fn with_subagents_manager(
        mut self,
        subagents: Arc<primecortex_core::SubagentManager>,
    ) -> Self {
        self.subagents = subagents;
        self
    }

    /// Lock this runner to its initial fake provider (`--fake` CLI flag).
    #[must_use]
    pub fn with_fake_locked(mut self, locked: bool) -> Self {
        self.fake_locked = locked;
        self
    }

    /// Attach a data dir so Web-UI provider/plugin switches apply live per turn.
    #[must_use]
    pub fn with_data_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.data_dir = Some(dir);
        self
    }

    /// Attach the remote hub so turn events fan out to paired
    /// devices subscribed on this session (live transcript).
    #[must_use]
    pub fn with_remote(mut self, remote: Arc<RemoteHub>) -> Self {
        self.remote = Some(remote);
        self
    }

    /// Attach a session store so web turns persist (production).
    #[must_use]
    pub fn with_store(mut self, store: Arc<SessionStore>) -> Self {
        self.store = Some(store);
        self
    }
}

struct SseObserver {
    tx: mpsc::Sender<TurnUiEvent>,
    /// Optional remote hub + session for live fan-out (None = local only).
    remote: Option<(Arc<RemoteHub>, SessionId)>,
}

impl TurnObserver for SseObserver {
    fn on_text_delta(&self, delta: &str) {
        let ev = TurnUiEvent::TextDelta(delta.to_owned());
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_tool_started(&self, tool: &str, arguments: &serde_json::Value) {
        let ev = TurnUiEvent::ToolStarted {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_tool_finished(&self, tool: &str, is_error: bool) {
        let ev = TurnUiEvent::ToolFinished {
            tool: tool.to_owned(),
            is_error,
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_thinking_delta(&self, delta: &str) {
        let ev = TurnUiEvent::ThinkingDelta(delta.to_owned());
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_tool_result(&self, tool: &str, is_error: bool, output_preview: &str) {
        let ev = TurnUiEvent::ToolResult {
            tool: tool.to_owned(),
            is_error,
            preview: output_preview.to_owned(),
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_steer_applied(&self, steer_text: &str) {
        let ev = TurnUiEvent::RemoteSteer {
            from: "applied".to_owned(),
            text: steer_text.to_owned(),
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_self_refine_feedback(&self, round: usize, feedback: &str, continue_: bool) {
        let ev = TurnUiEvent::SelfRefineFeedback {
            round,
            feedback: feedback.to_owned(),
            continue_,
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }
}

/// 3-stage tool approval mode (composer safety selector).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    /// Ask before every gated (`requires_approval`) tool call.
    Ask = 0,
    /// Auto-approve local workspace edits/git/vault/canvas; still ask for shell, browser, network writes.
    WorkspaceAuto = 1,
    /// Auto-approve every tool call without pausing ("Uneingeschränkter Zugriff").
    FullAuto = 2,
}

impl ApprovalMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::WorkspaceAuto => "workspace",
            Self::FullAuto => "full_auto",
        }
    }

    #[must_use]
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "workspace" | "workspace_auto" | "auto-edit" => Self::WorkspaceAuto,
            "full_auto" | "full-auto" | "unrestricted" | "yolo" => Self::FullAuto,
            _ => Self::Ask,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::WorkspaceAuto,
            2 => Self::FullAuto,
            _ => Self::Ask,
        }
    }

    fn auto_approves(self, tool: &str) -> bool {
        match self {
            Self::Ask => false,
            Self::FullAuto => true,
            Self::WorkspaceAuto => {
                tool.starts_with("fs.")
                    || tool.starts_with("edit.")
                    || tool.starts_with("git.")
                    || tool.starts_with("vault.")
                    || tool.starts_with("canvas.")
                    || tool.starts_with("todo.")
            }
        }
    }
}

/// Approval hub: gated-tool asks park here until the browser (or a
/// test) answers via `POST /api/sessions/:id/approve`.
#[derive(Default)]
pub struct ApprovalHub {
    pending: Mutex<HashMap<String, oneshot::Sender<bool>>>,
    mode: std::sync::atomic::AtomicU8,
}

impl ApprovalHub {
    /// Return the active approval mode.
    #[must_use]
    pub fn mode(&self) -> ApprovalMode {
        ApprovalMode::from_u8(self.mode.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Update the active approval mode live.
    pub fn set_mode(&self, mode: ApprovalMode) {
        self.mode
            .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
    }

    /// Register a pending approval and return its id + receiver.
    /// The responder is dropped (deny) when nobody answers.
    fn register(&self, tool: &str) -> (String, oneshot::Receiver<bool>) {
        let id = format!("{}-{}", tool, uuid::Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        // try_lock-free path: register() is called from the approver
        // future which already holds no lock; blocking is fine here
        // because the map is only ever held for insert/remove.
        if let Ok(mut map) = self.pending.try_lock() {
            map.insert(id.clone(), tx);
        }
        (id, rx)
    }

    /// Answer a pending approval. `false` when unknown/expired.
    pub fn answer(&self, approval_id: &str, approved: bool) -> bool {
        let sender = match self.pending.try_lock() {
            Ok(mut map) => map.remove(approval_id),
            Err(_) => None,
        };
        match sender {
            Some(tx) => tx.send(approved).is_ok(),
            None => false,
        }
    }

    /// Release any queued approvals immediately when the user switches to `FullAuto`.
    pub fn approve_all_pending(&self) {
        if let Ok(mut map) = self.pending.try_lock() {
            for (_, tx) in map.drain() {
                let _ = tx.send(true);
            }
        }
    }
}

struct HubApprover {
    hub: Arc<ApprovalHub>,
    events: mpsc::Sender<TurnUiEvent>,
}

#[async_trait::async_trait]
impl AsyncApprover for HubApprover {
    async fn approve(&self, _session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
        if self.hub.mode().auto_approves(tool) {
            return true;
        }
        let (id, rx) = self.hub.register(tool);
        let _ = self
            .events
            .send(TurnUiEvent::ApprovalRequested {
                approval_id: id,
                tool: tool.to_owned(),
                arguments: arguments.clone(),
            })
            .await;
        rx.await.unwrap_or(false)
    }
}

impl TurnRunner for AgentTurnRunner {
    #[allow(clippy::too_many_arguments)]
    fn run_turn<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        self.run_turn_with_attachments(
            session_id,
            history,
            text,
            Vec::new(),
            events,
            approvals,
            cwd,
            persist,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_turn_with_attachments<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        attachments: Vec<WebAttachmentInput>,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        Box::pin(async move {
            let mut active_provider = Arc::clone(&self.provider);
            let mut active_wire_slug = "chat_completions".to_owned();
            let mut active_provider_id = active_provider.slug().to_owned();
            let mut active_model_id = active_provider.default_model().to_owned();
            let mut active_modalities: Option<Vec<String>> = None;
            let mut cfg = self.cfg.clone();
            // No artificial short turn cap: let long interactive browser/coding workflows run
            // to completion (loop-guard + stall-detector + live Stop button handle stuck states).
            cfg.guardrails.max_steps = cfg.guardrails.max_steps.max(1000);
            let mut turn_tools = (*self.tools).clone();
            if let Some(dir) = &self.data_dir {
                primecortex_tools::register_native_plugin_tools(&mut turn_tools, dir);
                primecortex_tools::register_harness_tools(&mut turn_tools, dir);
                if let Some(ref inbox) = self.inbox {
                    inbox.register_tools(&mut turn_tools);
                }
                if let Some(ref team) = self.team_sync {
                    team.register_tools(&mut turn_tools);
                }
                if let Some(extra) = primecortex_tools::HarnessConfig::load(dir).prompt_block() {
                    cfg.system.push_str(&extra);
                }
                let app_cfg = settings_api::AppSettings::load(dir);
                cfg.guardrails.max_steps = app_cfg.max_steps_per_turn.clamp(10, 5_000);
                if !app_cfg.system_prompt_append.trim().is_empty() {
                    cfg.system.push_str("\n\n[User Settings Instructions]\n");
                    cfg.system.push_str(app_cfg.system_prompt_append.trim());
                }
                if app_cfg.share_web_terminal_with_agent
                    && let Ok(open_terms) = primecortex_tools::web_list_sessions()
                    && !open_terms.is_empty()
                {
                    let summary: Vec<String> = open_terms
                        .iter()
                        .map(|t| {
                            format!(
                                "{}(owner={},cwd={},alive={})",
                                t.id, t.owner, t.cwd, t.alive
                            )
                        })
                        .collect();
                    cfg.system.push_str(&format!(
                        "\n\n[Open live PTY terminals: {} — you can inspect or drive them with shell.list, shell.read, shell.write, shell.wait]",
                        summary.join(", ")
                    ));
                }
            }
            if !self.fake_locked
                && let Some(dir) = &self.data_dir
            {
                let mcat = primecortex_provider::models_dev::ModelsDevCatalog::load_cached(dir);
                let oauth_store =
                    primecortex_provider::oauth::OAuthTokenStore::load(dir).unwrap_or_default();
                if let Ok(pcfg) = primecortex_provider::catalog::ProvidersConfig::load(dir)
                    && let Some(r) = pcfg.resolve_active_any(None)
                {
                    let effective_key = if r.api_key.is_empty() {
                        oauth_store
                            .get(&r.id)
                            .map(|t| t.access_token.clone())
                            .unwrap_or_default()
                    } else {
                        r.api_key.clone()
                    };
                    let model_info = primecortex_provider::models_dev::resolve_model_info(
                        Some(&mcat),
                        &r.id,
                        &r.model,
                    );
                    active_wire_slug = match r.wire {
                        primecortex_provider::catalog::WireKind::Gemini => "gemini",
                        primecortex_provider::catalog::WireKind::Vertex => "vertex",
                        primecortex_provider::catalog::WireKind::AzureFoundry => "azure_foundry",
                        primecortex_provider::catalog::WireKind::Messages => "messages",
                        primecortex_provider::catalog::WireKind::Responses => "responses",
                        primecortex_provider::catalog::WireKind::Bedrock => "bedrock",
                        primecortex_provider::catalog::WireKind::ChatCompletions
                        | primecortex_provider::catalog::WireKind::Fake => "chat_completions",
                    }
                    .to_owned();
                    active_provider_id = r.id.clone();
                    active_model_id = r.model.clone();
                    let mut mods = Vec::new();
                    if model_info.attachment {
                        mods.push("image".to_owned());
                        mods.push("pdf".to_owned());
                    }
                    if !mods.is_empty() {
                        active_modalities = Some(mods);
                    }
                    let requested_effort = pcfg
                        .reasoning_effort
                        .as_deref()
                        .unwrap_or(&cfg.reasoning_effort);
                    cfg.reasoning_effort = model_info
                        .reasoning
                        .clamp_level(requested_effort)
                        .unwrap_or_default();
                    active_provider = primecortex_provider::catalog::build_provider_for_wire(
                        &r.id,
                        r.wire,
                        effective_key,
                        r.base_url,
                        r.model,
                        r.region.as_deref(),
                    );
                }
                // Attach pure-Rust SharedVault (`vault.note`/`search`/`history`/`sync`) + A2A tools.
                let vault_dir = std::env::var("PRIMECORTEX_VAULT_DIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|_| dir.join("vault"));
                let instance = std::env::var("PRIMECORTEX_INSTANCE_ID")
                    .unwrap_or_else(|_| "primecortex".to_owned());
                if let Ok(vault) = primecortex_vault::SharedVault::open(vault_dir.clone(), instance)
                {
                    vault.register_tools(&mut turn_tools);
                }
                primecortex_a2a::register_a2a_tools(&mut turn_tools);
                let mut extra_sections = Vec::new();
                if let Ok(vdb) = primecortex_vault::RustVaultDb::open(&vault_dir) {
                    let digest = vdb.prompt_digest(12, 2400);
                    if !digest.is_empty() {
                        extra_sections.push(digest);
                    }
                }
                extra_sections.push(
                    "## Knowledge & Tool Efficiency\n\
                     - Proactively record newly discovered infrastructure, host details, service topology, user conventions, and reusable solutions in the shared vault via `vault.note` (and `vault.sync` when a Git remote is linked).\n\
                     - When working with many MCP tools or multi-step tool pipelines, prefer `codemode.search` + `codemode.execute` to keep schemas out of context."
                        .to_owned(),
                );
                let addendum = primecortex_orchestrate::PluginStore::active_prompt_addendum(dir);
                if !addendum.is_empty() {
                    extra_sections.push(addendum);
                }
                // Progressive on-demand layered skill disclosure (personal + optional team + workspace).
                // Zero extra Turn-1 tokens for solo users when no team/workspace skills exist!
                let skills_path = dir.join("skills");
                let team_skills_path = std::env::var("PRIMECORTEX_TEAM_SKILLS_DIR")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        let d = dir.join("team-skills");
                        d.is_dir().then_some(d)
                    });
                let ws_skills_path = std::path::Path::new(cwd)
                    .join(".primecortex")
                    .join("skills");
                let ws_opt = ws_skills_path.is_dir().then_some(ws_skills_path.as_path());
                if let Ok(skill_reg) = primecortex_skills::SkillRegistry::load_layered(
                    &skills_path,
                    team_skills_path.as_deref(),
                    ws_opt,
                ) {
                    let scored: Vec<(primecortex_types::Skill, f32)> = skill_reg
                        .select_for_project(&text, Some(cwd))
                        .into_iter()
                        .take(2)
                        .filter_map(|(name, score)| skill_reg.skill(&name).map(|sk| (sk, score)))
                        .collect();
                    let skill_block = primecortex_skills::render_turn_skills(&scored);
                    if !skill_block.is_empty() {
                        extra_sections.push(skill_block);
                    }
                }
                let combined_extra = extra_sections.join("\n\n");
                if !combined_extra.is_empty() {
                    if cfg.system.is_empty() {
                        cfg.system = combined_extra;
                    } else {
                        cfg.system = format!("{}\n\n{combined_extra}", cfg.system);
                    }
                }
            }
            // Route user attachments through capability-driven Pure-Rust multimodal router
            let mut extra_parts: Vec<primecortex_types::ContentPart> = Vec::new();
            if !attachments.is_empty() {
                let wire = primecortex_tools::AttachmentWire::from_slug(
                    &active_wire_slug,
                    &active_provider_id,
                );
                let caps = primecortex_tools::ModelMediaCapabilities::infer(
                    wire,
                    &active_model_id,
                    active_modalities.as_deref(),
                );
                for att in &attachments {
                    let raw_bytes = if let Some(ref b64) = att.data_base64 {
                        decode_std_base64(b64).unwrap_or_default()
                    } else if let Some(ref aid) = att.id
                        && let Some(dir) = &self.data_dir
                    {
                        load_uploaded_attachment_bytes(dir, aid).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if raw_bytes.is_empty() {
                        continue;
                    }
                    let routed = primecortex_tools::route_attachment(
                        &att.filename,
                        &att.mime_type,
                        &raw_bytes,
                        &caps,
                    );
                    extra_parts.push(routed.part);
                }
            }
            let mut agent = Agent::new(Arc::clone(&active_provider), Arc::new(turn_tools), cfg);
            let steer_queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
            let cancel_token = tokio_util::sync::CancellationToken::new();
            if let Some(hub) = &self.remote {
                hub.register_live_queue(session_id, Arc::clone(&steer_queue))
                    .await;
                hub.register_cancel(session_id, cancel_token.clone()).await;
            }
            agent = agent.with_steer_queue(steer_queue).with_subagent_manager(
                Arc::clone(&self.subagents),
                primecortex_core::DEFAULT_SUBAGENT_MAX_DEPTH,
            );
            if persist && let Some(store) = &self.store {
                let session = Session {
                    id: session_id,
                    title: None,
                    state: SessionState::Running,
                    provider: active_provider.slug().to_owned(),
                    model: active_provider.default_model().to_owned(),
                    cwd: cwd.to_owned(),
                    created_at: i64::MIN,
                    updated_at: i64::MIN,
                    goal: None,
                };
                agent = agent.with_sink(Arc::new(WebPersistSink {
                    store: Arc::clone(store),
                    session,
                }));
            }
            let observer: primecortex_core::SharedTurnObserver = Arc::new(SseObserver {
                tx: events.clone(),
                remote: self.remote.clone().map(|h| (h, session_id)),
            });
            let approver: primecortex_core::SharedAsyncApprover = Arc::new(HubApprover {
                hub: approvals,
                events,
            });
            let agent = agent.with_observer(observer).with_async_approver(approver);
            let ctx = ToolContext {
                cwd: cwd.to_owned(),
                session_id: session_id.to_string(),
            };
            let was_untitled = persist
                && self
                    .store
                    .as_ref()
                    .and_then(|st| st.load(session_id).ok())
                    .is_none_or(|(s, _)| s.title.is_none());
            let title_user_text = if was_untitled {
                text.clone()
            } else {
                String::new()
            };
            let res = agent
                .run_turn_cancellable_with_media(history, text, extra_parts, &ctx, cancel_token)
                .await
                .map_err(|e| e.to_string());
            if let Some(hub) = &self.remote {
                hub.unregister_live_queue(session_id).await;
            }
            if was_untitled
                && let Ok(ref turn_out) = res
                && let Some(store) = &self.store
            {
                let assistant_snippet: String = turn_out.text.chars().take(240).collect();
                spawn_ai_session_title(
                    Arc::clone(&active_provider),
                    Arc::clone(store),
                    session_id,
                    title_user_text,
                    assistant_snippet,
                );
            }
            res
        })
    }
}

/// Derive an immediate, readable zero-cost chat title from the user's first message
/// (cleans URLs like `https://www.schlaukopf.de/...` and filler verbs like `Öffne mal`).
#[must_use]
pub fn derive_smart_title(raw: &str) -> String {
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return String::new();
    }
    // Extract domain + last meaningful path segment if the prompt contains an http(s) URL.
    let mut url_domain: Option<String> = None;
    let mut url_topic: Option<String> = None;
    let mut non_url_words: Vec<&str> = Vec::new();
    for tok in cleaned.split_whitespace() {
        let stripped =
            tok.trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | '"' | '\'' | ',' | ';'));
        if stripped.starts_with("http://") || stripped.starts_with("https://") {
            let after_scheme = stripped
                .trim_start_matches("https://")
                .trim_start_matches("http://");
            let mut parts = after_scheme.splitn(2, '/');
            let host = parts.next().unwrap_or_default().trim_start_matches("www.");
            if let Some(dom) = host.split('.').next().filter(|s| !s.is_empty()) {
                let mut chs = dom.chars();
                if let Some(first) = chs.next() {
                    url_domain = Some(format!("{}{}", first.to_uppercase(), chs.as_str()));
                }
            }
            if let Some(path) = parts.next() {
                let seg = path
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default()
                    .split('/')
                    .rev()
                    .find(|s| s.len() >= 3 && !s.chars().all(|c| c.is_ascii_digit()));
                if let Some(s) = seg {
                    let pretty = s.replace(['-', '_'], " ");
                    let mut chs = pretty.chars();
                    if let Some(first) = chs.next() {
                        url_topic = Some(format!("{}{}", first.to_uppercase(), chs.as_str()));
                    }
                }
            }
        } else {
            non_url_words.push(tok);
        }
    }

    // If there's a quoted phrase (e.g. `"Ableitung und Steigung"` or `"Rust lang"`), prefer it!
    let quoted = cleaned
        .split('"')
        .nth(1)
        .or_else(|| cleaned.split('„').nth(1).and_then(|s| s.split('“').next()))
        .map(str::trim)
        .filter(|s| s.len() >= 2 && s.len() <= 36);

    if let Some(dom) = url_domain {
        let title = if let Some(q) = quoted {
            format!("{dom} · {q}")
        } else if let Some(topic) = url_topic {
            format!("{dom} · {topic}")
        } else {
            dom
        };
        return truncate_title(&title, 48);
    }

    // Strip casual leading filler words for concise readability.
    let mut rest = non_url_words.join(" ");
    for prefix in [
        "kannst du bitte ",
        "kannst du mal ",
        "kannst du ",
        "bitte ",
        "please ",
        "can you ",
        "öffne mal ",
        "mach mal ",
    ] {
        if rest.to_lowercase().starts_with(prefix) && rest.len() > prefix.len() + 3 {
            rest = rest[prefix.len()..].trim().to_owned();
            break;
        }
    }
    let mut chs = rest.chars();
    let capitalized = match chs.next() {
        Some(f) => format!("{}{}", f.to_uppercase(), chs.as_str()),
        None => rest,
    };
    truncate_title(&capitalized, 48)
}

fn truncate_title(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim().trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '„' | '“' | '*' | '`' | '.' | ':' | '!' | '?'
        )
    });
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let cut: String = trimmed.chars().take(max_chars).collect();
    match cut.rfind(' ') {
        Some(idx) if idx > max_chars / 2 => cut[..idx].trim_end().to_owned(),
        _ => cut,
    }
}

/// Non-blocking background AI chat-title generator:
/// generates a crisp 2-5 word title after Turn 1 without slowing down the chat response.
fn spawn_ai_session_title(
    provider: Arc<dyn Provider>,
    store: Arc<SessionStore>,
    session_id: SessionId,
    user_text: String,
    assistant_text: String,
) {
    tokio::spawn(async move {
        use futures::StreamExt;
        use primecortex_provider::{CompletionRequest, ProviderEvent};

        let user_short: String = user_text.chars().take(320).collect();
        let prompt = format!(
            "User: {user_short}\nAssistant: {assistant_text}\n\nTitle (2-5 words, same language, no quotes, no URL):"
        );
        let req = CompletionRequest {
            system: "Write a concise 2 to 5 word chat sidebar title in the same language as the user. Output ONLY the title text — no quotes, no markdown, no URLs, no trailing period.".to_owned(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            reasoning_effort: "low".to_owned(),
            max_tokens: Some(1024),
            response_format: None,
        };
        let Ok(Ok(mut stream)) =
            tokio::time::timeout(Duration::from_secs(20), provider.stream(req)).await
        else {
            return;
        };
        let mut raw = String::new();
        while let Ok(Some(item)) =
            tokio::time::timeout(Duration::from_secs(15), stream.next()).await
        {
            if let Ok(ProviderEvent::TextDelta(t)) = item {
                raw.push_str(&t);
                if raw.len() > 120 {
                    break;
                }
            }
        }
        let first_line = raw
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        let clean = truncate_title(first_line, 52);
        if clean.chars().count() < 3
            || clean.to_lowercase().contains("http://")
            || clean.to_lowercase().contains("https://")
        {
            return;
        }
        if let Ok((mut sess, msgs)) = store.load(session_id) {
            sess.title = Some(clean);
            let _ = store.save(&sess, &msgs);
        }
    });
}

struct WebPersistSink {
    store: Arc<SessionStore>,
    session: Session,
}

impl SessionSink for WebPersistSink {
    fn on_turn(
        &self,
        _session_id: SessionId,
        history: &[Message],
        _steps: usize,
    ) -> primecortex_types::Result<()> {
        let mut s = self.session.clone();
        // Always preserve an existing AI-generated or user-renamed title first!
        if let Ok((existing, _)) = self.store.load(s.id) {
            s.created_at = existing.created_at;
            if existing.title.is_some() {
                s.title = existing.title;
            }
        } else {
            s.created_at = chrono::Utc::now().timestamp();
        }
        if s.title.is_none()
            && let Some(first) = history.iter().find(|m| m.role == Role::User)
        {
            let title = derive_smart_title(&first.plain_text());
            if !title.is_empty() {
                s.title = Some(title);
            }
        }
        s.updated_at = chrono::Utc::now().timestamp();
        s.state = SessionState::Idle;
        // Strip transient base64 vision screenshot blobs before writing session history to disk.
        let clean_history: Vec<Message> = history
            .iter()
            .map(|m| {
                if m.role != Role::Tool {
                    return m.clone();
                }
                let mut cloned = m.clone();
                for part in &mut cloned.content {
                    if let ContentPart::ToolResult { content, .. } = part
                        && let Some(obj) = content.as_object_mut()
                        && obj.remove("_vision_image_data_url").is_some()
                    {
                        obj.insert("vision_attached".to_owned(), serde_json::json!(true));
                    }
                }
                cloned
            })
            .collect();
        self.store.save(&s, &clean_history)
    }
}

// ---------------------------------------------------------------------------
// Server state + router
// ---------------------------------------------------------------------------

/// Shared server state.
pub struct WebState {
    /// Session store (list/load/create/delete + turn persistence).
    pub store: Arc<SessionStore>,
    /// Turn runner (real agent in production, fake in tests).
    pub runner: Arc<dyn TurnRunner>,
    /// Provider slug/model for new sessions + `/v1/models`.
    pub provider_slug: String,
    /// Default model id for new sessions + `/v1/models`.
    pub model: String,
    /// Optional bearer token (`PRIMECORTEX_WEB_TOKEN`).
    pub token: Option<String>,
    /// Workspace cwd the agent tools run in.
    pub cwd: String,
    /// In-flight approval responders, per approval id.
    pub approvals: Arc<ApprovalHub>,
    /// Per-session turn locks (one turn per session at a time).
    locks: Mutex<HashMap<SessionId, Arc<Mutex<()>>>>,
    /// Delegation registry (task cards + background counter).
    pub delegations: Arc<DelegationHub>,
    /// Personal-assistant store (`assistants.json` in the data dir).
    pub assistants: Arc<AssistantStore>,
    /// Configured delegation depth cap (1..=8).
    pub delegation_depth: u8,
    /// Self provider for in-process delegation turns.
    pub provider: Option<Arc<dyn Provider>>,
    /// Tool registry for in-process delegation turns.
    pub tools: Option<Arc<ToolRegistry>>,
    /// Agent config for in-process delegation turns.
    pub agent_cfg: primecortex_core::AgentConfig,
    /// Sessions with a turn currently running (background counter).
    pub running_turns: Arc<Mutex<std::collections::HashSet<SessionId>>>,
    /// Detached live turn streams keyed by session id (close-window persistence & live re-attach).
    pub live_turns: Arc<Mutex<HashMap<SessionId, Arc<LiveTurnStream>>>>,
    /// Proactive agent inbox ("Dot"-style autonomous notifications).
    pub inbox: Arc<primecortex_orchestrate::InboxStore>,
    /// Multi-container Team Knowledge Base & Peer/Hub sync store.
    pub team_sync: Option<Arc<primecortex_vault::TeamSyncStore>>,
    /// Active OAuth 2.0 + PKCE login flows for native SaaS/Enterprise plugins.
    pub plugin_oauth: Arc<primecortex_tools::OAuthFlowStore>,
    /// Remote-control hub (paired devices, SSE subscribers, steer).
    pub remote: Arc<RemoteHub>,
    /// Pending one-time pairing code shown in the primary browser
    /// (single-use; replaced on each `POST /api/remote/pair/start`).
    pub pending_pairing_code: Arc<Mutex<Option<String>>>,
    /// Named multi-bot teams (`teams.json`).
    pub teams: Arc<TeamStore>,
    /// Event-driven routines & scheduled digests (`routines.json`).
    pub routines: Arc<RoutineStore>,
    /// Optional data directory for plugin discovery (`<data_dir>/plugins`).
    pub data_dir: Option<std::path::PathBuf>,
    /// Optional memory store for `/api/memory`.
    pub memory: Option<Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    /// Optional skills root directory (`<data_dir>/skills`) for `/api/skills`.
    pub skills_dir: Option<std::path::PathBuf>,
    /// Optional cron job registry (`schedule.json`) for `/api/schedules`.
    pub schedules: Option<Arc<primecortex_orchestrate::JobRegistry>>,
    /// Live recursive subagent manager (`/api/subagents`).
    pub subagents: Arc<primecortex_core::SubagentManager>,
    /// Google A2A JSON-RPC server (`/.well-known/agent.json`, `POST /a2a`).
    pub a2a: Arc<primecortex_a2a::A2aServer>,
    /// Pending OAuth PKCE sessions keyed by provider slug.
    pub pending_oauth: Arc<Mutex<HashMap<String, primecortex_provider::oauth::PkceSession>>>,
    /// Single-use short-lived tickets authorizing `/api/live/ws` upgrades.
    pub live_tickets: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// Opt-in proactive always-on agent store (default disabled = 0 solo cost).
    pub proactive: Arc<primecortex_orchestrate::ProactiveStore>,
    /// Opt-in Web Auth manager (HttpOnly session cookies, PBKDF2 password, OIDC/SSO, trusted proxy).
    pub auth: Arc<auth::AuthManager>,
}

impl WebState {
    /// Build state from parts (token resolved from env by caller).
    #[must_use]
    pub fn new(
        store: Arc<SessionStore>,
        runner: Arc<dyn TurnRunner>,
        provider_slug: impl Into<String>,
        model: impl Into<String>,
        token: Option<String>,
        cwd: impl Into<String>,
    ) -> Self {
        Self {
            store,
            runner,
            provider_slug: provider_slug.into(),
            model: model.into(),
            token,
            cwd: cwd.into(),
            approvals: Arc::new(ApprovalHub::default()),
            locks: Mutex::new(HashMap::new()),
            delegations: Arc::new(DelegationHub::new()),
            assistants: Arc::new(AssistantStore::in_memory()),
            delegation_depth: primecortex_orchestrate::DEFAULT_DELEGATION_DEPTH,
            provider: None,
            tools: None,
            agent_cfg: primecortex_core::AgentConfig::default(),
            running_turns: Arc::new(Mutex::new(std::collections::HashSet::new())),
            live_turns: Arc::new(Mutex::new(HashMap::new())),
            inbox: Arc::new(primecortex_orchestrate::InboxStore::in_memory()),
            team_sync: None,
            plugin_oauth: Arc::new(primecortex_tools::OAuthFlowStore::new()),
            remote: Arc::new(RemoteHub::new()),
            pending_pairing_code: Arc::new(Mutex::new(None)),
            teams: Arc::new(TeamStore::in_memory()),
            routines: Arc::new(RoutineStore::in_memory()),
            data_dir: None,
            memory: None,
            skills_dir: None,
            schedules: None,
            subagents: primecortex_core::SubagentManager::new(),
            a2a: Arc::new(primecortex_a2a::A2aServer::new()),
            pending_oauth: Arc::new(Mutex::new(HashMap::new())),
            live_tickets: Arc::new(Mutex::new(HashMap::new())),
            proactive: Arc::new(primecortex_orchestrate::ProactiveStore::in_memory()),
            auth: Arc::new(auth::AuthManager::disabled()),
        }
    }

    /// Attach an [`auth::AuthManager`] (e.g. `AuthManager::from_env()` in production).
    #[must_use]
    pub fn with_auth(mut self, auth: Arc<auth::AuthManager>) -> Self {
        self.auth = auth;
        self
    }

    /// Share the same [`primecortex_core::SubagentManager`] used by the turn runner.
    #[must_use]
    pub fn with_subagents_manager(
        mut self,
        subagents: Arc<primecortex_core::SubagentManager>,
    ) -> Self {
        self.subagents = subagents;
        self
    }

    /// Attach a persistent bot-team store.
    #[must_use]
    pub fn with_teams(mut self, teams: Arc<TeamStore>) -> Self {
        self.teams = teams;
        self
    }

    /// Attach a persistent routine/webhook store.
    #[must_use]
    pub fn with_routines(mut self, routines: Arc<RoutineStore>) -> Self {
        self.routines = routines;
        self
    }

    /// Attach the data directory (enables plugin discovery & persisted approval mode).
    #[must_use]
    pub fn with_data_dir(mut self, data_dir: std::path::PathBuf) -> Self {
        if let Ok(raw) = std::fs::read_to_string(data_dir.join("approval-mode.txt")) {
            let saved = ApprovalMode::from_str_lossy(&raw);
            self.approvals.set_mode(saved);
        }
        if let Ok(pstore) = primecortex_orchestrate::ProactiveStore::open(&data_dir) {
            self.proactive = Arc::new(pstore);
        }
        self.data_dir = Some(data_dir);
        self
    }

    /// Attach the memory store for `/api/memory`.
    #[must_use]
    pub fn with_memory(
        mut self,
        memory: Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>,
    ) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Attach the skills directory for `/api/skills`.
    #[must_use]
    pub fn with_skills_dir(mut self, skills_dir: std::path::PathBuf) -> Self {
        self.skills_dir = Some(skills_dir);
        self
    }

    /// Attach a persistent proactive inbox store for `/api/inbox`.
    #[must_use]
    pub fn with_inbox(mut self, inbox: Arc<primecortex_orchestrate::InboxStore>) -> Self {
        self.inbox = inbox;
        self
    }

    /// Attach a shared team knowledge sync store for `/api/team/*`.
    #[must_use]
    pub fn with_team_sync(mut self, team_sync: Arc<primecortex_vault::TeamSyncStore>) -> Self {
        self.team_sync = Some(team_sync);
        self
    }

    /// Attach the cron job registry for `/api/schedules`.
    #[must_use]
    pub fn with_schedules(mut self, schedules: Arc<primecortex_orchestrate::JobRegistry>) -> Self {
        self.schedules = Some(schedules);
        self
    }

    /// Attach the self runtime for in-process delegation (CLI wiring;
    /// tests use [`WebState::new`] + [`AgentTurnRunner`] directly).
    #[must_use]
    pub fn with_delegation_runtime(
        mut self,
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: primecortex_core::AgentConfig,
    ) -> Self {
        self.provider = Some(provider);
        self.tools = Some(tools);
        self.agent_cfg = cfg;
        self
    }

    /// Attach a persistent assistant store (data-dir backed).
    #[must_use]
    pub fn with_assistants(mut self, store: Arc<AssistantStore>) -> Self {
        self.assistants = store;
        self
    }

    /// Share a [`RemoteHub`] with the turn runner (CLI wiring:
    /// one hub serves observer fan-out + device routes).
    #[must_use]
    pub fn with_remote_hub(mut self, hub: Arc<RemoteHub>) -> Self {
        self.remote = hub;
        self
    }

    /// Set the delegation depth cap (clamped 1..=8).
    #[must_use]
    pub fn with_delegation_depth(mut self, depth: u8) -> Self {
        self.delegation_depth = primecortex_orchestrate::DelegationContext::clamp_depth(depth);
        self
    }

    /// Background-work snapshot for the UI counter: running
    /// delegations + sessions with a turn in flight.
    pub async fn background_counts(&self) -> (usize, usize) {
        let delegations = self.delegations.running_count().await;
        let turns = self.running_turns.lock().await.len();
        (delegations, turns)
    }

    async fn turn_lock(&self, id: SessionId) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().await;
        map.entry(id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

/// Token from `PRIMECORTEX_WEB_TOKEN` (empty = unset).
#[must_use]
pub fn web_token_from_env() -> Option<String> {
    std::env::var(WEB_TOKEN_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Bearer-token gate for `/api/*` and `/v1/*`. Open when no token is
/// configured (loopback containment is the documented posture);
/// constant-time-ish compare is unnecessary for a local token but
/// the check is exact-match on the full header value.
async fn token_gate(
    State(state): State<Arc<WebState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // A live paired-device credential also passes (second device
    // steers/streams without the global token; pairing itself is
    // token-gated when a token is set, loopback otherwise).
    if let Some(cred) = device_credential(req.headers())
        && state.remote.credential_valid(&cred).await
    {
        return next.run(req).await;
    }
    // Solo-First: when no auth method is configured, allow all requests.
    if !state.auth.is_auth_required(state.token.as_deref()) {
        return next.run(req).await;
    }
    // 1. Live WebSocket one-time ticket (minted from an already authenticated session)
    if live::consume_live_ticket(&state, req.uri()) {
        return next.run(req).await;
    }
    // 2. Bearer / X-PrimeCortex-Token / ?token= (if PRIMECORTEX_WEB_TOKEN is configured)
    if let Some(expected) = state.token.as_deref()
        && (token_matches(req.headers(), expected) || ws_query_token_matches(req.uri(), expected))
    {
        return next.run(req).await;
    }
    // 3. HttpOnly Session Cookie (`pc_session`) — critical for <img>/<video>/<audio>/SSE/WS
    if state
        .auth
        .user_from_cookie_header(req.headers())
        .await
        .is_some()
    {
        return next.run(req).await;
    }
    // 4. Optional Trusted-Reverse-Proxy SSO Header (only if explicitly configured + peer IP in CIDR)
    let peer_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    if state
        .auth
        .user_from_trusted_proxy(req.headers(), peer_ip)
        .is_some()
    {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({
            "error": "unauthorized: please sign in via /api/auth/login, OIDC SSO, or Bearer/X-PrimeCortex-Token"
        })),
    )
        .into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn token_matches(headers: &HeaderMap, expected: &str) -> bool {
    let bearer_ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.strip_prefix("Bearer ")
                .is_some_and(|t| constant_time_eq(t.trim().as_bytes(), expected.as_bytes()))
        });
    let header_ok = headers
        .get("x-primecortex-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| constant_time_eq(v.trim().as_bytes(), expected.as_bytes()));
    bearer_ok || header_ok
}

/// Browser WebSocket APIs cannot send custom Authorization headers, so allow
/// `?token=<token>` query param strictly on WebSocket upgrade routes.
fn ws_query_token_matches(uri: &axum::http::Uri, expected: &str) -> bool {
    (uri.path().starts_with("/api/terminal/ws/")
        || uri.path().starts_with("/api/browser/ws/")
        || uri.path() == "/api/live/ws")
        && uri.query().is_some_and(|q| {
            q.split('&').any(|pair| {
                pair.strip_prefix("token=")
                    .is_some_and(|t| constant_time_eq(t.trim().as_bytes(), expected.as_bytes()))
            })
        })
}

/// Prevent Cross-Site WebSocket Hijacking (CSWSH): whenever a browser sends an
/// `Origin` header on a WebSocket upgrade, its `host[:port]` authority MUST
/// match the request's `Host` header (fail-closed -> 403 Forbidden).
fn validate_ws_origin(headers: &HeaderMap) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        return Ok(());
    };
    let origin_str = origin_val.to_str().map_err(|_| {
        err_json(
            StatusCode::FORBIDDEN,
            "forbidden: invalid WebSocket Origin header",
        )
    })?;
    let host_str = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            err_json(
                StatusCode::FORBIDDEN,
                "forbidden: missing Host header for cross-origin check",
            )
        })?;
    let origin_authority = origin_str
        .strip_prefix("http://")
        .or_else(|| origin_str.strip_prefix("https://"))
        .and_then(|rest| rest.split('/').next())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            err_json(
                StatusCode::FORBIDDEN,
                "forbidden: untrusted WebSocket Origin",
            )
        })?;
    if !origin_authority.eq_ignore_ascii_case(host_str) {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "forbidden: WebSocket Origin does not match Host (CSWSH blocked)",
        ));
    }
    Ok(())
}

/// Build the full router (UI + API + OpenAI-compat).
pub fn router(state: Arc<WebState>) -> Router {
    let api = Router::new()
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/{id}",
            get(get_session)
                .patch(rename_session)
                .delete(delete_session),
        )
        .route("/api/sessions/{id}/fork", post(fork_session))
        .route("/api/sessions/{id}/compact", post(compact_session))
        .route("/api/sessions/{id}/chat", post(chat))
        .route("/api/sessions/{id}/stream", get(attach_session_stream))
        .route("/api/sessions/{id}/cancel", post(cancel_session_turn))
        .route("/api/sessions/{id}/approve", post(approve))
        .route("/api/subagents", get(list_subagents))
        .route("/api/subagents/{id}/steer", post(steer_subagent))
        .route(
            "/api/subagents/{id}/continue",
            post(continue_subagent_handler),
        )
        .route("/api/subagents/{id}/stop", post(stop_subagent_handler))
        .route("/api/agents", get(list_agents))
        .route("/api/mentions", get(list_mentions))
        .route(
            "/api/delegations",
            get(list_delegations).post(create_delegation),
        )
        .route(
            "/api/delegations/{id}",
            get(get_delegation).delete(cancel_delegation),
        )
        .route(
            "/api/assistants",
            get(list_assistants).post(upsert_assistant),
        )
        .route("/api/assistants/{name}", delete(delete_assistant))
        .route("/api/background", get(background_status))
        .route("/api/remote/pair/start", post(pair_start))
        .route("/api/remote/pair/complete", post(pair_complete))
        .route("/api/remote/devices", get(list_devices))
        .route("/api/remote/devices/{id}", delete(revoke_device))
        .route("/api/sessions/{id}/remote-stream", get(remote_stream))
        .route("/api/sessions/{id}/steer", post(steer_session))
        .route("/api/sessions/{id}/otel", get(export_session_otel))
        .route("/api/audit", get(list_audit))
        .route("/api/teams", get(list_teams).post(upsert_team))
        .route("/api/teams/{name}/run", post(run_team_handler))
        .route("/api/routines", get(list_routines).post(upsert_routine))
        .route("/api/plugins", get(list_plugins).post(manage_plugins))
        .route("/api/providers", get(list_providers))
        .route("/api/providers/sync", post(sync_models_dev_handler))
        .route(
            "/api/providers/{id}/discover",
            post(discover_provider_models_handler),
        )
        .route("/api/providers/oauth/start", post(oauth_start_handler))
        .route(
            "/api/providers/oauth/exchange",
            post(oauth_exchange_handler),
        )
        .route(
            "/api/providers/oauth/{id}",
            delete(oauth_disconnect_handler),
        )
        .route("/api/providers/connect", post(connect_provider))
        .route("/api/providers/custom", post(save_custom_provider))
        .route("/api/providers/use", post(use_provider))
        .route(
            "/api/providers/{id}/models",
            get(fetch_provider_models).post(update_provider_models_handler),
        )
        .route("/api/vault/notes", get(list_vault_notes_handler))
        .route("/api/vault/note", post(save_vault_note_handler))
        .route("/api/vault/edge", post(save_vault_edge_handler))
        .route("/api/vault/search", get(search_vault_handler))
        .route("/api/vault/remote", post(attach_vault_remote_handler))
        .route("/api/vault/sync", post(sync_vault_handler))
        .route(
            "/api/terminal/sessions",
            get(list_terminal_sessions_handler),
        )
        .route("/api/terminal/open", post(open_terminal_session_handler))
        .route("/api/terminal/write", post(write_terminal_session_handler))
        .route("/api/terminal/read", post(read_terminal_session_handler))
        .route(
            "/api/terminal/resize",
            post(resize_terminal_session_handler),
        )
        .route("/api/terminal/ws/{id}", get(ws_terminal_handler))
        .route("/api/terminal/{id}", delete(kill_terminal_session_handler))
        .route("/api/browser/sessions", get(list_browser_sessions_handler))
        .route("/api/browser/open", post(open_browser_session_handler))
        .route("/api/browser/navigate", post(navigate_browser_handler))
        .route("/api/browser/action", post(action_browser_handler))
        .route("/api/browser/frame/{id}", get(frame_browser_handler))
        .route("/api/browser/mouse", post(mouse_browser_handler))
        .route("/api/browser/key", post(key_browser_handler))
        .route("/api/browser/ws/{id}", get(ws_browser_handler))
        .route("/api/browser/tabs/{id}", get(list_browser_tabs_handler))
        .route("/api/browser/tab/new", post(new_browser_tab_handler))
        .route("/api/browser/tab/switch", post(switch_browser_tab_handler))
        .route("/api/browser/tab/close", post(close_browser_tab_handler))
        .route("/api/browser/{id}", delete(close_browser_session_handler))
        .route("/api/live/config", get(live::get_live_config_handler))
        .route("/api/live/ticket", post(live::issue_live_ticket_handler))
        .route("/api/live/ws", get(live::ws_live_handler))
        .route(
            "/api/media/artifacts/{session_id}/{filename}",
            get(media_api::get_media_artifact_handler),
        )
        .route("/api/media/tts", post(media_api::post_media_tts_handler))
        .route("/api/media/stt", post(media_api::post_media_stt_handler))
        .route(
            "/api/media/config",
            get(media_api::get_media_config_handler).post(media_api::set_media_config_handler),
        )
        .route("/api/proactive", get(proactive_api::get_proactive_handler))
        .route(
            "/api/proactive/config",
            post(proactive_api::set_proactive_config_handler),
        )
        .route(
            "/api/proactive/responsibilities",
            post(proactive_api::upsert_responsibility_handler),
        )
        .route(
            "/api/proactive/responsibilities/{id}",
            delete(proactive_api::delete_responsibility_handler),
        )
        .route(
            "/api/proactive/cards/{id}/action",
            post(proactive_api::card_action_handler),
        )
        .route(
            "/api/proactive/run-now",
            post(proactive_api::run_proactive_now_handler),
        )
        .route(
            "/api/settings",
            get(settings_api::get_settings_handler).post(settings_api::set_settings_handler),
        )
        .route(
            "/api/settings/reset",
            post(settings_api::reset_settings_handler),
        )
        .route(
            "/api/harness",
            get(get_harness_config_handler).post(set_harness_config_handler),
        )
        .route(
            "/api/approval-mode",
            get(get_approval_mode_handler).post(set_approval_mode_handler),
        )
        .route("/api/plugins/native", get(list_native_plugins_handler))
        .route(
            "/api/plugins/native/{id}",
            post(update_native_plugin_handler),
        )
        .route(
            "/api/plugins/native/{id}/test",
            post(test_native_plugin_handler),
        )
        .route(
            "/api/plugins/oauth/families",
            get(list_plugin_oauth_families_handler),
        )
        .route(
            "/api/plugins/oauth/app/{family}",
            post(save_plugin_oauth_app_handler),
        )
        .route(
            "/api/plugins/oauth/{id}/start",
            post(start_plugin_oauth_handler),
        )
        .route(
            "/api/inbox",
            get(list_inbox_handler).post(push_inbox_handler),
        )
        .route("/api/inbox/stream", get(inbox_stream_handler))
        .route("/api/inbox/read-all", post(read_all_inbox_handler))
        .route("/api/inbox/{id}/read", post(read_inbox_item_handler))
        .route("/api/inbox/{id}", delete(delete_inbox_item_handler))
        .route("/api/attachments", post(upload_attachment_handler))
        .route("/api/attachments/{id}", get(download_attachment_handler))
        .route("/api/team/status", get(team_status_handler))
        .route("/api/team/config", post(team_config_handler))
        .route(
            "/api/team/knowledge",
            get(team_knowledge_get_handler).post(team_knowledge_post_handler),
        )
        .route("/api/team/sync", post(team_sync_now_handler))
        .route("/api/team/search", get(team_search_handler))
        .route(
            "/api/plugins/native/github/device/start",
            post(github_device_start_handler),
        )
        .route(
            "/api/plugins/native/github/device/poll",
            post(github_device_poll_handler),
        )
        .route(
            "/api/canvas",
            get(list_canvas_handler).post(upsert_canvas_handler),
        )
        .route("/api/mcp", get(list_mcp_handler))
        .route("/api/mcp/install", post(install_mcp_preset_handler))
        .route("/api/mcp/add", post(add_custom_mcp_handler))
        .route("/api/mcp/{name}", delete(remove_mcp_handler))
        .route(
            "/api/github",
            get(get_github_status).delete(disconnect_github_handler),
        )
        .route("/api/github/connect", post(connect_github_handler))
        .route("/api/workspace/files", get(workspace_files_handler))
        .route("/api/workspace/file", get(read_workspace_file))
        .route("/api/workspace/diff", get(workspace_diff_handler))
        .route("/api/memory", get(list_memory).post(add_memory))
        .route("/api/memory/graph", get(get_memory_graph))
        .route("/api/memory/link", post(link_memory_nodes))
        .route("/api/memory/{id}", delete(delete_memory))
        .route("/api/skills", get(list_skills).post(save_skill))
        .route(
            "/api/skills/catalog",
            get(list_skills_catalog).post(install_skill_template),
        )
        .route("/api/skills/{name}", get(get_skill))
        .route("/api/schedules", get(list_schedules).post(create_schedule))
        .route("/api/schedules/{id}/toggle", post(toggle_schedule))
        .route("/api/schedules/{id}", delete(delete_schedule))
        .route("/api/rules", get(get_rules).post(save_rules))
        .route("/v1/models", get(openai_models))
        .route("/v1/chat/completions", post(openai_chat_completions))
        .route("/a2a", post(a2a_rpc_handler))
        .layer(middleware::from_fn_with_state(state.clone(), token_gate));
    Router::new()
        .route("/health", get(health))
        .route("/", get(index))
        .route("/favicon.svg", get(favicon_handler))
        .route("/favicon.ico", get(favicon_handler))
        .route(
            "/api/plugins/oauth/callback",
            get(plugin_oauth_callback_handler),
        )
        .route("/.well-known/agent.json", get(a2a_agent_card))
        .route("/api/webhooks/{id}", post(trigger_webhook))
        .route("/api/auth/me", get(auth::auth_me_handler))
        .route("/api/auth/login", post(auth::auth_login_handler))
        .route("/api/auth/logout", post(auth::auth_logout_handler))
        .route("/api/auth/oidc/start", get(auth::auth_oidc_start_handler))
        .route(
            "/api/auth/oidc/callback",
            get(auth::auth_oidc_callback_handler),
        )
        .merge(api)
        .with_state(state)
}

/// Bind + serve until the process is killed (production path).
pub async fn serve(state: Arc<WebState>, addr: SocketAddr) -> Result<(), String> {
    // Background auto-sync loop for multi-container Team Knowledge Base (pulls teammate
    // changes every 30s and pushes proactive Inbox notifications on new remote updates).
    if let Some(ts) = state.team_sync.clone() {
        let inbox_bg = Arc::clone(&state.inbox);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.tick().await;
            loop {
                interval.tick().await;
                let st = ts.status();
                if !st.auto_sync || (st.hub_url.is_none() && st.peers.is_empty()) {
                    continue;
                }
                let before_ts = st.last_sync_unix;
                let report = ts.sync_with_peers().await;
                if report.pulled > 0 {
                    let fresh = ts.list_since(before_ts, 5);
                    for item in fresh {
                        if item.node_id != st.node_id {
                            let _ = inbox_bg.push(
                                format!("[Team · {}] {}", item.author, item.title),
                                item.body.chars().take(240).collect::<String>(),
                                "info",
                                "team",
                                Some(format!("Zeige Team-Update '{}'", item.title)),
                                None,
                            );
                        }
                    }
                }
            }
        });
    }

    // Background auto-refresh of models.dev catalog if missing or older than 24h
    // so new models appear automatically without blocking startup.
    if std::env::var("PRIMECORTEX_OFFLINE").as_deref() != Ok("1")
        && let Some(dir) = state.data_dir.clone()
    {
        let cached = primecortex_provider::models_dev::ModelsDevCatalog::load_cached(&dir);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let synced = u64::try_from(cached.synced_at_unix).unwrap_or(0);
        if synced == 0 || now.saturating_sub(synced) > 86_400 {
            tokio::spawn(async move {
                let url = std::env::var("PRIMECORTEX_MODELS_DEV_URL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        primecortex_provider::models_dev::MODELS_DEV_API_URL.to_owned()
                    });
                let _ =
                    primecortex_provider::models_dev::ModelsDevCatalog::sync_from_url(&url, &dir)
                        .await;
            });
        }
    }
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    .map_err(|e| format!("serve: {e}"))
}

// ---------------------------------------------------------------------------
// Handlers: health / index / sessions
// ---------------------------------------------------------------------------

async fn health(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "provider": state.provider_slug,
        "model": state.model,
        "token_required": state.token.is_some(),
        "auth": if state.token.is_some() { "token (Bearer or X-PrimeCortex-Token)" } else { "none (loopback only — set PRIMECORTEX_WEB_TOKEN)" },
    }))
}

async fn index() -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
        .into_response()
}

fn session_json(s: &Session) -> serde_json::Value {
    serde_json::json!({
        "id": s.id.to_string(),
        "title": s.title,
        "state": serde_json::to_value(s.state).unwrap_or(serde_json::Value::Null),
        "provider": s.provider,
        "model": s.model,
        "cwd": s.cwd,
        "created_at": s.created_at,
        "updated_at": s.updated_at,
    })
}

async fn list_sessions(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let sessions = state
        .store
        .list()
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let running = state.running_turns.lock().await;
    let items: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            let mut v = session_json(s);
            v["running"] = serde_json::json!(running.contains(&s.id));
            v
        })
        .collect();
    Ok(Json(serde_json::json!({
        "sessions": items,
    })))
}

async fn create_session(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let session = Session::new_draft(
        state.provider_slug.clone(),
        state.model.clone(),
        state.cwd.clone(),
    );
    state
        .store
        .save(&session, &[])
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({"session": session_json(&session)})))
}

fn parse_id(text: &str) -> Result<SessionId, (StatusCode, Json<serde_json::Value>)> {
    text.parse::<SessionId>()
        .map_err(|_| err_json(StatusCode::BAD_REQUEST, "invalid session id"))
}

async fn get_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    let (session, messages) = state.store.load(id).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "session": session_json(&session),
        "messages": messages,
    })))
}

#[derive(Deserialize)]
struct RenameSessionBody {
    title: String,
}

async fn rename_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<RenameSessionBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    let trimmed = truncate_title(&body.title, 80);
    if trimmed.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "title must not be empty"));
    }
    let (mut session, messages) = state.store.load(id).map_err(|e| store_err(&e))?;
    session.title = Some(trimmed);
    session.updated_at = chrono::Utc::now().timestamp();
    state
        .store
        .save(&session, &messages)
        .map_err(|e| store_err(&e))?;
    Ok(Json(
        serde_json::json!({ "session": session_json(&session) }),
    ))
}

async fn delete_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    state.store.delete(id).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"deleted": id.to_string()})))
}

async fn fork_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    let (forked, _) = state.store.fork(id, None).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"session": session_json(&forked)})))
}

async fn compact_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    let (session, history) = state.store.load(id).map_err(|e| store_err(&e))?;
    let before_messages = history.len();
    let before_tokens: usize = history
        .iter()
        .map(primecortex_core::estimate_message_tokens)
        .sum();
    let compacted = primecortex_core::compact(history, 8);
    let after_messages = compacted.len();
    let after_tokens: usize = compacted
        .iter()
        .map(primecortex_core::estimate_message_tokens)
        .sum();
    state
        .store
        .save(&session, &compacted)
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "session_id": id.to_string(),
        "before_messages": before_messages,
        "after_messages": after_messages,
        "saved_tokens": before_tokens.saturating_sub(after_tokens),
    })))
}

async fn list_subagents(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let items = state.subagents.list();
    Json(serde_json::json!({
        "count": items.len(),
        "active": state.subagents.active_count(),
        "max_depth": primecortex_core::DEFAULT_SUBAGENT_MAX_DEPTH,
        "subagents": items,
    }))
}

#[derive(Deserialize)]
struct SubagentMsgBody {
    message: String,
}

async fn steer_subagent(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<SubagentMsgBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.subagents.steer(&id, &body.message) {
        Ok(snap) => Ok(Json(serde_json::json!({"steered": true, "subagent": snap}))),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e)),
    }
}

async fn continue_subagent_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<SubagentMsgBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.subagents.continue_subagent(&id, &body.message) {
        Ok(sid) => Ok(Json(serde_json::json!({
            "continued": true,
            "subagent": state.subagents.get(&sid),
        }))),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e)),
    }
}

async fn stop_subagent_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.subagents.stop(&id) {
        Ok(snap) => Ok(Json(serde_json::json!({"stopped": true, "subagent": snap}))),
        Err(e) => Err(err_json(StatusCode::NOT_FOUND, &e)),
    }
}

fn web_data_dir(state: &WebState) -> std::path::PathBuf {
    state
        .data_dir
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(&state.cwd))
}

async fn list_mcp_handler(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    let servers = crate::integrations::list_mcp_summaries(&dir).unwrap_or_default();
    let github = crate::integrations::github_status(&dir);
    Json(serde_json::json!({
        "servers": servers,
        "presets": crate::integrations::MCP_PRESETS,
        "github": github,
    }))
}

#[derive(Deserialize)]
struct InstallMcpBody {
    preset: String,
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    direct: bool,
}

async fn install_mcp_preset_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<InstallMcpBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let srv = crate::integrations::install_mcp_preset(
        &dir,
        &body.preset,
        body.token.as_deref(),
        if body.direct { Some(false) } else { None },
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "installed": srv.name,
        "transport": srv.transport.as_str(),
        "exposure": srv.exposure.as_str(),
    })))
}

#[derive(Deserialize)]
struct AddCustomMcpBody {
    name: String,
    target: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    auth_header: Option<String>,
    #[serde(default)]
    deferred: bool,
}

async fn add_custom_mcp_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<AddCustomMcpBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let srv = crate::integrations::add_custom_mcp(
        &dir,
        &body.name,
        &body.target,
        body.args,
        body.auth_header,
        body.deferred,
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "added": srv.name,
        "transport": srv.transport.as_str(),
        "exposure": srv.exposure.as_str(),
    })))
}

async fn remove_mcp_handler(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let removed = crate::integrations::remove_mcp_server(&dir, &name)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({"removed": removed, "name": name})))
}

async fn get_github_status(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    Json(serde_json::json!(crate::integrations::github_status(&dir)))
}

#[derive(Deserialize)]
struct ConnectGitHubBody {
    #[serde(default)]
    token: String,
    #[serde(default)]
    direct: bool,
}

async fn connect_github_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ConnectGitHubBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let tok = if body.token.trim().is_empty() {
        crate::integrations::detect_ambient_github_token()
            .map(|(t, _)| t)
            .ok_or_else(|| {
                err_json(
                    StatusCode::BAD_REQUEST,
                    "paste a GitHub PAT or log in with `gh auth login`",
                )
            })?
    } else {
        body.token
    };
    let status = crate::integrations::connect_github(&dir, &tok, body.direct)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!(status)))
}

async fn disconnect_github_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    crate::integrations::disconnect_github(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({"disconnected": true})))
}

async fn cancel_session_turn(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    let cancelled = state.remote.cancel_turn(id).await;
    Ok(Json(
        serde_json::json!({"cancelled": cancelled, "session_id": id.to_string()}),
    ))
}

fn store_err(e: &PrimeCortexError) -> (StatusCode, Json<serde_json::Value>) {
    let code = match e {
        PrimeCortexError::NotFound(_) => StatusCode::NOT_FOUND,
        // Honest "target not available here" (uninstalled agent,
        // no backend): semantically 422, never a bare 500.
        PrimeCortexError::Unsupported(_) => StatusCode::UNPROCESSABLE_ENTITY,
        PrimeCortexError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    err_json(code, &e.to_string())
}

fn err_json(code: StatusCode, message: &str) -> (StatusCode, Json<serde_json::Value>) {
    (code, Json(serde_json::json!({"error": message})))
}

// ---------------------------------------------------------------------------
// Remote control (local variant): pairing, device list, live SSE
// transcript subscription, steer messages (wave 6.6)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct PairStartBody {
    #[serde(default)]
    label: Option<String>,
}

#[derive(Deserialize)]
struct PairCompleteBody {
    code: String,
    #[serde(default)]
    label: Option<String>,
}

/// `POST /api/remote/pair/start` — the primary browser asks for a
/// one-time pairing code to show (and the second device will enter
/// it). Single pending code at a time; starting again replaces it.
async fn pair_start(
    State(state): State<Arc<WebState>>,
    Json(body): Json<PairStartBody>,
) -> Json<serde_json::Value> {
    let _ = &body.label;
    let code = RemoteHub::new_pairing_code();
    *state.pending_pairing_code.lock().await = Some(code.clone());
    Json(serde_json::json!({
        "pairing_code": code,
        "label": body.label,
        "hint": "enter this code on the second device (POST /api/remote/pair/complete)",
    }))
}

/// `POST /api/remote/pair/complete` — second device exchanges the
/// one-time code for a long-lived device credential (shown once).
/// Wrong/expired codes are refused; the code is single-use.
async fn pair_complete(
    State(state): State<Arc<WebState>>,
    Json(body): Json<PairCompleteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let mut pending = state.pending_pairing_code.lock().await;
    let Some(expected) = pending.as_deref() else {
        return Err(err_json(
            StatusCode::GONE,
            "no pairing in progress (start one in the primary browser first)",
        ));
    };
    if body.code.trim() != expected {
        return Err(err_json(StatusCode::UNAUTHORIZED, "invalid pairing code"));
    }
    *pending = None;
    drop(pending);
    let device = state
        .remote
        .pair(&body.code, body.label.clone())
        .await
        .ok_or_else(|| err_json(StatusCode::INTERNAL_SERVER_ERROR, "pairing failed"))?;
    Ok(Json(serde_json::json!({
        "device_id": device.id,
        "label": device.label,
        "credential": device.credential,
        "paired_at": device.paired_at,
        "note": "store this credential on the device; it is shown only here and can be revoked in the device list",
    })))
}

/// `GET /api/remote/devices` — paired devices (credentials hidden).
async fn list_devices(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "devices": state.remote.list().await,
    }))
}

/// `DELETE /api/remote/devices/{id}` — revoke a paired device.
async fn revoke_device(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if state.remote.revoke(&id).await {
        Ok(Json(serde_json::json!({"revoked": id})))
    } else {
        Err(err_json(StatusCode::NOT_FOUND, "unknown device id"))
    }
}

/// Device credential from `X-PrimeCortex-Device` (or Bearer fallback
/// when the global token is unset — the gate already ran).
fn device_credential(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-primecortex-device")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_owned())
}

/// `GET /api/sessions/{id}/remote-stream` — live transcript SSE for
/// a second device/tab: replays the stored history first, then
/// streams live turn events (text, tools, approvals, steers,
/// delegations) as they happen. Token-gated like the rest of /api;
/// a paired-device credential is accepted additionally.
async fn remote_stream(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    AxPath(id_text): AxPath<String>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    let (session, messages) = state.store.load(id).map_err(|e| store_err(&e))?;
    // Authorization: global token gate already passed (when set).
    // A device credential, when presented, must be live.
    if let Some(cred) = device_credential(&headers)
        && !state.remote.credential_valid(&cred).await
        && state.token.is_none()
    {
        return Err(err_json(
            StatusCode::UNAUTHORIZED,
            "invalid or revoked device credential",
        ));
    }
    let (tx, rx) = mpsc::channel::<TurnUiEvent>(128);
    state.remote.subscribe(id, tx.clone()).await;
    // Replay stored history as text_delta/tool frames first.
    for m in &messages {
        for part in &m.content {
            let ev = match part {
                ContentPart::Text { text } => Some(TurnUiEvent::TextDelta(text.clone())),
                ContentPart::ToolCall {
                    name, arguments, ..
                } => Some(TurnUiEvent::ToolStarted {
                    tool: name.clone(),
                    arguments: arguments.clone(),
                }),
                ContentPart::ToolResult { name, is_error, .. } => Some(TurnUiEvent::ToolFinished {
                    tool: name.clone(),
                    is_error: *is_error,
                }),
                ContentPart::Thinking { text } => {
                    Some(TurnUiEvent::TextDelta(format!("(thinking) {text}")))
                }
                ContentPart::Media {
                    mime_type,
                    filename,
                    ..
                } => Some(TurnUiEvent::TextDelta(format!(
                    "[attachment: {} ({mime_type})]",
                    filename.as_deref().unwrap_or("file")
                ))),
                ContentPart::ThoughtSignature { .. } => None,
            };
            if let Some(ev) = ev {
                let _ = tx.try_send(ev);
            }
        }
    }
    let _ = &session;
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        let event = rx.recv().await?;
        Some((Ok::<_, std::convert::Infallible>(sse_frame(&event)), rx))
    });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

#[derive(Deserialize)]
struct SteerBody {
    text: String,
    #[serde(default)]
    from: Option<String>,
}

/// `POST /api/sessions/{id}/steer` — a paired device (or the primary
/// tab) steers the running session: queued for the next step
/// boundary and broadcast live to all transcript subscribers.
async fn steer_session(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    AxPath(id_text): AxPath<String>,
    Json(body): Json<SteerBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    // Session must exist (honest 404, no phantom steer inbox growth
    // beyond a bounded map entry for real sessions).
    let _ = state.store.load(id).map_err(|e| store_err(&e))?;
    if body.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "steer text must not be empty",
        ));
    }
    let from = body
        .from
        .clone()
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| {
            if device_credential(&headers).is_some() {
                "paired device".to_owned()
            } else {
                "browser".to_owned()
            }
        });
    if let Some(cred) = device_credential(&headers)
        && !state.remote.credential_valid(&cred).await
        && state.token.is_none()
    {
        return Err(err_json(
            StatusCode::UNAUTHORIZED,
            "invalid or revoked device credential",
        ));
    }
    let injected_live = state.remote.push_live_steer(id, &body.text).await;
    if !injected_live {
        let msg = SteerMessage {
            from: from.clone(),
            text: body.text.clone(),
            at: chrono::Utc::now().timestamp(),
        };
        state.remote.queue_steer(id, msg).await;
    }
    state
        .remote
        .broadcast(
            id,
            TurnUiEvent::RemoteSteer {
                from,
                text: body.text,
            },
        )
        .await;
    Ok(Json(serde_json::json!({
        "queued": true,
        "live": injected_live,
        "session_id": id.to_string(),
    })))
}

// ---------------------------------------------------------------------------
// Mentions, agents, delegations, assistants, background counter
// (Codeg-parity wave 6.5: non-blocking handoffs as task cards)
// ---------------------------------------------------------------------------

/// One parsed `@`-mention target in a chat text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mention {
    /// `@agent:<id>` — delegate to a catalog agent.
    Agent(String),
    /// `@assistant:<name>` — delegate via a Personal Assistant.
    Assistant(String),
    /// `@file:<path>` — plain reference, stays in the lead's text.
    File(String),
    /// `@session:<uuid>` — plain reference to another session.
    Session(String),
}

/// Parse `@agent:` / `@assistant:` / `@file:` / `@session:` mentions.
/// `@file:`/`@session:` are references (kept in the lead prompt);
/// `@agent:`/`@assistant:` are delegation handoffs (see [`chat`]).
/// Pure + unit-tested; never fabricates a target.
#[must_use]
pub fn parse_mentions(text: &str) -> Vec<Mention> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let Some(rest) = token.strip_prefix('@') else {
            continue;
        };
        let Some((kind, value)) = rest.split_once(':') else {
            continue;
        };
        let value = value.trim_matches(|c: char| {
            !c.is_alphanumeric() && c != '_' && c != '-' && c != '.' && c != '/'
        });
        if value.is_empty() {
            continue;
        }
        match kind {
            "agent" => out.push(Mention::Agent(value.to_owned())),
            "assistant" => out.push(Mention::Assistant(value.to_owned())),
            "file" => out.push(Mention::File(value.to_owned())),
            "session" => out.push(Mention::Session(value.to_owned())),
            _ => {}
        }
    }
    out
}

/// `GET /api/agents` — probed catalog (installed + found path).
async fn list_agents() -> Json<serde_json::Value> {
    let catalog = probe_catalog();
    Json(serde_json::json!({
        "agents": catalog.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
    }))
}

/// `GET /api/mentions` — the 5 Codeg mention tabs as data (Agents,
/// Assistants, Files, Sessions, Commits). Files come from the
/// workspace top-level listing (cwd-confined by construction: only
/// names under the server cwd, `.git` skipped); Commits from
/// `git log` when the cwd is a git worktree (honest empty otherwise).
async fn list_mentions(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let agents = probe_catalog();
    let assistants = state.assistants.list();
    let sessions = state.store.list().unwrap_or_default();
    let files = list_workspace_files(&state.cwd);
    let commits = list_recent_commits(&state.cwd);
    let skills: Vec<String> = state
        .skills_dir
        .as_deref()
        .filter(|d| d.is_dir())
        .and_then(|d| primecortex_skills::SkillRegistry::load_dir(d).ok())
        .map(|r| r.names())
        .unwrap_or_default();
    Json(serde_json::json!({
        "tabs": {
            "agents": agents.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
            "assistants": assistants.iter().map(|a| a.to_json()).collect::<Vec<_>>(),
            "files": files,
            "skills": skills,
            "sessions": sessions.iter().map(|s| serde_json::json!({
                "id": s.id.to_string(),
                "title": s.title,
                "provider": s.provider,
                "model": s.model,
            })).collect::<Vec<_>>(),
            "commits": commits,
        },
    }))
}

/// Top-level workspace file names (references for `@file:` mentions).
fn list_workspace_files(cwd: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(cwd) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".git" { None } else { Some(name) }
        })
        .collect();
    names.sort();
    names.truncate(200);
    names
}

/// Recent commit subjects via `git log` (argv-only, read-only).
/// Empty when `git` or the worktree is absent — never faked.
fn list_recent_commits(cwd: &str) -> Vec<serde_json::Value> {
    let output = std::process::Command::new("git")
        .args(["-C", cwd, "log", "--oneline", "-20"])
        .stdin(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (sha, subject) = line.split_once(' ')?;
            Some(serde_json::json!({"sha": sha, "subject": subject}))
        })
        .collect()
}

/// `GET /api/delegations` — all task cards, newest first.
async fn list_delegations(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let all = state.delegations.list().await;
    Json(serde_json::json!({
        "delegations": all.iter().map(|d| d.to_json()).collect::<Vec<_>>(),
    }))
}

/// `GET /api/delegations/{id}` — one task card (poll target).
async fn get_delegation(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.delegations.get(&id).await {
        Some(d) => Ok(Json(d.to_json())),
        None => Err(err_json(StatusCode::NOT_FOUND, "unknown delegation id")),
    }
}

/// `DELETE /api/delegations/{id}` — cancel a running task card.
async fn cancel_delegation(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if state.delegations.cancel(&id).await {
        Ok(Json(serde_json::json!({"cancelled": true, "id": id})))
    } else {
        Err(err_json(
            StatusCode::NOT_FOUND,
            "unknown or already-finished delegation id",
        ))
    }
}

#[derive(Deserialize)]
struct DelegationBody {
    session_id: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    assistant: Option<String>,
    task: String,
    #[serde(default)]
    depth: Option<u8>,
}

/// `POST /api/delegations` — non-blocking handoff. Returns the
/// running task card immediately (the worker runs spawned); the UI
/// polls `GET /api/delegations/{id}` or follows `delegation_updated`
/// SSE frames. Unknown/uninstalled agents are refused honestly.
async fn create_delegation(
    State(state): State<Arc<WebState>>,
    Json(body): Json<DelegationBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if body.task.trim().is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "task must not be empty"));
    }
    let (agent_id, assistant) =
        if let Some(name) = body.assistant.as_deref().filter(|n| !n.trim().is_empty()) {
            match state.assistants.get(name) {
                Some(a) => (a.agent_id.clone(), Some(a)),
                None => {
                    return Err(err_json(
                        StatusCode::NOT_FOUND,
                        &format!("unknown assistant {name:?} (see GET /api/assistants)"),
                    ));
                }
            }
        } else if let Some(agent) = body.agent.as_deref().filter(|a| !a.trim().is_empty()) {
            (agent.to_owned(), None)
        } else {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "delegation requires `agent` or `assistant`",
            ));
        };
    let depth = body.depth.unwrap_or(state.delegation_depth);
    let delegation = delegation_context(&state, assistant)
        .await
        .map_err(|e| store_err(&e))?;
    let created = primecortex_orchestrate::handoff(
        &delegation,
        &body.session_id,
        &agent_id,
        &body.task,
        depth,
    )
    .await
    .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"delegation": created.to_json()})))
}

/// Build the orchestrate delegation context from web state.
async fn delegation_context(
    state: &Arc<WebState>,
    assistant: Option<PersonalAssistant>,
) -> Result<primecortex_orchestrate::DelegationContext, PrimeCortexError> {
    let (Some(provider), Some(tools)) = (&state.provider, &state.tools) else {
        return Err(PrimeCortexError::Unsupported(
            "delegation runtime is not wired on this server (no provider/tools attached)"
                .to_owned(),
        ));
    };
    Ok(primecortex_orchestrate::DelegationContext {
        hub: state.delegations.clone(),
        catalog: probe_catalog(),
        provider: provider.clone(),
        tools: tools.clone(),
        cfg: state.agent_cfg.clone(),
        cwd: state.cwd.clone(),
        max_depth: state.delegation_depth,
        assistant,
    })
}

/// `GET /api/assistants` — Personal Assistants.
async fn list_assistants(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "assistants": state.assistants.list().iter().map(|a| a.to_json()).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
struct AssistantBody {
    name: String,
    agent_id: String,
    #[serde(default)]
    options: Option<HashMap<String, String>>,
    #[serde(default)]
    standing_instructions: Option<String>,
}

/// `POST /api/assistants` — create/replace a Personal Assistant.
async fn upsert_assistant(
    State(state): State<Arc<WebState>>,
    Json(body): Json<AssistantBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let assistant = PersonalAssistant {
        name: body.name,
        agent_id: body.agent_id,
        options: body.options.unwrap_or_default(),
        standing_instructions: body.standing_instructions.unwrap_or_default(),
    };
    state
        .assistants
        .upsert(assistant.clone())
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"assistant": assistant.to_json()})))
}

/// `DELETE /api/assistants/{name}` — remove one assistant.
async fn delete_assistant(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.assistants.delete(&name).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"deleted": name})))
}

/// `GET /api/background` — live background-work counter for the UI.
async fn background_status(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let (delegations, turns) = state.background_counts().await;
    Json(serde_json::json!({
        "running_delegations": delegations,
        "running_turns": turns,
        "total": delegations + turns,
    }))
}

// ---------------------------------------------------------------------------
// Chat (SSE) + approval answer
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ChatBody {
    #[serde(default)]
    text: String,
    #[serde(default)]
    attachments: Vec<WebAttachmentInput>,
    #[serde(default)]
    approval_mode: Option<String>,
}

#[derive(Deserialize)]
struct UploadAttachmentBody {
    filename: String,
    #[serde(default)]
    mime_type: String,
    data_base64: String,
}

#[derive(serde::Serialize, Deserialize)]
struct StoredAttachmentMeta {
    id: String,
    filename: String,
    mime_type: String,
    size_bytes: usize,
}

fn is_valid_attachment_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn decode_std_base64(input: &str) -> Result<Vec<u8>, String> {
    let trimmed = input
        .split_once(";base64,")
        .map_or(input, |(_, rhs)| rhs)
        .trim();
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in trimmed.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("invalid base64 payload".into()),
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn load_uploaded_attachment_bytes(data_dir: &std::path::Path, id: &str) -> Option<Vec<u8>> {
    if !is_valid_attachment_id(id) {
        return None;
    }
    std::fs::read(data_dir.join("uploads").join(format!("{id}.bin"))).ok()
}

async fn upload_attachment_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<UploadAttachmentBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    const MAX_UPLOAD_BYTES: usize = 30 * 1024 * 1024;
    let dir = state
        .data_dir
        .as_ref()
        .ok_or_else(|| err_json(StatusCode::SERVICE_UNAVAILABLE, "data_dir not configured"))?;
    let bytes =
        decode_std_base64(&body.data_base64).map_err(|e| err_json(StatusCode::BAD_REQUEST, &e))?;
    if bytes.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "empty attachment"));
    }
    if bytes.len() > MAX_UPLOAD_BYTES {
        return Err(err_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            "attachment exceeds 30 MiB upload limit",
        ));
    }
    let clean_name = body
        .filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("attachment")
        .trim()
        .to_owned();
    let filename = if clean_name.is_empty() {
        "attachment".to_owned()
    } else {
        clean_name
    };
    let mime_type = primecortex_tools::canonical_mime(&filename, &body.mime_type);
    let id = format!("att_{}", uuid::Uuid::new_v4().simple());
    let uploads_dir = dir.join("uploads");
    std::fs::create_dir_all(&uploads_dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    std::fs::write(uploads_dir.join(format!("{id}.bin")), &bytes)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let meta = StoredAttachmentMeta {
        id: id.clone(),
        filename: filename.clone(),
        mime_type: mime_type.clone(),
        size_bytes: bytes.len(),
    };
    let meta_json = serde_json::to_string(&meta).unwrap_or_default();
    let _ = std::fs::write(uploads_dir.join(format!("{id}.json")), meta_json);
    let preview_kind = if mime_type.starts_with("image/") {
        "image"
    } else if mime_type == "application/pdf" {
        "pdf"
    } else if mime_type.starts_with("audio/") {
        "audio"
    } else if mime_type.starts_with("video/") {
        "video"
    } else {
        "document"
    };
    Ok(Json(serde_json::json!({
        "id": id,
        "filename": filename,
        "mime_type": mime_type,
        "size_bytes": bytes.len(),
        "preview_kind": preview_kind,
        "download_url": format!("/api/attachments/{id}"),
    })))
}

async fn download_attachment_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    if !is_valid_attachment_id(&id) {
        return Err(err_json(StatusCode::BAD_REQUEST, "invalid attachment id"));
    }
    let dir = state
        .data_dir
        .as_ref()
        .ok_or_else(|| err_json(StatusCode::SERVICE_UNAVAILABLE, "data_dir not configured"))?;
    let uploads_dir = dir.join("uploads");
    let bytes = std::fs::read(uploads_dir.join(format!("{id}.bin")))
        .map_err(|_| err_json(StatusCode::NOT_FOUND, "attachment not found"))?;
    let meta: StoredAttachmentMeta =
        std::fs::read_to_string(uploads_dir.join(format!("{id}.json")))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(StoredAttachmentMeta {
                id: id.clone(),
                filename: format!("{id}.bin"),
                mime_type: "application/octet-stream".into(),
                size_bytes: bytes.len(),
            });
    let safe_disp_name: String = meta
        .filename
        .chars()
        .filter(|c| *c != '"' && *c != '\r' && *c != '\n')
        .collect();
    let disposition = if meta.mime_type.starts_with("image/") || meta.mime_type == "application/pdf"
    {
        format!("inline; filename=\"{safe_disp_name}\"")
    } else {
        format!("attachment; filename=\"{safe_disp_name}\"")
    };
    let resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, meta.mime_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .body(axum::body::Body::from(bytes))
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(resp)
}

#[derive(Deserialize)]
struct ApproveBody {
    approval_id: String,
    approved: bool,
}

async fn approve(
    State(state): State<Arc<WebState>>,
    AxPath(_id): AxPath<String>,
    Json(body): Json<ApproveBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let answered = state.approvals.answer(&body.approval_id, body.approved);
    if answered {
        Ok(Json(serde_json::json!({"answered": true})))
    } else {
        Err(err_json(
            StatusCode::NOT_FOUND,
            "unknown or already-answered approval_id",
        ))
    }
}

/// SSE frame for one UI event: `event: <kind>\ndata: <json>\n\n`.
fn sse_frame(event: &TurnUiEvent) -> String {
    let (name, payload) = match event {
        TurnUiEvent::TextDelta(t) => ("text_delta", serde_json::json!({"text": t})),
        TurnUiEvent::ThinkingDelta(t) => ("thinking_delta", serde_json::json!({"text": t})),
        TurnUiEvent::ToolStarted { tool, arguments } => (
            "tool_started",
            serde_json::json!({"tool": tool, "arguments": arguments}),
        ),
        TurnUiEvent::ToolFinished { tool, is_error } => (
            "tool_finished",
            serde_json::json!({"tool": tool, "is_error": is_error}),
        ),
        TurnUiEvent::ToolResult {
            tool,
            is_error,
            preview,
        } => (
            "tool_result",
            serde_json::json!({"tool": tool, "is_error": is_error, "preview": preview}),
        ),
        TurnUiEvent::ApprovalRequested {
            approval_id,
            tool,
            arguments,
        } => (
            "approval_requested",
            serde_json::json!({
                "approval_id": approval_id,
                "tool": tool,
                "arguments": arguments,
            }),
        ),
        TurnUiEvent::Done {
            text,
            tools_run,
            steps,
            finished_cleanly,
            stop_reason,
            cancelled,
            prompt_tokens,
            completion_tokens,
        } => (
            "done",
            serde_json::json!({
                "text": text,
                "tools_run": tools_run,
                "steps": steps,
                "finished_cleanly": finished_cleanly,
                "stop_reason": stop_reason,
                "cancelled": cancelled,
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                },
            }),
        ),
        TurnUiEvent::Error { message } => ("error", serde_json::json!({"error": message})),
        TurnUiEvent::SelfRefineFeedback {
            round,
            feedback,
            continue_,
        } => (
            "self_refine_feedback",
            serde_json::json!({
                "round": round,
                "feedback": feedback,
                "continue": continue_,
            }),
        ),
        TurnUiEvent::RemoteSteer { from, text } => (
            "remote_steer",
            serde_json::json!({"from": from, "text": text}),
        ),
        TurnUiEvent::DelegationUpdated {
            id,
            agent_id,
            status,
            result,
            error,
        } => (
            "delegation_updated",
            serde_json::json!({
                "id": id,
                "agent_id": agent_id,
                "status": status,
                "result": result,
                "error": error,
            }),
        ),
    };
    format!("event: {name}\ndata: {payload}\n\n")
}

async fn chat(
    State(state): State<Arc<WebState>>,
    AxPath(id_text): AxPath<String>,
    Json(body): Json<ChatBody>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    let (_session, mut history) = state.store.load(id).map_err(|e| store_err(&e))?;
    // Steer messages queued by paired devices (or this tab) while no
    // turn ran land here as a system note ahead of the new prompt —
    // honest, visible in the transcript, never silently dropped.
    let pending_steers = state.remote.drain_steer(id).await;
    for steer in &pending_steers {
        history.push(Message::system(format!(
            "[steer from {}] {}",
            steer.from, steer.text
        )));
    }
    if let Some(ref raw_mode) = body.approval_mode {
        let parsed = ApprovalMode::from_str_lossy(raw_mode);
        state.approvals.set_mode(parsed);
        if parsed == ApprovalMode::FullAuto {
            state.approvals.approve_all_pending();
        }
        if let Some(ref dir) = state.data_dir {
            let _ = std::fs::create_dir_all(dir);
            let _ = std::fs::write(dir.join("approval-mode.txt"), parsed.as_str());
        }
    }
    let attachments = body.attachments;
    let text = if body.text.trim().is_empty() {
        if attachments.is_empty() {
            return Err(err_json(StatusCode::BAD_REQUEST, "text must not be empty"));
        }
        "Please analyze the attached file(s).".to_owned()
    } else {
        body.text
    };
    let lock = state.turn_lock(id).await;
    // SSE stream: run the turn in a spawned task feeding a channel;
    // the response streams frames as they arrive.
    let (tx, rx) = mpsc::channel::<TurnUiEvent>(64);
    let runner = state.runner.clone();
    let approvals = state.approvals.clone();
    let cwd = state.cwd.clone();

    // Mentions (Codeg-parity): `@agent:`/`@assistant:` are
    // non-blocking handoffs — the task card appears in the timeline
    // immediately and its result streams back as
    // `delegation_updated` frames on this same SSE stream (the
    // watcher task below polls the hub). `@file:`/`@session:` stay
    // plain references in the lead's prompt text.
    let mentions = parse_mentions(&text);
    let mut delegation_ids: Vec<String> = Vec::new();
    for mention in &mentions {
        let (agent_ref, assistant) = match mention {
            Mention::Agent(id) => (id.clone(), None),
            Mention::Assistant(name) => match state.assistants.get(name) {
                Some(a) => (a.agent_id.clone(), Some(a)),
                None => (name.clone(), None),
            },
            Mention::File(_) | Mention::Session(_) => continue,
        };
        let task_text = text.clone();
        match delegation_context(&state, assistant).await {
            Ok(ctx) => {
                match primecortex_orchestrate::handoff(
                    &ctx,
                    &id.to_string(),
                    &agent_ref,
                    &task_text,
                    state.delegation_depth,
                )
                .await
                {
                    Ok(created) => {
                        let _ = tx
                            .send(TurnUiEvent::DelegationUpdated {
                                id: created.id.clone(),
                                agent_id: created.agent_id.clone(),
                                status: created.status.label().to_owned(),
                                result: None,
                                error: None,
                            })
                            .await;
                        delegation_ids.push(created.id);
                    }
                    Err(e) => {
                        let _ = tx
                            .send(TurnUiEvent::DelegationUpdated {
                                id: String::new(),
                                agent_id: agent_ref,
                                status: "failed".to_owned(),
                                result: None,
                                error: Some(e.to_string()),
                            })
                            .await;
                    }
                }
            }
            Err(e) => {
                let _ = tx
                    .send(TurnUiEvent::Error {
                        message: e.to_string(),
                    })
                    .await;
            }
        }
    }
    // Watch delegated tasks: forward every status change as a card
    // update until they finish (bounded poll, hub is in-memory).
    if !delegation_ids.is_empty() {
        let watch_tx = tx.clone();
        let hub = state.delegations.clone();
        tokio::spawn(async move {
            let mut seen: HashMap<String, String> = HashMap::new();
            let watch_deadline = tokio::time::Instant::now() + Duration::from_secs(600);
            loop {
                let mut all_done = true;
                for did in &delegation_ids {
                    if let Some(d) = hub.get(did).await {
                        let label = d.status.label().to_owned();
                        if seen.get(did) != Some(&label) {
                            seen.insert(did.clone(), label.clone());
                            let _ = watch_tx
                                .send(TurnUiEvent::DelegationUpdated {
                                    id: d.id.clone(),
                                    agent_id: d.agent_id.clone(),
                                    status: label,
                                    result: d.result.clone(),
                                    error: d.error.clone(),
                                })
                                .await;
                        }
                        if d.status == primecortex_orchestrate::DelegationStatus::Running {
                            all_done = false;
                        }
                    }
                }
                if all_done || tokio::time::Instant::now() > watch_deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
    }

    let running = state.running_turns.clone();
    let live_turns = state.live_turns.clone();
    let inbox = state.inbox.clone();
    let live = LiveTurnStream::new();
    let live_rx = live.tx.subscribe();
    {
        live_turns.lock().await.insert(id, Arc::clone(&live));
    }

    // Pump mpsc events into the detached replay+broadcast handle so closing the browser
    // window NEVER stalls or drops events from the running agent turn!
    let live_pump = Arc::clone(&live);
    tokio::spawn(async move {
        let mut rx = rx;
        while let Some(event) = rx.recv().await {
            live_pump.push_frame(sse_frame(&event));
        }
        live_pump.finish();
    });

    let live_done = Arc::clone(&live);
    let live_turns_cleanup = Arc::clone(&live_turns);
    tokio::spawn(async move {
        let _guard = lock.lock().await;
        running.lock().await.insert(id);
        let started = tokio::time::Instant::now();
        let result = runner
            .run_turn_with_attachments(
                id,
                &mut history,
                text,
                attachments,
                tx.clone(),
                approvals,
                &cwd,
                true,
            )
            .await;
        running.lock().await.remove(&id);
        match result {
            Ok(outcome) => {
                let stop_reason = outcome.stop_reason().to_owned();
                let summary: String = outcome.text.chars().take(240).collect();
                let detached = live_done.receiver_count() == 0;
                let long_run = started.elapsed() >= Duration::from_secs(20);
                let _ = tx
                    .send(TurnUiEvent::Done {
                        text: outcome.text,
                        tools_run: outcome.tools_run,
                        steps: outcome.steps,
                        finished_cleanly: outcome.finished_cleanly,
                        stop_reason,
                        cancelled: outcome.cancelled,
                        prompt_tokens: outcome.usage.prompt_tokens,
                        completion_tokens: outcome.usage.completion_tokens,
                    })
                    .await;
                // Proactive "Dot"-style completion notification when a turn finishes while
                // the user closed the window or after a long autonomous run!
                if (detached || long_run) && !outcome.cancelled && !summary.trim().is_empty() {
                    let _ = inbox.push(
                        "Hintergrund-Aufgabe fertig",
                        summary,
                        "info",
                        "agent",
                        None,
                        Some(id.to_string()),
                    );
                }
            }
            Err(e) => {
                let _ = tx.send(TurnUiEvent::Error { message: e.clone() }).await;
                if live_done.receiver_count() == 0 {
                    let _ = inbox.push(
                        "Hintergrund-Aufgabe fehlgeschlagen",
                        e,
                        "warn",
                        "agent",
                        None,
                        Some(id.to_string()),
                    );
                }
            }
        }
        drop(tx);
        // Keep replay handle briefly for late re-attaches, then prune.
        tokio::time::sleep(Duration::from_secs(15)).await;
        let mut map = live_turns_cleanup.lock().await;
        if map.get(&id).is_some_and(|h| Arc::ptr_eq(h, &live_done)) {
            map.remove(&id);
        }
    });

    let stream = futures::stream::unfold(
        (live_rx, live, false),
        |(mut brx, handle, done)| async move {
            if done {
                return None;
            }
            loop {
                match tokio::time::timeout(Duration::from_secs(15), brx.recv()).await {
                    Ok(Ok(frame)) => {
                        let is_terminal = frame.starts_with("event: done\n")
                            || frame.starts_with("event: error\n");
                        return Some((
                            Ok::<_, std::convert::Infallible>(frame),
                            (brx, handle, is_terminal),
                        ));
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return None,
                    Err(_) => {
                        // Periodic SSE comment keepalive prevents browser/proxy idle stream drops
                        // during long thinking or multi-step browser automation turns.
                        return Some((
                            Ok::<_, std::convert::Infallible>(": keepalive\n\n".to_owned()),
                            (brx, handle, false),
                        ));
                    }
                }
            }
        },
    );
    let body = Body::from_stream(stream);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(body)
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

/// Live-reattach SSE endpoint (`GET /api/sessions/{id}/stream`) for detached background turns.
async fn attach_session_stream(
    State(state): State<Arc<WebState>>,
    AxPath(id_text): AxPath<String>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    let handle = state.live_turns.lock().await.get(&id).cloned();
    let Some(handle) = handle else {
        return Err(err_json(StatusCode::NOT_FOUND, "no active background turn"));
    };
    let rx = handle.tx.subscribe();
    let replay: Vec<String> = handle.replay.lock().map(|g| g.clone()).unwrap_or_default();
    let replay_done = replay
        .last()
        .is_some_and(|f| f.starts_with("event: done\n") || f.starts_with("event: error\n"))
        || handle.is_finished();
    let replay_stream =
        futures::stream::iter(replay.into_iter().map(Ok::<_, std::convert::Infallible>));
    let tail_stream =
        futures::stream::unfold((rx, handle, replay_done), |(mut brx, h, done)| async move {
            if done {
                return None;
            }
            loop {
                match brx.recv().await {
                    Ok(frame) => {
                        let stop = frame.starts_with("event: done\n")
                            || frame.starts_with("event: error\n");
                        return Some((Ok::<_, std::convert::Infallible>(frame), (brx, h, stop)));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
    let combined = futures::StreamExt::chain(replay_stream, tail_stream);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(combined))
        .unwrap_or_else(|_| Response::new(Body::empty())))
}

/// Serve crisp PrimeCortex SVG favicon (`/favicon.svg` and `/favicon.ico`).
async fn favicon_handler() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/svg+xml")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(FAVICON_SVG))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

/// Test connectivity for a configured enterprise native plugin (`POST /api/plugins/native/{id}/test`).
async fn test_native_plugin_handler(
    State(state): State<Arc<WebState>>,
    AxPath(plugin_id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = state
        .data_dir
        .clone()
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "data_dir not configured"))?;
    match primecortex_tools::test_enterprise_plugin(&dir, &plugin_id).await {
        Ok(res) => Ok(Json(res)),
        Err(e) => Err(err_json(StatusCode::BAD_GATEWAY, &e.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Proactive Inbox API ("Dot"-style autonomous agent notifications)
// ---------------------------------------------------------------------------

async fn list_inbox_handler(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let messages = state.inbox.list(false);
    let unread = state.inbox.unread_count();
    Json(serde_json::json!({
        "unread": unread,
        "messages": messages,
    }))
}

#[derive(Deserialize)]
struct PushInboxBody {
    title: String,
    body: String,
    #[serde(default)]
    priority: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    action_prompt: Option<String>,
}

async fn push_inbox_handler(
    State(state): State<Arc<WebState>>,
    Json(req): Json<PushInboxBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let msg = state
        .inbox
        .push(
            req.title,
            req.body,
            req.priority.as_deref().unwrap_or("info"),
            req.source.as_deref().unwrap_or("watcher"),
            req.action_prompt,
            None,
        )
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "message": msg })))
}

async fn read_inbox_item_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Json<serde_json::Value> {
    let ok = state.inbox.mark_read(&id).unwrap_or(false);
    Json(serde_json::json!({ "ok": ok, "unread": state.inbox.unread_count() }))
}

async fn read_all_inbox_handler(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let marked = state.inbox.mark_all_read().unwrap_or(0);
    Json(serde_json::json!({ "ok": true, "marked": marked, "unread": 0 }))
}

async fn delete_inbox_item_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Json<serde_json::Value> {
    let removed = state.inbox.delete(&id).unwrap_or(false);
    Json(serde_json::json!({ "ok": removed, "unread": state.inbox.unread_count() }))
}

async fn inbox_stream_handler(State(state): State<Arc<WebState>>) -> Response {
    let rx = state.inbox.subscribe();
    let stream = futures::stream::unfold(rx, |mut brx| async move {
        loop {
            match brx.recv().await {
                Ok(msg) => {
                    let data = serde_json::to_string(&msg).unwrap_or_else(|_| "{}".into());
                    let frame = format!("event: inbox\ndata: {data}\n\n");
                    return Some((Ok::<_, std::convert::Infallible>(frame), brx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

// ---------------------------------------------------------------------------
// Multi-Container Team Collaboration & Shared Knowledge Sync API
// ---------------------------------------------------------------------------

fn get_team_store(
    state: &WebState,
) -> Result<Arc<primecortex_vault::TeamSyncStore>, (StatusCode, Json<serde_json::Value>)> {
    if let Some(ref ts) = state.team_sync {
        return Ok(Arc::clone(ts));
    }
    let dir = state
        .data_dir
        .clone()
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "team sync requires data_dir"))?;
    let vault = primecortex_vault::SharedVault::open(dir.join("vault"), "local").ok();
    primecortex_vault::TeamSyncStore::open(&dir, vault)
        .map(Arc::new)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

async fn team_status_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let status = ts.status();
    let recent = ts.list_since(0, 30);
    Ok(Json(serde_json::json!({
        "status": status,
        "entries": recent,
    })))
}

#[derive(Deserialize)]
struct TeamConfigBody {
    author: Option<String>,
    node_id: Option<String>,
    hub_url: Option<String>,
    peers: Option<Vec<String>>,
    token: Option<String>,
    auto_sync: Option<bool>,
}

async fn team_config_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<TeamConfigBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let status = ts
        .update_config(
            body.author,
            body.node_id,
            body.hub_url,
            body.peers,
            body.token,
            body.auto_sync,
        )
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "status": status })))
}

#[derive(Deserialize)]
struct TeamSinceQuery {
    #[serde(default)]
    since: i64,
    #[serde(default)]
    limit: Option<usize>,
}

fn check_team_auth(
    ts: &primecortex_vault::TeamSyncStore,
    headers: &axum::http::HeaderMap,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
        })
        .map(str::trim);
    if ts.verify_token(presented) {
        Ok(())
    } else {
        Err(err_json(
            StatusCode::UNAUTHORIZED,
            "invalid or missing team sync bearer token",
        ))
    }
}

async fn team_knowledge_get_handler(
    State(state): State<Arc<WebState>>,
    headers: axum::http::HeaderMap,
    Query(q): Query<TeamSinceQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    check_team_auth(&ts, &headers)?;
    let entries = ts.list_since(q.since, q.limit.unwrap_or(100));
    Ok(Json(serde_json::json!({ "entries": entries })))
}

#[derive(Deserialize)]
struct TeamKnowledgePostBody {
    #[serde(default)]
    entries: Option<Vec<primecortex_vault::TeamKnowledgeEntry>>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    author: Option<String>,
}

async fn team_knowledge_post_handler(
    State(state): State<Arc<WebState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<TeamKnowledgePostBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    check_team_auth(&ts, &headers)?;
    let my_node = ts.status().node_id;
    let accepted = if let Some(batch) = req.entries {
        ts.ingest_entries(&batch)
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
    } else if let (Some(title), Some(body)) = (req.title, req.body) {
        let entry = ts
            .publish_local(
                &title,
                req.topic.as_deref().unwrap_or("infra"),
                &body,
                req.tags.unwrap_or_default(),
                req.author.as_deref(),
            )
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
        vec![entry]
    } else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "provide either `entries` array or `title` + `body`",
        ));
    };
    // Proactively notify local user in Inbox when a teammate on another node shared something new!
    for item in &accepted {
        if item.node_id != my_node {
            let _ = state.inbox.push(
                format!("[Team · {}] {}", item.author, item.title),
                item.body.chars().take(240).collect::<String>(),
                "info",
                "team",
                Some(format!("Zeige Details zur Team-Notiz '{}'", item.title)),
                None,
            );
        }
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "accepted": accepted.len(),
        "entries": accepted,
    })))
}

async fn team_sync_now_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let report = ts.sync_with_peers().await;
    Ok(Json(serde_json::json!({ "ok": true, "report": report })))
}

#[derive(Deserialize)]
struct TeamSearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn team_search_handler(
    State(state): State<Arc<WebState>>,
    Query(q): Query<TeamSearchQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let ts = get_team_store(&state)?;
    let entries = ts.search(&q.q, q.topic.as_deref(), q.limit.unwrap_or(20));
    Ok(Json(serde_json::json!({ "entries": entries })))
}

// ---------------------------------------------------------------------------
// OpenAI-compatible API (/v1/models, /v1/chat/completions)
// ---------------------------------------------------------------------------

async fn openai_models(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "object": "list",
        "data": [{
            "id": state.model,
            "object": "model",
            "created": 0,
            "owned_by": state.provider_slug,
        }],
    }))
}

#[derive(Deserialize)]
struct OpenAiMessage {
    role: String,
    #[serde(default)]
    content: serde_json::Value,
}

#[derive(Deserialize)]
struct OpenAiChatBody {
    #[serde(default)]
    model: Option<String>,
    messages: Vec<OpenAiMessage>,
    #[serde(default)]
    stream: Option<bool>,
}

fn message_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn openai_to_history(messages: &[OpenAiMessage]) -> (Vec<Message>, String) {
    let mut history: Vec<Message> = Vec::new();
    let mut last_user = String::new();
    for m in messages {
        let text = message_text(&m.content);
        match m.role.as_str() {
            "system" => history.push(Message::system(text)),
            "assistant" => history.push(Message {
                role: Role::Assistant,
                content: vec![ContentPart::Text { text }],
            }),
            _ => {
                last_user = text.clone();
                history.push(Message::user(text));
            }
        }
    }
    (history, last_user)
}

fn chunk_json(model: &str, delta: serde_json::Value, finish: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-primecortex",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish,
        }],
    })
}

async fn openai_chat_completions(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OpenAiChatBody>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    if body.messages.is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "messages must not be empty",
        ));
    }
    let model = body
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| state.model.clone());
    let (mut history, last_user) = openai_to_history(&body.messages);
    if last_user.trim().is_empty() && history.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "no user message"));
    }
    // The OpenAI surface is stateless per request: run the turn on
    // the supplied history (minus the trailing user message, which
    // run_turn appends itself) against an ephemeral session id.
    let prompt = history
        .pop()
        .map(|m| m.plain_text())
        .unwrap_or_else(|| last_user.clone());
    let session_id = SessionId::default();
    // Note: SessionId::default() is the nil UUID — used only as a
    // correlation label here; nothing persists under it because the
    // runner's sink is store-bound only for real web sessions. To
    // keep the OpenAI surface strictly stateless the runner runs
    // without a sink for these turns (see below).
    let (tx, rx) = mpsc::channel::<TurnUiEvent>(64);
    let runner = state.runner.clone();
    let approvals = state.approvals.clone();
    let cwd = state.cwd.clone();
    let stream_flag = body.stream.unwrap_or(false);
    let model_for_stream = model.clone();
    tokio::spawn(async move {
        let mut hist = history;
        let result = runner
            .run_turn(
                session_id,
                &mut hist,
                prompt,
                tx.clone(),
                approvals,
                &cwd,
                false,
            )
            .await;
        match result {
            Ok(outcome) => {
                let stop_reason = outcome.stop_reason().to_owned();
                let _ = tx
                    .send(TurnUiEvent::Done {
                        text: outcome.text,
                        tools_run: outcome.tools_run,
                        steps: outcome.steps,
                        finished_cleanly: outcome.finished_cleanly,
                        stop_reason,
                        cancelled: outcome.cancelled,
                        prompt_tokens: outcome.usage.prompt_tokens,
                        completion_tokens: outcome.usage.completion_tokens,
                    })
                    .await;
            }
            Err(e) => {
                let _ = tx.send(TurnUiEvent::Error { message: e }).await;
            }
        }
    });
    if stream_flag {
        let stream = futures::stream::unfold(
            (rx, model_for_stream),
            |(mut rx, model)| async move {
                let event = rx.recv().await?;
                let frame = match &event {
                    TurnUiEvent::Done {
                        prompt_tokens,
                        completion_tokens,
                        ..
                    } => {
                        let mut v = chunk_json(&model, serde_json::json!({}), Some("stop"));
                        v["usage"] = serde_json::json!({
                            "prompt_tokens": prompt_tokens,
                            "completion_tokens": completion_tokens,
                            "total_tokens": prompt_tokens + completion_tokens,
                        });
                        format!("data: {v}\n\n")
                    }
                    TurnUiEvent::Error { message } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[error: {message}]")}),
                            Some("stop"),
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::TextDelta(t) => {
                        let c = chunk_json(&model, serde_json::json!({"content": t}), None);
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ThinkingDelta(_) => String::new(),
                    TurnUiEvent::ToolResult { .. } => String::new(),
                    TurnUiEvent::SelfRefineFeedback { feedback, .. } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[self-refine feedback: {feedback}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::DelegationUpdated {
                        agent_id, status, ..
                    } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[delegation {agent_id} {status}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::RemoteSteer { from, text } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[steer from {from}: {text}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ToolStarted { tool, .. } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[tool {tool} started]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ToolFinished { tool, is_error } => {
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[tool {tool} finished error={is_error}]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                    TurnUiEvent::ApprovalRequested { tool, .. } => {
                        // OpenAI clients cannot answer approvals; deny is
                        // impossible here (the turn already parked) — the
                        // frame is informational; the approver times out
                        // via client disconnect. Honest note in content.
                        let c = chunk_json(
                            &model,
                            serde_json::json!({"content": format!("[approval requested for {tool}; use the web UI to answer]")}),
                            None,
                        );
                        format!("data: {c}\n\n")
                    }
                };
                Some((Ok::<_, std::convert::Infallible>(frame), (rx, model)))
            },
        );
        let body_stream =
            futures::stream::once(async move { Ok::<_, std::convert::Infallible>(String::new()) })
                .chain(stream)
                .chain(futures::stream::once(async {
                    Ok::<_, std::convert::Infallible>("data: [DONE]\n\n".to_owned())
                }));
        Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .header("X-Accel-Buffering", "no")
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| Response::new(Body::empty())))
    } else {
        // Non-streaming: drain the channel into one completion.
        let mut full = String::new();
        let mut usage =
            serde_json::json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0});
        let mut rx = rx;
        while let Some(event) = rx.recv().await {
            match event {
                TurnUiEvent::TextDelta(t) => {
                    full.push_str(&t);
                }
                TurnUiEvent::ThinkingDelta(_) | TurnUiEvent::ToolResult { .. } => {}
                TurnUiEvent::Done {
                    prompt_tokens,
                    completion_tokens,
                    ..
                } => {
                    usage = serde_json::json!({
                        "prompt_tokens": prompt_tokens,
                        "completion_tokens": completion_tokens,
                        "total_tokens": prompt_tokens + completion_tokens,
                    });
                }
                TurnUiEvent::Error { message } => {
                    return Err(err_json(StatusCode::BAD_GATEWAY, &message));
                }
                TurnUiEvent::ToolStarted { tool, .. } => {
                    full.push_str(&format!("[tool {tool} started]\n"));
                }
                TurnUiEvent::ToolFinished { tool, is_error } => {
                    full.push_str(&format!("[tool {tool} finished error={is_error}]\n"));
                }
                TurnUiEvent::ApprovalRequested { tool, .. } => {
                    full.push_str(&format!(
                        "[approval requested for {tool}; use the web UI to answer]\n"
                    ));
                }
                TurnUiEvent::SelfRefineFeedback { feedback, .. } => {
                    full.push_str(&format!("[self-refine feedback: {feedback}]\n"));
                }
                TurnUiEvent::RemoteSteer { from, text } => {
                    full.push_str(&format!("[steer from {from}: {text}]\n"));
                }
                TurnUiEvent::DelegationUpdated {
                    agent_id, status, ..
                } => {
                    full.push_str(&format!("[delegation {agent_id} {status}]\n"));
                }
            }
        }
        let total = usage
            .get("prompt_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            + usage
                .get("completion_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
        usage["total_tokens"] = serde_json::json!(total);
        Ok(Json(serde_json::json!({
            "id": "chatcmpl-primecortex",
            "object": "chat.completion",
            "created": 0,
            "model": model,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": full},
                "finish_reason": "stop",
            }],
            "usage": usage,
        }))
        .into_response())
    }
}

/// One-shot turn timeout guard for tests/callers that want it.
#[must_use]
pub fn turn_timeout() -> Duration {
    Duration::from_secs(TURN_TIMEOUT_SECS)
}

/// Provider streaming convenience used by tests that drive the
/// runner directly (keeps the `ProviderEvent` import honest).
#[cfg(test)]
async fn collect_text(provider: &dyn Provider) -> String {
    use primecortex_provider::{CompletionRequest, ProviderEvent};
    let req = CompletionRequest {
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        reasoning_effort: "max".to_owned(),
        max_tokens: None,
        response_format: None,
    };
    let mut stream = match provider.stream(req).await {
        Ok(s) => s,
        Err(_) => return String::new(),
    };
    let mut out = String::new();
    while let Some(event) = stream.next().await {
        if let Ok(ProviderEvent::TextDelta(t)) = event {
            out.push_str(&t);
        }
    }
    out
}

#[derive(Deserialize)]
struct AuditQuery {
    #[serde(default = "default_audit_days")]
    days: i64,
    #[serde(default = "default_audit_limit")]
    limit: usize,
}

const fn default_audit_days() -> i64 {
    90
}

const fn default_audit_limit() -> usize {
    100
}

async fn list_audit(
    State(state): State<Arc<WebState>>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let days = q.days.clamp(1, 365);
    let since = chrono::Utc::now().timestamp() - days * 86_400;
    let rows = state
        .store
        .query_action_audit(since, q.limit)
        .map_err(|e| store_err(&e))?;
    Ok(Json(
        serde_json::json!({ "days": days, "count": rows.len(), "rows": rows }),
    ))
}

async fn export_session_otel(
    State(state): State<Arc<WebState>>,
    AxPath(id_text): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    let doc = state
        .store
        .export_otel_json(id)
        .map_err(|e| store_err(&e))?;
    Ok(Json(doc))
}

async fn list_teams(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let teams = state.teams.list().map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "teams": teams })))
}

async fn upsert_team(
    State(state): State<Arc<WebState>>,
    Json(team): Json<BotTeam>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let saved = state.teams.upsert(team).map_err(|e| store_err(&e))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "team": saved })),
    ))
}

#[derive(Deserialize)]
struct RunTeamBody {
    goal: String,
}

async fn run_team_handler(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
    Json(body): Json<RunTeamBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(team) = state.teams.get(&name).map_err(|e| store_err(&e))? else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown team `{name}`"),
        ));
    };
    let Some(provider) = state.provider.clone() else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "team runner requires delegation provider runtime",
        ));
    };
    let tools = state
        .tools
        .clone()
        .unwrap_or_else(|| Arc::new(ToolRegistry::new()));
    let out = run_team(
        &team,
        &body.goal,
        provider,
        tools,
        state.agent_cfg.clone(),
        state.cwd.clone(),
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let members: Vec<serde_json::Value> = out
        .member_outcomes
        .iter()
        .map(|m| {
            serde_json::json!({
                "label": m.label,
                "status": m.status.kind(),
                "summary": m.summary,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "team": out.team,
        "members": members,
        "synthesis": out.synthesis,
    })))
}

async fn list_routines(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let routines = state.routines.list().map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "routines": routines })))
}

async fn upsert_routine(
    State(state): State<Arc<WebState>>,
    Json(routine): Json<RoutineSpec>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let saved = state.routines.upsert(routine).map_err(|e| store_err(&e))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "routine": saved })),
    ))
}

async fn list_plugins(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let plugins = match &state.data_dir {
        Some(dir) => PluginStore::list(dir).map_err(|e| store_err(&e))?,
        None => PluginStore::bundled(),
    };
    let catalog = PluginStore::catalog();
    Ok(Json(
        serde_json::json!({ "plugins": plugins, "catalog": catalog }),
    ))
}

#[derive(Deserialize)]
struct PluginActionBody {
    action: String,
    name: String,
    description: Option<String>,
    enabled: Option<bool>,
}

async fn manage_plugins(
    State(state): State<Arc<WebState>>,
    Json(body): Json<PluginActionBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    match body.action.as_str() {
        "install" => {
            let m =
                PluginStore::install_from_catalog(dir, &body.name).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "plugin": m})))
        }
        "create" => {
            let desc = body
                .description
                .unwrap_or_else(|| "Custom plugin".to_owned());
            let m =
                PluginStore::create_custom(dir, &body.name, &desc).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "plugin": m})))
        }
        "toggle" => {
            let en = body.enabled.unwrap_or(true);
            let m = PluginStore::set_enabled(dir, &body.name, en).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "plugin": m})))
        }
        "remove" => {
            let removed = PluginStore::remove(dir, &body.name).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "removed": removed})))
        }
        other => Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("unknown plugin action `{other}`"),
        )),
    }
}

const DISCOVERED_MODELS_FILE: &str = "discovered-models.json";

/// Load cached per-provider live-discovered model IDs from `<data_dir>/discovered-models.json`.
pub(super) fn load_discovered_models(
    data_dir: &std::path::Path,
) -> std::collections::BTreeMap<String, Vec<String>> {
    std::fs::read_to_string(data_dir.join(DISCOVERED_MODELS_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Persist live-discovered model IDs atomically (`0o600` on Unix) under `<data_dir>/discovered-models.json`.
fn save_discovered_models(
    data_dir: &std::path::Path,
    map: &std::collections::BTreeMap<String, Vec<String>>,
) -> std::result::Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("mkdir {}: {e}", data_dir.display()))?;
    let path = data_dir.join(DISCOVERED_MODELS_FILE);
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    let json = serde_json::to_string_pretty(map).map_err(|e| format!("serialize: {e}"))?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("open tmp: {e}"))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("write tmp: {e}"))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, &json).map_err(|e| format!("write tmp: {e}"))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("rename: {e}"))?;
    Ok(())
}

/// `POST /api/providers/{id}/discover` — live-discover available models/deployments directly
/// from the configured provider account (Azure AI Foundry, Google Vertex, Gemini API, or OpenAI-compatible).
async fn discover_provider_models_handler(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(provider_id): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use primecortex_provider::Provider as _;
    use primecortex_provider::catalog::{ProvidersConfig, find_provider};
    use primecortex_provider::models_dev::{ModelsDevCatalog, resolve_model_info};
    use primecortex_provider::routing::WireKind;

    let dir = state
        .data_dir
        .as_deref()
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "data_dir not configured"))?;
    let mut cfg = ProvidersConfig::load(dir).unwrap_or_default();
    let mcat = ModelsDevCatalog::load_cached(dir);
    let pid = provider_id.trim().to_owned();

    let (wire, api_key, base_url, model_name, region) =
        if let Some(custom) = cfg.custom_providers.get(&pid) {
            (
                custom.wire,
                custom.api_key.clone(),
                custom.base_url.clone(),
                custom.default_model.clone(),
                None,
            )
        } else if let Some(spec) = find_provider(&pid) {
            (
                spec.wire,
                cfg.effective_key(spec).unwrap_or_default(),
                cfg.effective_base_url(spec),
                cfg.effective_model(spec),
                cfg.providers.get(spec.id).and_then(|e| e.region.clone()),
            )
        } else {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                &format!("provider `{pid}` not found"),
            ));
        };

    let discovered_infos = match wire {
        WireKind::AzureFoundry => {
            let prov = primecortex_provider::azure_foundry::AzureFoundryProvider::new(
                primecortex_provider::azure_foundry::AzureFoundryConfig {
                    endpoint: base_url,
                    auth: primecortex_provider::azure_foundry::AzureAuth::ApiKey(api_key),
                    deployment: model_name.clone(),
                    wire: primecortex_provider::azure_foundry::AzureFoundryWire::infer_for_model(
                        &model_name,
                    ),
                    api_version: primecortex_provider::azure_foundry::DEFAULT_AZURE_API_VERSION
                        .to_owned(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
        WireKind::Gemini => {
            let prov = primecortex_provider::gemini::GeminiProvider::new(
                primecortex_provider::gemini::GeminiConfig {
                    base_url,
                    api_key,
                    model: model_name.clone(),
                    slug: pid.clone(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
        WireKind::Vertex => {
            let loc = region.unwrap_or_else(|| "global".to_owned());
            let host = format!(
                "https://{}",
                primecortex_provider::vertex::vertex_host_for_location(&loc)
            );
            let normalized_base = if base_url.trim().is_empty() {
                host
            } else if base_url.trim().starts_with("http://")
                || base_url.trim().starts_with("https://")
            {
                base_url.trim().to_owned()
            } else {
                format!("https://{}", base_url.trim())
            };
            let (auth, sa_project) =
                if !api_key.trim().is_empty() && api_key.trim().starts_with('{') {
                    primecortex_provider::vertex::VertexAuth::from_json_str(&api_key)
                        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
                } else if !api_key.trim().is_empty() {
                    (
                        primecortex_provider::vertex::VertexAuth::StaticBearer(api_key),
                        None,
                    )
                } else {
                    primecortex_provider::vertex::VertexAuth::from_adc()
                        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
                };
            let project_id = sa_project
                .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
                .or_else(|| std::env::var("VERTEX_PROJECT_ID").ok())
                .unwrap_or_default();
            let prov = primecortex_provider::vertex::VertexProvider::new(
                primecortex_provider::vertex::VertexConfig {
                    project_id,
                    location: loc,
                    model: model_name.clone(),
                    wire: primecortex_provider::vertex::VertexWire::Gemini,
                    auth,
                    api_version: primecortex_provider::vertex::DEFAULT_VERTEX_API_VERSION
                        .to_owned(),
                    endpoint_override: Some(normalized_base),
                    labels: std::collections::BTreeMap::new(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
        _ => {
            let prov = primecortex_provider::openai_compatible::OpenAiCompatibleProvider::new(
                primecortex_provider::openai_compatible::OpenAiCompatibleConfig {
                    base_url,
                    api_key,
                    model: model_name.clone(),
                    slug: pid.clone(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
    }
    .map_err(|e| {
        err_json(
            StatusCode::BAD_GATEWAY,
            &format!("live discovery failed: {e}"),
        )
    })?;

    let ids: Vec<String> = discovered_infos.into_iter().map(|m| m.id).collect();
    let mut cache = load_discovered_models(dir);
    cache.insert(pid.clone(), ids.clone());
    let _ = save_discovered_models(dir, &cache);

    // Enable `only_discovered` on the saved provider so the chat picker shows real
    // account models exclusively (models.dev serves metadata only).
    if let Some(entry) = cfg.providers.get_mut(&pid) {
        entry.only_discovered = true;
        let _ = cfg.save(dir);
    } else if let Some(custom) = cfg.custom_providers.get_mut(&pid) {
        custom.only_discovered = true;
        let _ = cfg.save(dir);
    }

    let infos: Vec<_> = ids
        .iter()
        .map(|id| resolve_model_info(Some(&mcat), &pid, id))
        .collect();
    Ok(Json(serde_json::json!({
        "ok": true,
        "provider_id": pid,
        "count": ids.len(),
        "models": ids,
        "models_info": infos,
        "only_discovered": true,
    })))
}

#[derive(Deserialize)]
struct UpdateProviderModelsBody {
    #[serde(default)]
    allowed_models: Option<Vec<String>>,
    #[serde(default)]
    only_discovered: Option<bool>,
}

/// `POST /api/providers/{id}/models` — live-update a provider's explicit `allowed_models`
/// ("Meine Modelle") and `only_discovered` flag in `providers.json` without restart.
async fn update_provider_models_handler(
    State(state): State<Arc<WebState>>,
    AxPath(pid): AxPath<String>,
    Json(body): Json<UpdateProviderModelsBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut cfg = primecortex_provider::catalog::ProvidersConfig::load(dir).unwrap_or_default();
    let cleaned_allowed = body.allowed_models.map(|list| {
        let mut dedup = Vec::new();
        for raw in list {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !dedup.iter().any(|x| x == trimmed) {
                dedup.push(trimmed.to_owned());
            }
        }
        dedup
    });

    if let Some(custom) = cfg.custom_providers.get_mut(&pid) {
        if let Some(list) = cleaned_allowed {
            custom.allowed_models = if list.is_empty() { None } else { Some(list) };
        }
        if let Some(od) = body.only_discovered {
            custom.only_discovered = od;
        }
        let out_allowed = custom.allowed_models.clone().unwrap_or_default();
        let out_od = custom.only_discovered;
        cfg.save(dir).map_err(|e| store_err(&e))?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": pid,
            "allowed_models": out_allowed,
            "only_discovered": out_od,
        })));
    }

    let entry = cfg.providers.entry(pid.clone()).or_default();
    if let Some(list) = cleaned_allowed {
        entry.allowed_models = if list.is_empty() { None } else { Some(list) };
    }
    if let Some(od) = body.only_discovered {
        entry.only_discovered = od;
    }
    let out_allowed = entry.allowed_models.clone().unwrap_or_default();
    let out_od = entry.only_discovered;
    cfg.save(dir).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "provider": pid,
        "allowed_models": out_allowed,
        "only_discovered": out_od,
    })))
}

async fn list_providers(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use primecortex_provider::catalog::{
        PROVIDER_CATALOG, ProvidersConfig, endpoint_presets_for, mask_key,
    };
    use primecortex_provider::models_dev::{ModelsDevCatalog, resolve_model_info};
    use primecortex_provider::oauth::{OAuthTokenStore, find_oauth_profile};

    let cfg = state
        .data_dir
        .as_deref()
        .and_then(|d| ProvidersConfig::load(d).ok())
        .unwrap_or_default();
    let mcat = state
        .data_dir
        .as_deref()
        .map(ModelsDevCatalog::load_cached)
        .unwrap_or_default();
    let oauth_store = state
        .data_dir
        .as_deref()
        .and_then(|d| OAuthTokenStore::load(d).ok())
        .unwrap_or_default();
    let discovered_map = state
        .data_dir
        .as_deref()
        .map(load_discovered_models)
        .unwrap_or_default();

    let active_resolved = cfg.resolve_active_any(None);
    let active_provider = cfg
        .active_provider
        .clone()
        .or_else(|| active_resolved.as_ref().map(|r| r.id.clone()))
        .unwrap_or_else(|| state.provider_slug.clone());
    let active_model = cfg
        .active_model
        .clone()
        .or_else(|| active_resolved.as_ref().map(|r| r.model.clone()))
        .unwrap_or_else(|| state.model.clone());
    let active_model_info = resolve_model_info(Some(&mcat), &active_provider, &active_model);

    let mut seen_ids = std::collections::HashSet::new();
    let mut list: Vec<serde_json::Value> = cfg
        .custom_providers
        .values()
        .map(|c| {
            seen_ids.insert(c.id.clone());
            let mut model_ids: Vec<String> = Vec::new();
            let mut models_info = Vec::new();
            let disc = discovered_map.get(&c.id);
            let allowed = c.allowed_models.as_deref().filter(|a| !a.is_empty());
            let models_source = if let Some(allowed_ids) = allowed {
                for id in allowed_ids {
                    if !model_ids.iter().any(|x| x == id) {
                        model_ids.push(id.clone());
                        models_info.push(resolve_model_info(Some(&mcat), &c.id, id));
                    }
                }
                "custom"
            } else if let Some(disc_ids) = disc.filter(|d| !d.is_empty()) {
                for id in disc_ids {
                    if !model_ids.iter().any(|x| x == id) {
                        model_ids.push(id.clone());
                        models_info.push(resolve_model_info(Some(&mcat), &c.id, id));
                    }
                }
                "discovered"
            } else {
                "custom"
            };
            if !c.default_model.trim().is_empty()
                && !model_ids.iter().any(|x| x == &c.default_model)
            {
                model_ids.insert(0, c.default_model.clone());
                models_info.insert(0, resolve_model_info(Some(&mcat), &c.id, &c.default_model));
            }
            let chat_models_info: Vec<_> = models_info
                .iter()
                .filter(|m| !primecortex_provider::catalog::is_non_chat_model(&m.id))
                .cloned()
                .collect();
            serde_json::json!({
                "id": c.id,
                "name": c.name,
                "category": "Custom",
                "wire": c.wire.as_str(),
                "status": if c.api_key.is_empty() { "local" } else { "saved" },
                "masked_key": mask_key(&c.api_key),
                "base_url": c.base_url,
                "default_model": c.default_model,
                "models": model_ids,
                "models_info": models_info,
                "chat_models_info": chat_models_info,
                "allowed_models": c.allowed_models.clone().unwrap_or_default(),
                "only_discovered": c.only_discovered,
                "discovered_count": disc.map_or(0, Vec::len),
                "models_source": models_source,
                "endpoint_presets": [],
                "oauth": serde_json::Value::Null,
                "key_optional": true,
                "is_custom": true,
                "active": active_provider == c.id,
            })
        })
        .collect();

    for spec in PROVIDER_CATALOG {
        seen_ids.insert(spec.id.to_owned());
        let key = cfg.effective_key(spec).unwrap_or_default();
        let saved_entry = cfg.providers.get(spec.id);
        let dyn_entry = mcat.providers.get(spec.id);
        let disc_entry = discovered_map.get(spec.id).filter(|d| !d.is_empty());
        let allowed_entry = saved_entry
            .and_then(|e| e.allowed_models.as_deref())
            .filter(|a| !a.is_empty());
        let only_discovered = saved_entry.is_some_and(|e| e.only_discovered);

        let mut model_ids: Vec<String> = Vec::new();
        let mut models_info = Vec::new();

        // Exclusive model selection:
        // 1. Explicit `allowed_models` ("Meine Modelle") is authoritative — `models.dev`
        //    is used ONLY for metadata enrichment (context, vision, reasoning, pricing).
        // 2. Otherwise, if live `discovered-models.json` has entries for this provider,
        //    use those real account deployments exclusively (never glue 90+ un-deployed
        //    `models.dev` catalog entries onto the account!).
        // 3. Only if neither exists (and `!only_discovered`), fall back to the `models.dev`
        //    dynamic catalog (or offline fallback).
        let models_source = if let Some(allowed_ids) = allowed_entry {
            for id in allowed_ids {
                if !model_ids.iter().any(|x| x == id) {
                    model_ids.push(id.clone());
                    models_info.push(resolve_model_info(Some(&mcat), spec.id, id));
                }
            }
            "custom"
        } else if let Some(disc_ids) = disc_entry {
            for id in disc_ids {
                if !model_ids.iter().any(|x| x == id) {
                    model_ids.push(id.clone());
                    models_info.push(resolve_model_info(Some(&mcat), spec.id, id));
                }
            }
            "discovered"
        } else if !only_discovered {
            if let Some(de) = dyn_entry {
                for m in &de.models {
                    if !model_ids.iter().any(|x| x == &m.id) {
                        model_ids.push(m.id.clone());
                        models_info.push(m.clone());
                    }
                }
            }
            if model_ids.is_empty() {
                for &m in spec.models {
                    if !model_ids.iter().any(|x| x == m) {
                        model_ids.push(m.to_owned());
                        models_info.push(resolve_model_info(Some(&mcat), spec.id, m));
                    }
                }
            }
            "catalog"
        } else {
            "discovered"
        };

        // Always include the user's saved default_model if custom/free-form
        let eff_model = cfg.effective_model(spec);
        if !eff_model.trim().is_empty() && !model_ids.iter().any(|x| x == &eff_model) {
            model_ids.insert(0, eff_model.clone());
            models_info.insert(0, resolve_model_info(Some(&mcat), spec.id, &eff_model));
        }

        // Chat picker list filters out embedding / pure-TTS / pure-image-or-video / moderation models
        let chat_models_info: Vec<_> = models_info
            .iter()
            .filter(|m| {
                m.id == eff_model || !primecortex_provider::catalog::is_non_chat_model(&m.id)
            })
            .cloned()
            .collect();

        let oauth_info = find_oauth_profile(spec.id).map(|prof| {
            let stored = oauth_store.get(spec.id);
            serde_json::json!({
                "supported": true,
                "profile_id": prof.provider_id,
                "label": prof.label,
                "flow": prof.flow,
                "note": prof.note,
                "connected": stored.is_some(),
                "summary": stored.map(|t| t.safe_summary()),
            })
        });
        let status = if oauth_store.get(spec.id).is_some() {
            "oauth"
        } else {
            cfg.status_label(spec)
        };
        let saved_region = saved_entry.and_then(|e| e.region.clone());
        list.push(serde_json::json!({
            "id": spec.id,
            "name": spec.name,
            "category": spec.category.label(),
            "wire": spec.wire.as_str(),
            "status": status,
            "masked_key": mask_key(&key),
            "base_url": cfg.effective_base_url(spec),
            "region": saved_region,
            "default_model": eff_model,
            "models": model_ids,
            "models_info": models_info,
            "chat_models_info": chat_models_info,
            "allowed_models": saved_entry.and_then(|e| e.allowed_models.clone()).unwrap_or_default(),
            "only_discovered": only_discovered,
            "discovered_count": disc_entry.map_or(0, Vec::len),
            "models_source": models_source,
            "endpoint_presets": endpoint_presets_for(spec.id),
            "oauth": oauth_info,
            "key_optional": spec.key_optional,
            "is_custom": false,
            "note": spec.note,
            "active": active_provider == spec.id,
        }));
    }

    // Append every additional provider from models.dev cache (330+ OpenCode catalog parity!).
    for (pid, de) in &mcat.providers {
        if seen_ids.contains(pid) || de.models.is_empty() {
            continue;
        }
        let saved = cfg.providers.get(pid);
        let has_env = !de.env_var.is_empty() && std::env::var(&de.env_var).is_ok();
        let status = if saved.is_some_and(|e| !e.api_key.is_empty()) {
            "saved"
        } else if has_env {
            "env"
        } else {
            "not set"
        };
        let def_model = saved
            .and_then(|e| e.default_model.clone())
            .or_else(|| de.models.first().map(|m| m.id.clone()))
            .unwrap_or_default();
        let model_ids: Vec<String> = de.models.iter().map(|m| m.id.clone()).collect();
        let models_info: Vec<_> = de.models.clone();
        list.push(serde_json::json!({
            "id": de.id,
            "name": de.name,
            "category": "OpenCode",
            "wire": de.wire.as_str(),
            "status": status,
            "masked_key": saved.map(|e| mask_key(&e.api_key)).unwrap_or_default(),
            "base_url": saved.and_then(|e| e.base_url.clone()).unwrap_or_else(|| de.base_url.clone()),
            "default_model": def_model,
            "models": model_ids,
            "models_info": models_info,
            "endpoint_presets": endpoint_presets_for(&de.id),
            "oauth": serde_json::Value::Null,
            "key_optional": false,
            "is_custom": false,
            "note": format!("Synced from models.dev ({} models)", de.models.len()),
            "active": active_provider == de.id,
        }));
    }

    Ok(Json(serde_json::json!({
        "active_provider": active_provider,
        "active_model": active_model,
        "active_model_info": active_model_info,
        "reasoning_effort": cfg.reasoning_effort.unwrap_or_else(|| "high".to_owned()),
        "models_dev_synced_at": mcat.synced_at_unix,
        "models_dev_provider_count": mcat.provider_count(),
        "models_dev_model_count": mcat.model_count(),
        "theme": cfg.theme.unwrap_or_else(|| "copper-graphite".to_owned()),
        "providers": list,
    })))
}

#[derive(Deserialize)]
struct ConnectProviderBody {
    id: String,
    #[serde(default)]
    api_key: String,
    base_url: Option<String>,
    default_model: Option<String>,
    region: Option<String>,
    deployment: Option<String>,
    #[serde(default)]
    allowed_models: Option<Vec<String>>,
    #[serde(default)]
    only_discovered: Option<bool>,
    #[serde(default = "default_true_web")]
    activate: bool,
}
const fn default_true_web() -> bool {
    true
}

async fn connect_provider(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ConnectProviderBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut cfg = primecortex_provider::catalog::ProvidersConfig::load(dir).unwrap_or_default();
    let cleaned_allowed = body.allowed_models.clone().map(|list| {
        let mut dedup = Vec::new();
        for raw in list {
            let t = raw.trim();
            if !t.is_empty() && !dedup.iter().any(|x| x == t) {
                dedup.push(t.to_owned());
            }
        }
        dedup
    });

    // Update existing custom provider cleanly when edited via the standard Configure modal.
    if let Some(custom) = cfg.custom_providers.get_mut(&body.id) {
        if !body.api_key.trim().is_empty() {
            custom.api_key = body.api_key.clone();
        }
        if let Some(u) = body.base_url.clone().filter(|s| !s.trim().is_empty()) {
            custom.base_url = u;
        }
        if let Some(m) = body.default_model.clone().filter(|s| !s.trim().is_empty()) {
            custom.default_model = m;
        }
        if let Some(list) = cleaned_allowed {
            custom.allowed_models = if list.is_empty() { None } else { Some(list) };
        }
        if let Some(od) = body.only_discovered {
            custom.only_discovered = od;
        }
        let cid = custom.id.clone();
        let cmodel = custom.default_model.clone();
        if body.activate {
            cfg.active_provider = Some(cid.clone());
            cfg.active_model = Some(cmodel.clone());
        }
        cfg.save(dir).map_err(|e| store_err(&e))?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": cid,
            "model": cmodel,
        })));
    }

    if let Ok(spec) = cfg.connect_provider(
        &body.id,
        body.api_key.clone(),
        body.base_url.clone().filter(|s| !s.trim().is_empty()),
        body.default_model.clone().filter(|s| !s.trim().is_empty()),
        body.activate,
    ) {
        if let Some(entry) = cfg.providers.get_mut(spec.id) {
            if let Some(r) = body.region.filter(|s| !s.trim().is_empty()) {
                entry.region = Some(r);
            }
            if let Some(d) = body.deployment.filter(|s| !s.trim().is_empty()) {
                entry.deployment = Some(d);
            }
            if let Some(list) = cleaned_allowed {
                entry.allowed_models = if list.is_empty() { None } else { Some(list) };
            }
            if let Some(od) = body.only_discovered {
                entry.only_discovered = od;
            }
        }
        cfg.save(dir).map_err(|e| store_err(&e))?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": spec.id,
            "model": cfg.effective_model(spec),
        })));
    }
    // Dynamic provider from models.dev cache: save as a custom/synced provider entry.
    let mcat = primecortex_provider::models_dev::ModelsDevCatalog::load_cached(dir);
    if let Some(de) = mcat.providers.get(&body.id) {
        let model = body
            .default_model
            .filter(|s| !s.trim().is_empty())
            .or_else(|| de.models.first().map(|m| m.id.clone()))
            .unwrap_or_else(|| "default".to_owned());
        let base_url = body
            .base_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| de.base_url.clone());
        cfg.save_custom_provider(
            primecortex_provider::catalog::CustomProviderSpec {
                id: de.id.clone(),
                name: de.name.clone(),
                wire: de.wire,
                base_url,
                api_key: body.api_key,
                default_model: model.clone(),
                enabled: true,
                allowed_models: cleaned_allowed.filter(|l| !l.is_empty()),
                only_discovered: body.only_discovered.unwrap_or(false),
            },
            body.activate,
        )
        .map_err(|e| store_err(&e))?;
        cfg.save(dir).map_err(|e| store_err(&e))?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": de.id,
            "model": model,
        })));
    }
    Err(err_json(
        StatusCode::BAD_REQUEST,
        &format!("unknown provider: {}", body.id),
    ))
}

#[derive(Deserialize)]
struct CustomProviderBody {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    wire: String,
    base_url: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    default_model: String,
}

async fn save_custom_provider(
    State(state): State<Arc<WebState>>,
    Json(body): Json<CustomProviderBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use primecortex_provider::catalog::{CustomProviderSpec, ProvidersConfig, WireKind};
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let wire = match body.wire.as_str() {
        "responses" => WireKind::Responses,
        "messages" => WireKind::Messages,
        "gemini" => WireKind::Gemini,
        "vertex" => WireKind::Vertex,
        "azure_foundry" | "foundry" | "azure" => WireKind::AzureFoundry,
        _ => WireKind::ChatCompletions,
    };
    let mut cfg = ProvidersConfig::load(dir).unwrap_or_default();
    let id = body.id.clone();
    let model = if body.default_model.trim().is_empty() {
        "default".to_owned()
    } else {
        body.default_model
    };
    cfg.save_custom_provider(
        CustomProviderSpec {
            id: body.id,
            name: body.name,
            wire,
            base_url: body.base_url,
            api_key: body.api_key,
            default_model: model.clone(),
            enabled: true,
            allowed_models: None,
            only_discovered: false,
        },
        true,
    )
    .map_err(|e| store_err(&e))?;
    cfg.save(dir).map_err(|e| store_err(&e))?;
    Ok(Json(
        serde_json::json!({"ok": true, "provider": id, "model": model}),
    ))
}

#[derive(Deserialize)]
struct UseProviderBody {
    provider: Option<String>,
    model: Option<String>,
    theme: Option<String>,
    reasoning_effort: Option<String>,
}

async fn use_provider(
    State(state): State<Arc<WebState>>,
    Json(body): Json<UseProviderBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut cfg = primecortex_provider::catalog::ProvidersConfig::load(dir).unwrap_or_default();
    if let Some(p) = body.provider.filter(|s| !s.trim().is_empty()) {
        cfg.active_provider = Some(p);
    }
    if let Some(m) = body.model.filter(|s| !s.trim().is_empty()) {
        cfg.active_model = Some(m);
    }
    if let Some(t) = body.theme.filter(|s| !s.trim().is_empty()) {
        cfg.theme = Some(t);
    }
    if let Some(re) = body.reasoning_effort.filter(|s| !s.trim().is_empty()) {
        cfg.reasoning_effort = Some(re.trim().to_ascii_lowercase());
    }
    cfg.save(dir).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "active_provider": cfg.active_provider,
        "active_model": cfg.active_model,
        "reasoning_effort": cfg.reasoning_effort,
        "theme": cfg.theme,
    })))
}

async fn sync_models_dev_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let url = std::env::var("PRIMECORTEX_MODELS_DEV_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| primecortex_provider::models_dev::MODELS_DEV_API_URL.to_owned());
    let cat = primecortex_provider::models_dev::ModelsDevCatalog::sync_from_url(&url, &dir)
        .await
        .map_err(|e| err_json(StatusCode::BAD_GATEWAY, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "providers": cat.provider_count(),
        "models": cat.model_count(),
        "synced_at_unix": cat.synced_at_unix,
    })))
}

#[derive(Deserialize)]
struct OAuthStartBody {
    provider: String,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    redirect_uri: Option<String>,
}

async fn oauth_start_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OAuthStartBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(prof) = primecortex_provider::oauth::find_oauth_profile(&body.provider) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("OAuth not configured for provider {}", body.provider),
        ));
    };
    let sess = primecortex_provider::oauth::start_pkce_session(
        prof,
        body.client_id.as_deref(),
        body.redirect_uri.as_deref(),
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let auth_url = sess.authorize_url.clone();
    let state_param = sess.state.clone();
    let redirect = sess.redirect_uri.clone();
    state
        .pending_oauth
        .lock()
        .await
        .insert(prof.provider_id.to_owned(), sess);
    Ok(Json(serde_json::json!({
        "provider": prof.provider_id,
        "label": prof.label,
        "authorize_url": auth_url,
        "redirect_uri": redirect,
        "state": state_param,
        "note": prof.note,
    })))
}

#[derive(Deserialize)]
struct OAuthExchangeBody {
    provider: String,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
}

async fn oauth_exchange_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OAuthExchangeBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let Some(prof) = primecortex_provider::oauth::find_oauth_profile(&body.provider) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("OAuth not configured for provider {}", body.provider),
        ));
    };
    let token = if let Some(direct) = body.access_token.filter(|s| !s.trim().is_empty()) {
        primecortex_provider::oauth::StoredOAuthToken {
            access_token: direct.trim().to_owned(),
            refresh_token: body.refresh_token.filter(|s| !s.trim().is_empty()),
            token_type: "Bearer".into(),
            expires_at_unix: None,
            account_hint: Some("imported".into()),
            token_url: Some(prof.token_url.to_owned()),
            client_id: body.client_id,
        }
    } else {
        let code = body
            .code
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "code or access_token required"))?;
        let sess = state
            .pending_oauth
            .lock()
            .await
            .remove(prof.provider_id)
            .ok_or_else(|| {
                err_json(
                    StatusCode::BAD_REQUEST,
                    "no pending PKCE session; click Start OAuth first",
                )
            })?;
        primecortex_provider::oauth::exchange_pkce_code(
            prof,
            &sess,
            &code,
            body.client_id.as_deref(),
            None,
        )
        .await
        .map_err(|e| err_json(StatusCode::BAD_GATEWAY, &e.to_string()))?
    };
    let mut store = primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
    let summary = token.safe_summary();
    store
        .upsert(prof.provider_id, token, &dir)
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "provider": prof.provider_id,
        "oauth": summary,
    })))
}

async fn oauth_disconnect_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let mut store = primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
    let removed = store.remove(&id, &dir).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "ok": true, "removed": removed })))
}

async fn a2a_agent_card(State(_state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let base = std::env::var("PRIMECORTEX_PUBLIC_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8765".to_owned());
    let card = primecortex_a2a::AgentCard::primecortex_default(&base);
    Json(serde_json::to_value(card).unwrap_or_default())
}

struct WebA2aExecutor {
    state: Arc<WebState>,
}

#[async_trait::async_trait]
impl primecortex_a2a::A2aTaskExecutor for WebA2aExecutor {
    async fn execute(&self, _task_id: &str, prompt: &str) -> primecortex_types::Result<String> {
        let mut history = Vec::new();
        let (tx, mut rx) = mpsc::channel(64);
        let sid = SessionId::new_v4();
        let runner = Arc::clone(&self.state.runner);
        let approvals = Arc::clone(&self.state.approvals);
        let cwd = self.state.cwd.clone();
        let prompt_s = prompt.to_owned();
        let collect_handle = tokio::spawn(async move {
            let mut text = String::new();
            while let Some(ev) = rx.recv().await {
                if let TurnUiEvent::TextDelta(t) = ev {
                    text.push_str(&t);
                }
            }
            text
        });
        let res = runner
            .run_turn(sid, &mut history, prompt_s, tx, approvals, &cwd, false)
            .await;
        let streamed = collect_handle.await.unwrap_or_default();
        match res {
            Ok(_) => Ok(streamed),
            Err(e) => Err(primecortex_types::PrimeCortexError::Tool(e)),
        }
    }
}

async fn a2a_rpc_handler(
    State(state): State<Arc<WebState>>,
    Json(req): Json<primecortex_a2a::JsonRpcRequest>,
) -> Json<primecortex_a2a::JsonRpcResponse> {
    let exec = WebA2aExecutor {
        state: Arc::clone(&state),
    };
    Json(state.a2a.handle(req, &exec).await)
}

fn vault_dir_for(state: &WebState) -> std::path::PathBuf {
    std::env::var("PRIMECORTEX_VAULT_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| web_data_dir(state).join("vault"))
}

async fn list_vault_notes_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let mut notes: Vec<serde_json::Value> = db
        .list_keys()
        .iter()
        .filter_map(|k| db.get(k))
        .map(|d| {
            serde_json::json!({
                "key": d.key,
                "title": d.title,
                "category": d.category,
                "tags": d.tags,
                "body": d.body,
                "updated_at": d.updated_at,
            })
        })
        .collect();
    notes.sort_by(|a, b| b["updated_at"].as_str().cmp(&a["updated_at"].as_str()));
    Ok(Json(serde_json::json!({
        "root": vault_dir.to_string_lossy(),
        "doc_count": db.doc_count(),
        "edge_count": db.edge_count(),
        "keys": db.list_keys(),
        "notes": notes,
        "edges": db.all_edges(),
        "head": vcs.head(),
        "git_remote": vcs.git_remote_url(),
        "recent_commits": vcs.log(15),
    })))
}

#[derive(Deserialize)]
struct SaveVaultEdgeBody {
    from: String,
    relation: String,
    to: String,
}

async fn save_vault_edge_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SaveVaultEdgeBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if body.from.trim().is_empty() || body.relation.trim().is_empty() || body.to.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "from, relation, and to are required",
        ));
    }
    let vault_dir = vault_dir_for(&state);
    let mut db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let edge = db
        .add_edge(body.from.trim(), body.relation.trim(), body.to.trim())
        .map_err(|e| store_err(&e))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let instance =
        std::env::var("PRIMECORTEX_INSTANCE_ID").unwrap_or_else(|_| "primecortex-web".to_owned());
    let commit = vcs
        .commit(
            &instance,
            &format!("vault.link {} -{}-> {}", edge.from, edge.relation, edge.to),
        )
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "edge": edge,
        "commit": commit.sha,
    })))
}

#[derive(Deserialize)]
struct SaveVaultNoteBody {
    key: String,
    title: String,
    #[serde(default = "default_vault_cat")]
    category: String,
    body: String,
    #[serde(default)]
    tags: Vec<String>,
}
fn default_vault_cat() -> String {
    "infra".to_owned()
}

async fn save_vault_note_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SaveVaultNoteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if body.key.trim().is_empty() || body.body.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "key and body are required",
        ));
    }
    let vault_dir = vault_dir_for(&state);
    let mut db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let instance =
        std::env::var("PRIMECORTEX_INSTANCE_ID").unwrap_or_else(|_| "primecortex-web".to_owned());
    let doc = db
        .put_note(
            body.key.trim(),
            body.title.trim(),
            body.category.trim(),
            &body.body,
            body.tags,
            &instance,
        )
        .map_err(|e| store_err(&e))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let commit = vcs
        .commit(&instance, &format!("vault.note {}", doc.key))
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "key": doc.key,
        "commit": commit.sha,
    })))
}

#[derive(Deserialize)]
struct VaultSearchQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    category: Option<String>,
}

async fn search_vault_handler(
    State(state): State<Arc<WebState>>,
    Query(query): Query<VaultSearchQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let db = primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| store_err(&e))?;
    let hits = db.search(&query.q, query.category.as_deref(), 20);
    let results: Vec<serde_json::Value> = hits
        .into_iter()
        .map(|h| {
            serde_json::json!({
                "key": h.doc.key,
                "title": h.doc.title,
                "category": h.doc.category,
                "tags": h.doc.tags,
                "body": h.doc.body,
                "score": h.score,
                "updated_at": h.doc.updated_at,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "hits": results })))
}

#[derive(Deserialize)]
struct AttachVaultRemoteBody {
    remote_url: String,
    #[serde(default)]
    branch: Option<String>,
}

async fn attach_vault_remote_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<AttachVaultRemoteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let url = vcs
        .attach_git_remote(&body.remote_url, body.branch.as_deref())
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "git_remote": url })))
}

async fn sync_vault_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let vault_dir = vault_dir_for(&state);
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| store_err(&e))?;
    let report = vcs
        .sync_with_git_remote("sync primecortex shared vault")
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::to_value(report).unwrap_or_default()))
}

async fn list_terminal_sessions_handler()
-> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let sessions = primecortex_tools::web_list_sessions().map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "sessions": sessions })))
}

#[derive(Deserialize)]
struct OpenTerminalBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

async fn open_terminal_session_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OpenTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = body
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("term-{}", &uuid::Uuid::new_v4().to_string()[..6]));
    let info = primecortex_tools::web_open_session(
        std::path::Path::new(&state.cwd),
        &id,
        body.cwd.as_deref(),
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "session": info })))
}

#[derive(Deserialize)]
struct WriteTerminalBody {
    id: String,
    input: String,
}

async fn write_terminal_session_handler(
    Json(body): Json<WriteTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let bytes = primecortex_tools::web_write_session(&body.id, &body.input)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "bytes": bytes })))
}

#[derive(Deserialize)]
struct ReadTerminalBody {
    id: String,
    #[serde(default = "default_term_wait")]
    wait_ms: u64,
}
const fn default_term_wait() -> u64 {
    250
}

async fn read_terminal_session_handler(
    Json(body): Json<ReadTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let (output, alive, exit_code) = primecortex_tools::web_read_session(&body.id, body.wait_ms)
        .await
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "output": output,
        "alive": alive,
        "exit_code": exit_code,
    })))
}

#[derive(Deserialize)]
struct ResizeTerminalBody {
    id: String,
    cols: u16,
    rows: u16,
}

async fn resize_terminal_session_handler(
    Json(body): Json<ResizeTerminalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_resize_session(&body.id, body.cols, body.rows)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn ws_terminal_handler(
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    validate_ws_origin(&headers)?;
    let (initial, mut rx) = primecortex_tools::web_subscribe_session(&id)
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::Message;
        use futures::{SinkExt, StreamExt};
        let (mut sender, mut receiver) = socket.split();
        if !initial.is_empty() {
            let payload = serde_json::json!({ "type": "snapshot", "data": initial }).to_string();
            let _ = sender.send(Message::Text(payload.into())).await;
        }
        let send_task = tokio::spawn(async move {
            while let Ok(chunk) = rx.recv().await {
                let payload = serde_json::json!({ "type": "output", "data": chunk }).to_string();
                if sender.send(Message::Text(payload.into())).await.is_err() {
                    break;
                }
            }
        });
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(txt) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                        match val.get("type").and_then(|v| v.as_str()) {
                            Some("input") => {
                                if let Some(data) = val.get("data").and_then(|v| v.as_str()) {
                                    let _ = primecortex_tools::web_write_session(&id, data);
                                }
                            }
                            Some("resize") => {
                                if let (Some(c), Some(r)) = (
                                    val.get("cols").and_then(|v| v.as_u64()),
                                    val.get("rows").and_then(|v| v.as_u64()),
                                ) {
                                    let _ = primecortex_tools::web_resize_session(
                                        &id,
                                        u16::try_from(c).unwrap_or(120),
                                        u16::try_from(r).unwrap_or(30),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        send_task.abort();
    }))
}

async fn kill_terminal_session_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let killed = primecortex_tools::web_kill_session(&id)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "killed": killed })))
}

async fn list_browser_sessions_handler() -> Json<serde_json::Value> {
    let chromium = primecortex_tools::web_browser_available();
    let sessions = primecortex_tools::web_browser_list().await;
    Json(serde_json::json!({
        "available": chromium.is_some(),
        "chromium_path": chromium,
        "sessions": sessions,
    }))
}

#[derive(Deserialize)]
struct OpenBrowserBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default = "default_bw")]
    width: u32,
    #[serde(default = "default_bh")]
    height: u32,
}
const fn default_bw() -> u32 {
    1280
}
const fn default_bh() -> u32 {
    800
}

async fn open_browser_session_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OpenBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = body
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "shared".to_owned());
    let profile_dir = web_data_dir(&state).join("browser-profile").join(&id);
    let info = primecortex_tools::web_browser_open(
        &id,
        body.url.as_deref(),
        Some(&profile_dir),
        body.width,
        body.height,
    )
    .await
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "session": info })))
}

#[derive(Deserialize)]
struct NavigateBrowserBody {
    id: String,
    url: String,
}

async fn navigate_browser_handler(
    Json(body): Json<NavigateBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let frame = primecortex_tools::web_browser_navigate(&body.id, &body.url)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "frame": frame })))
}

#[derive(Deserialize)]
struct ActionBrowserBody {
    id: String,
    action: String,
}

async fn action_browser_handler(
    Json(body): Json<ActionBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let frame = primecortex_tools::web_browser_action(&body.id, &body.action)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "frame": frame })))
}

async fn frame_browser_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let frame = primecortex_tools::web_browser_frame(&id)
        .await
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "frame": frame })))
}

#[derive(Deserialize)]
struct MouseBrowserBody {
    id: String,
    kind: String,
    x: f64,
    y: f64,
    #[serde(default = "default_mouse_btn")]
    button: String,
    #[serde(default = "default_click_cnt")]
    click_count: u32,
    #[serde(default)]
    delta_x: f64,
    #[serde(default)]
    delta_y: f64,
}
fn default_mouse_btn() -> String {
    "left".to_owned()
}
const fn default_click_cnt() -> u32 {
    1
}

async fn mouse_browser_handler(
    Json(body): Json<MouseBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_browser_mouse(
        &body.id,
        &body.kind,
        body.x,
        body.y,
        &body.button,
        body.click_count,
        body.delta_x,
        body.delta_y,
    )
    .await
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
struct KeyBrowserBody {
    id: String,
    kind: String,
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    modifiers: u32,
}

async fn key_browser_handler(
    Json(body): Json<KeyBrowserBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_browser_key(
        &body.id,
        &body.kind,
        body.key.as_deref(),
        body.code.as_deref(),
        body.text.as_deref(),
        body.modifiers,
    )
    .await
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn ws_browser_handler(
    AxPath(id): AxPath<String>,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    validate_ws_origin(&headers)?;
    // Subscribe to the 60-FPS compositor screencast + live metadata + agent cursor stream.
    let (mut frame_rx, mut meta_rx, mut cursor_rx) =
        primecortex_tools::web_browser_subscribe_stream(&id)
            .await
            .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    Ok(ws.on_upgrade(move |socket| async move {
        use axum::extract::ws::Message;
        use futures::{SinkExt, StreamExt};
        let (mut sender, mut receiver) = socket.split();
        let (ui_cursor_tx, mut ui_cursor_rx) = tokio::sync::mpsc::channel::<String>(8);
        let send_task = tokio::spawn(async move {
            // Immediately push current metadata & latest cached frame (if any) on connect.
            let initial_meta = meta_rx.borrow().clone();
            let meta_json = serde_json::json!({ "type": "meta", "meta": initial_meta }).to_string();
            if sender.send(Message::Text(meta_json.into())).await.is_err() {
                return;
            }
            let initial_pkt = frame_rx.borrow().clone();
            if let Some(pkt) = initial_pkt
                && sender
                    .send(Message::Binary(pkt.jpeg.clone().into()))
                    .await
                    .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    changed = frame_rx.changed() => {
                        if changed.is_err() { break; }
                        let maybe_pkt = frame_rx.borrow_and_update().clone();
                        if let Some(pkt) = maybe_pkt
                            && sender.send(Message::Binary(pkt.jpeg.clone().into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Some(css_cursor) = ui_cursor_rx.recv() => {
                        let payload = serde_json::json!({ "type": "ui_cursor", "cursor": css_cursor }).to_string();
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    changed = meta_rx.changed() => {
                        if changed.is_err() { break; }
                        let meta = meta_rx.borrow_and_update().clone();
                        let payload = serde_json::json!({ "type": "meta", "meta": meta }).to_string();
                        if sender.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    ev = cursor_rx.recv() => {
                        match ev {
                            Ok(c) => {
                                let payload = serde_json::json!({ "type": "cursor", "cursor": c }).to_string();
                                if sender.send(Message::Text(payload.into())).await.is_err() {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        let mut last_cursor_probe = tokio::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap_or_else(tokio::time::Instant::now);
        let last_css_cursor = Arc::new(tokio::sync::Mutex::new(String::from("default")));
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(txt) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) {
                        match val.get("type").and_then(|v| v.as_str()) {
                            Some("resize") => {
                                let w = u32::try_from(val["width"].as_u64().unwrap_or(1280))
                                    .unwrap_or(1280);
                                let h = u32::try_from(val["height"].as_u64().unwrap_or(800))
                                    .unwrap_or(800);
                                let dpr = val["dpr"].as_f64().unwrap_or(1.5);
                                let _ = primecortex_tools::web_browser_resize_dpr(&id, w, h, dpr)
                                    .await;
                            }
                            Some("mouse") => {
                                let kind = val["kind"].as_str().unwrap_or("mouseMoved");
                                let x = val["x"].as_f64().unwrap_or(0.0);
                                let y = val["y"].as_f64().unwrap_or(0.0);
                                let btn = val["button"].as_str().unwrap_or("none");
                                let buttons =
                                    u32::try_from(val["buttons"].as_u64().unwrap_or(0))
                                        .unwrap_or(0);
                                let cnt = u32::try_from(val["click_count"].as_u64().unwrap_or(1))
                                    .unwrap_or(1);
                                let dx = val["delta_x"].as_f64().unwrap_or(0.0);
                                let dy = val["delta_y"].as_f64().unwrap_or(0.0);
                                let mods = u32::try_from(val["modifiers"].as_u64().unwrap_or(0))
                                    .unwrap_or(0);
                                let _ = primecortex_tools::web_browser_mouse_fast(
                                    &id, kind, x, y, btn, buttons, cnt, dx, dy, mods,
                                )
                                .await;
                                // Non-blocking hover cursor detection (~16 Hz max) so links/inputs show native pointer/I-beam.
                                if kind == "mouseMoved"
                                    && buttons == 0
                                    && last_cursor_probe.elapsed()
                                        >= std::time::Duration::from_millis(60)
                                {
                                    last_cursor_probe = tokio::time::Instant::now();
                                    let id_probe = id.clone();
                                    let tx_probe = ui_cursor_tx.clone();
                                    let prev_cur = Arc::clone(&last_css_cursor);
                                    tokio::spawn(async move {
                                        if let Ok(cur) =
                                            primecortex_tools::web_browser_cursor_at(&id_probe, x, y)
                                                .await
                                        {
                                            let mut guard = prev_cur.lock().await;
                                            if *guard != cur {
                                                *guard = cur.clone();
                                                let _ = tx_probe.try_send(cur);
                                            }
                                        }
                                    });
                                }
                            }
                            Some("key") => {
                                let kind = val["kind"].as_str().unwrap_or("keyDown");
                                let key = val["key"].as_str();
                                let code = val["code"].as_str();
                                let text = val["text"].as_str();
                                let key_code =
                                    u32::try_from(val["key_code"].as_u64().unwrap_or(0))
                                        .unwrap_or(0);
                                let mods = u32::try_from(val["modifiers"].as_u64().unwrap_or(0))
                                    .unwrap_or(0);
                                let _ = primecortex_tools::web_browser_key_fast(
                                    &id, kind, key, code, text, key_code, mods,
                                )
                                .await;
                            }
                            Some("insert_text") => {
                                if let Some(t) = val["text"].as_str() {
                                    let _ = primecortex_tools::web_browser_key_fast(
                                        &id,
                                        "insert_text",
                                        None,
                                        None,
                                        Some(t),
                                        0,
                                        0,
                                    )
                                    .await;
                                }
                            }
                            Some("navigate") => {
                                if let Some(u) = val["url"].as_str() {
                                    let _ = primecortex_tools::web_browser_navigate(&id, u).await;
                                }
                            }
                            Some("action") => {
                                if let Some(a) = val["action"].as_str() {
                                    let _ = primecortex_tools::web_browser_action(&id, a).await;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        send_task.abort();
    }))
}

async fn close_browser_session_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let closed = primecortex_tools::web_browser_close(&id)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "closed": closed })))
}

async fn list_browser_tabs_handler(
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_tabs(&id)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

fn default_browser_id() -> String {
    "shared".to_owned()
}

#[derive(Deserialize)]
struct NewBrowserTabReq {
    #[serde(default = "default_browser_id")]
    id: String,
    #[serde(default)]
    url: Option<String>,
}

async fn new_browser_tab_handler(
    Json(body): Json<NewBrowserTabReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_new_tab(&body.id, body.url.as_deref())
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

#[derive(Deserialize)]
struct BrowserTabIdReq {
    #[serde(default = "default_browser_id")]
    id: String,
    target_id: String,
}

async fn switch_browser_tab_handler(
    Json(body): Json<BrowserTabIdReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_switch_tab(&body.id, &body.target_id)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

async fn close_browser_tab_handler(
    Json(body): Json<BrowserTabIdReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let tabs = primecortex_tools::web_browser_close_tab(&body.id, &body.target_id)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "tabs": tabs })))
}

async fn get_harness_config_handler(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    let cfg = primecortex_tools::HarnessConfig::load(&dir);
    Json(serde_json::json!({
        "config": cfg,
        "supported_languages": primecortex_tools::SUPPORTED_LANGUAGES,
        "supported_themes": primecortex_tools::SUPPORTED_THEMES,
    }))
}

#[derive(Deserialize)]
struct SetHarnessConfigReq {
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    custom_instructions: Option<String>,
    #[serde(default)]
    default_split_tab: Option<String>,
}

async fn set_harness_config_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SetHarnessConfigReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::HarnessConfig::load(&dir);
    if let Some(l) = body.language {
        let low = l.trim().to_ascii_lowercase();
        if primecortex_tools::SUPPORTED_LANGUAGES.contains(&low.as_str()) {
            cfg.language = low;
        }
    }
    if let Some(t) = body.theme {
        let low = t.trim().to_ascii_lowercase();
        if primecortex_tools::SUPPORTED_THEMES.contains(&low.as_str()) {
            cfg.theme = low;
        }
    }
    if let Some(inst) = body.custom_instructions {
        cfg.custom_instructions = inst;
    }
    if let Some(tab) = body.default_split_tab {
        cfg.default_split_tab = tab.trim().to_ascii_lowercase();
    }
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "config": cfg })))
}

async fn get_approval_mode_handler(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "mode": state.approvals.mode().as_str(),
    }))
}

#[derive(Deserialize)]
struct SetApprovalModeRequest {
    mode: String,
}

async fn set_approval_mode_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SetApprovalModeRequest>,
) -> Json<serde_json::Value> {
    let parsed = ApprovalMode::from_str_lossy(&body.mode);
    state.approvals.set_mode(parsed);
    if parsed == ApprovalMode::FullAuto {
        state.approvals.approve_all_pending();
    }
    if let Some(ref dir) = state.data_dir {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join("approval-mode.txt"), parsed.as_str());
    }
    Json(serde_json::json!({
        "ok": true,
        "mode": parsed.as_str(),
    }))
}

async fn list_native_plugins_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    let cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let plugins = cfg.views_with_oauth(Some(&dir));
    let oauth_families = primecortex_tools::list_oauth_family_views(&dir);
    let enabled_count = plugins.iter().filter(|p| p.enabled).count();
    Json(serde_json::json!({
        "plugins": plugins,
        "oauth_families": oauth_families,
        "enabled_count": enabled_count,
    }))
}

async fn list_plugin_oauth_families_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    Json(serde_json::json!({
        "families": primecortex_tools::list_oauth_family_views(&dir),
    }))
}

#[derive(Deserialize)]
struct SaveOAuthAppBody {
    client_id: String,
    #[serde(default)]
    client_secret: String,
    #[serde(default)]
    scopes: Option<String>,
}

async fn save_plugin_oauth_app_handler(
    State(state): State<Arc<WebState>>,
    AxPath(family): AxPath<String>,
    Json(body): Json<SaveOAuthAppBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(spec) = primecortex_tools::oauth_family_for(&family) else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown OAuth provider family '{family}'"),
        ));
    };
    let cid = body.client_id.trim();
    if cid.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "client_id is required"));
    }
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::OAuthAppsConfig::load(&dir);
    let existing = cfg.apps.get(spec.family).cloned().unwrap_or_default();
    let secret = if body.client_secret.trim().is_empty() {
        existing.client_secret
    } else {
        body.client_secret.trim().to_owned()
    };
    cfg.apps.insert(
        spec.family.to_owned(),
        primecortex_tools::OAuthAppCreds {
            client_id: cid.to_owned(),
            client_secret: secret,
            scopes: body.scopes.filter(|s| !s.trim().is_empty()),
            custom_authorize_url: existing.custom_authorize_url,
            custom_token_url: existing.custom_token_url,
        },
    );
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "family": spec.family,
        "display_name": spec.display_name,
    })))
}

#[derive(Deserialize, Default)]
struct StartOAuthBody {
    #[serde(default)]
    origin: Option<String>,
    #[serde(default = "default_true_oauth")]
    connect_family: bool,
}

fn default_true_oauth() -> bool {
    true
}

async fn start_plugin_oauth_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<StartOAuthBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(spec) = primecortex_tools::oauth_family_for(&id) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("'{id}' does not support OAuth 2.0 login"),
        ));
    };
    let origin = body
        .origin
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(|s| s.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| {
            let host = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("127.0.0.1:8765");
            let proto = headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("http");
            format!("{proto}://{host}")
        });
    let redirect_uri = format!("{origin}/api/plugins/oauth/callback");
    let dir = web_data_dir(&state);

    let first_attempt =
        state
            .plugin_oauth
            .start_flow(&dir, &id, &redirect_uri, body.connect_family);

    let flow_res = match first_attempt {
        Err(ref e)
            if e.to_string().contains("OAUTH_APP_NOT_CONFIGURED:")
                && primecortex_tools::dcr_resource_url_for(spec.family).is_some() =>
        {
            // Zero-config OAuth 2.1 Dynamic Client Registration (RFC 9728 + RFC 8414 + RFC 7591)
            match primecortex_tools::try_dynamic_client_registration(&dir, spec, &redirect_uri)
                .await
            {
                Ok(_) => {
                    state
                        .plugin_oauth
                        .start_flow(&dir, &id, &redirect_uri, body.connect_family)
                }
                Err(_) => first_attempt,
            }
        }
        other => other,
    };

    match flow_res {
        Ok(res) => Ok(Json(serde_json::json!({
            "ok": true,
            "auth_url": res.auth_url,
            "family": res.family,
            "display_name": res.display_name,
            "redirect_uri": res.redirect_uri,
            "target_plugins": res.target_plugins,
        }))),
        Err(e) if e.to_string().contains("OAUTH_APP_NOT_CONFIGURED:") => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "needs_app_config": true,
                "family": spec.family,
                "display_name": spec.display_name,
                "button_label": spec.button_label,
                "console_url": spec.console_url,
                "env_prefix": spec.env_prefix,
                "redirect_uri": redirect_uri,
                "plugin_ids": spec.plugin_ids,
                "error": format!("Einmalige OAuth-App-Konfiguration für {} erforderlich.", spec.display_name),
            })),
        )),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e.to_string())),
    }
}

#[derive(Deserialize)]
struct OAuthCallbackQuery {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

async fn plugin_oauth_callback_handler(
    State(state): State<Arc<WebState>>,
    Query(q): Query<OAuthCallbackQuery>,
) -> Response {
    let dir = web_data_dir(&state);
    let outcome: Result<primecortex_tools::OAuthCompleteResult, String> = if let Some(err) = q.error
    {
        Err(format!(
            "{err}: {}",
            q.error_description.unwrap_or_default()
        ))
    } else if let (Some(st), Some(code)) = (q.state.as_deref(), q.code.as_deref()) {
        state
            .plugin_oauth
            .complete_callback(&dir, st, code)
            .await
            .map_err(|e| e.to_string())
    } else {
        Err("Missing `code` or `state` query parameter in OAuth callback.".into())
    };

    let (title, msg, payload_json, ok) = match outcome {
        Ok(res) => {
            let cnt = res.connected_plugins.len();
            let payload = serde_json::json!({
                "type": "primecortex-oauth-done",
                "ok": true,
                "family": res.family,
                "display_name": res.display_name,
                "connected_plugins": res.connected_plugins,
                "has_refresh_token": res.has_refresh_token,
            });
            (
                format!("{} verbunden!", res.display_name),
                format!(
                    "{cnt} Plugin(s) erfolgreich per OAuth 2.0 verbunden{}. Dieses Fenster schließt sich automatisch.",
                    if res.has_refresh_token {
                        " (Auto-Refresh aktiv)"
                    } else {
                        ""
                    }
                ),
                payload.to_string(),
                true,
            )
        }
        Err(e) => {
            let payload = serde_json::json!({
                "type": "primecortex-oauth-done",
                "ok": false,
                "error": e,
            });
            (
                "OAuth-Anmeldung fehlgeschlagen".to_owned(),
                e,
                payload.to_string(),
                false,
            )
        }
    };
    let safe_title = title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let safe_msg = msg
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let accent = if ok { "#3fb950" } else { "#f87171" };
    let html = format!(
        r#"<!doctype html><html lang="de"><head><meta charset="utf-8"><title>{safe_title}</title>
<style>body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0f0f11;color:#f2f2f5;font-family:Inter,system-ui,sans-serif;padding:24px;}}
.card{{max-width:440px;width:100%;background:#17171b;border:1px solid #2b2b33;border-radius:14px;padding:24px;text-align:center;box-shadow:0 20px 50px rgba(0,0,0,0.45);}}
.dot{{width:42px;height:42px;border-radius:999px;background:{accent}22;color:{accent};display:inline-flex;align-items:center;justify-content:center;font-size:20px;font-weight:700;margin-bottom:12px;}}
h1{{margin:0 0 8px;font-size:18px;}}p{{margin:0;color:#a1a1aa;font-size:13.5px;line-height:1.5;}}</style></head>
<body><div class="card"><div class="dot">{icon}</div><h1>{safe_title}</h1><p>{safe_msg}</p></div>
<script>try{{if(window.opener){{window.opener.postMessage({payload_json},"*");}}}}catch(e){{}}{auto_close}</script></body></html>"#,
        icon = if ok { "✓" } else { "!" },
        auto_close = if ok {
            "setTimeout(()=>window.close(),1200);"
        } else {
            ""
        },
    );
    Response::builder()
        .status(if ok {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        })
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(html))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[derive(Deserialize)]
struct UpdateNativePluginRequest {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    settings: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    disconnect: bool,
}

async fn update_native_plugin_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<UpdateNativePluginRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let entry = cfg.plugins.entry(id.clone()).or_default();
    if let Some(en) = body.enabled {
        entry.enabled = en;
    }
    if body.disconnect {
        entry.settings.clear();
        entry.account = None;
    } else {
        for (k, v) in body.settings {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                entry.settings.remove(&k);
            } else {
                entry.settings.insert(k, trimmed.to_owned());
            }
        }
        // When a GitHub token is saved, verify against api.github.com if non-test token
        if id == "github"
            && let Some(tok) = entry.settings.get("token").cloned()
        {
            match primecortex_tools::verify_github_token(&tok).await {
                Ok(login) => {
                    entry.account = Some(login);
                }
                Err(e) => {
                    // Keep token saved if offline, report honest warning
                    entry.account = Some(format!("unverified ({e})"));
                }
            }
        }
    }
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let views = cfg.views();
    let view = views.into_iter().find(|v| v.id == id);
    Ok(Json(serde_json::json!({
        "ok": true,
        "plugin": view,
    })))
}

#[derive(Deserialize)]
struct GithubDeviceStartReq {
    #[serde(default)]
    client_id: String,
}

async fn github_device_start_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<GithubDeviceStartReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let cid = if body.client_id.trim().is_empty() {
        cfg.get_setting("github", "oauth_client_id")
            .unwrap_or_default()
    } else {
        body.client_id.trim().to_owned()
    };
    let start = primecortex_tools::start_github_device_flow(&cid)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "device": start })))
}

#[derive(Deserialize)]
struct GithubDevicePollReq {
    client_id: String,
    device_code: String,
}

async fn github_device_poll_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<GithubDevicePollReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let token = primecortex_tools::poll_github_device_flow(&body.client_id, &body.device_code)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let Some(tok) = token else {
        return Ok(Json(serde_json::json!({ "ok": true, "pending": true })));
    };
    let login = primecortex_tools::verify_github_token(&tok)
        .await
        .unwrap_or_else(|_| "authenticated".into());
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let entry = cfg.plugins.entry("github".into()).or_default();
    entry.enabled = true;
    entry.settings.insert("token".into(), tok);
    entry
        .settings
        .insert("oauth_client_id".into(), body.client_id.trim().to_owned());
    entry.account = Some(login.clone());
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(
        serde_json::json!({ "ok": true, "pending": false, "account": login }),
    ))
}

async fn list_canvas_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "artifacts": primecortex_tools::list_canvas_artifacts(),
    }))
}

#[derive(Deserialize)]
struct UpsertCanvasReq {
    title: String,
    #[serde(default = "default_canvas_kind")]
    kind: String,
    html: String,
}

fn default_canvas_kind() -> String {
    "page".to_owned()
}

async fn upsert_canvas_handler(Json(body): Json<UpsertCanvasReq>) -> Json<serde_json::Value> {
    let art = primecortex_tools::upsert_canvas_artifact(&body.title, &body.kind, &body.html);
    Json(serde_json::json!({ "ok": true, "artifact": art }))
}

async fn fetch_provider_models(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let cfg = state
        .data_dir
        .as_deref()
        .and_then(|d| primecortex_provider::catalog::ProvidersConfig::load(d).ok())
        .unwrap_or_default();
    let models = cfg.fetch_models_for(&id).await.map_err(|e| store_err(&e))?;
    Ok(Json(
        serde_json::json!({ "provider": id, "models": models }),
    ))
}

async fn workspace_files_handler(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let root = std::path::Path::new(&state.cwd);
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, ".git" | "target" | "node_modules" | ".venv" | "dist") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(root) {
                files.push(rel.to_string_lossy().into_owned());
                if files.len() >= 500 {
                    break;
                }
            }
        }
        if files.len() >= 500 {
            break;
        }
    }
    files.sort();
    let git_status = std::process::Command::new("git")
        .args(["status", "-s"])
        .current_dir(root)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    Json(serde_json::json!({ "cwd": state.cwd, "files": files, "git_status": git_status }))
}

#[derive(Deserialize)]
struct WorkspaceFileQuery {
    path: String,
}

async fn read_workspace_file(
    State(state): State<Arc<WebState>>,
    Query(q): Query<WorkspaceFileQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let root = std::fs::canonicalize(&state.cwd)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let target = std::fs::canonicalize(root.join(&q.path))
        .map_err(|_| err_json(StatusCode::NOT_FOUND, "file not found"))?;
    if !target.starts_with(&root) {
        return Err(err_json(StatusCode::FORBIDDEN, "path escapes workspace"));
    }
    let bytes = std::fs::read(&target)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let truncated = bytes.len() > 65_536;
    let content = String::from_utf8_lossy(&bytes[..bytes.len().min(65_536)]).into_owned();
    Ok(Json(serde_json::json!({
        "path": q.path,
        "content": content,
        "truncated": truncated,
    })))
}

async fn workspace_diff_handler(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let root = std::path::Path::new(&state.cwd);
    let out = std::process::Command::new("git")
        .args(["diff", "HEAD"])
        .current_dir(root)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let capped: String = out.chars().take(65_536).collect();
    Json(serde_json::json!({ "diff": capped }))
}

#[derive(Deserialize)]
struct MemoryGraphQuery {
    id: Option<String>,
}

async fn get_memory_graph(
    State(state): State<Arc<WebState>>,
    Query(q): Query<MemoryGraphQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Ok(Json(serde_json::json!({ "nodes": [], "relations": [] })));
    };
    let guard = mem
        .lock()
        .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
    let nodes = guard
        .recent_entries(40)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let mut relations = Vec::new();
    let targets: Vec<String> = if let Some(id) = q.id.filter(|s| !s.trim().is_empty()) {
        vec![id]
    } else {
        nodes.iter().take(15).map(|n| n.id.to_string()).collect()
    };
    for nid in targets {
        if let Ok(rels) = guard.relations_of(&nid) {
            for r in rels {
                relations.push(serde_json::json!({
                    "from_id": r.entry_id,
                    "to_id": r.target_id,
                    "kind": r.relation.as_str(),
                    "weight": r.weight,
                }));
            }
        }
    }
    let node_rows: Vec<serde_json::Value> = nodes
        .into_iter()
        .map(|n| {
            serde_json::json!({
                "id": n.id,
                "kind": format!("{:?}", n.kind).to_lowercase(),
                "text": n.text,
                "confidence": n.confidence,
            })
        })
        .collect();
    Ok(Json(
        serde_json::json!({ "nodes": node_rows, "relations": relations }),
    ))
}

#[derive(Deserialize)]
struct MemoryLinkBody {
    from_id: String,
    to_id: String,
    #[serde(default = "default_supports")]
    kind: String,
    #[serde(default = "default_weight")]
    weight: f32,
}
fn default_supports() -> String {
    "supports".to_owned()
}
const fn default_weight() -> f32 {
    1.0
}

async fn link_memory_nodes(
    State(state): State<Arc<WebState>>,
    Json(body): Json<MemoryLinkBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "memory store not attached",
        ));
    };
    let kind = primecortex_memory::RelationKind::from_str_lossy(&body.kind);
    let guard = mem
        .lock()
        .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
    guard
        .add_relation(&body.from_id, kind, &body.to_id, body.weight)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn list_skills_catalog() -> Json<serde_json::Value> {
    let cat: Vec<serde_json::Value> = primecortex_skills::SkillRegistry::curated_catalog()
        .iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "description": s.description,
                "when_to_use": s.when_to_use,
            })
        })
        .collect();
    Json(serde_json::json!({ "catalog": cat }))
}

#[derive(Deserialize)]
struct InstallSkillBody {
    name: String,
}

async fn install_skill_template(
    State(state): State<Arc<WebState>>,
    Json(body): Json<InstallSkillBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.skills_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "skills_dir not attached",
        ));
    };
    let tpl = primecortex_skills::SkillRegistry::curated_catalog()
        .iter()
        .find(|s| s.name == body.name)
        .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "skill template not found"))?;
    let _ = std::fs::create_dir_all(dir);
    let mut reg = primecortex_skills::SkillRegistry::load_dir(dir).unwrap_or_default();
    let wtu = tpl.when_to_use.iter().map(|s| (*s).to_owned()).collect();
    reg.create_template(dir, tpl.name, tpl.description, wtu, tpl.instructions)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "name": tpl.name })))
}

async fn trigger_webhook(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    AxPath(id): AxPath<String>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(routine) = state.routines.get(&id).map_err(|e| store_err(&e))? else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown routine `{id}`"),
        ));
    };
    if !routine.enabled {
        return Err(err_json(StatusCode::CONFLICT, "routine is disabled"));
    }
    match &routine.trigger {
        RoutineTrigger::Webhook { secret_env, .. } => {
            if let Some(env_name) = secret_env.as_deref().filter(|s| !s.trim().is_empty()) {
                let secret = std::env::var(env_name).map_err(|_| {
                    err_json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &format!("webhook secret env `{env_name}` is not set"),
                    )
                })?;
                let sig = headers
                    .get("x-hub-signature-256")
                    .or_else(|| headers.get("x-primecortex-signature"))
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if !verify_webhook_hmac(&secret, &body, sig) {
                    return Err(err_json(
                        StatusCode::UNAUTHORIZED,
                        "invalid webhook HMAC signature",
                    ));
                }
            } else if let Some(expected) = &state.token
                && !token_matches(&headers, expected)
            {
                return Err(err_json(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized webhook call",
                ));
            }
        }
        _ => {
            if let Some(expected) = &state.token
                && !token_matches(&headers, expected)
            {
                return Err(err_json(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized routine call",
                ));
            }
        }
    }
    let payload_str = String::from_utf8_lossy(&body).to_string();
    let prompt = routine.render_prompt(&payload_str);
    let session = Session::new_draft(
        &state.provider_slug,
        &state.model,
        routine.cwd.clone().unwrap_or_else(|| state.cwd.clone()),
    );
    let mut history = Vec::new();
    let (tx, _rx) = mpsc::channel::<TurnUiEvent>(32);
    let outcome = state
        .runner
        .run_turn(
            session.id,
            &mut history,
            prompt,
            tx,
            state.approvals.clone(),
            &session.cwd,
            true,
        )
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    let _ = state.store.save(&session, &history);
    let _ = state.routines.mark_run(&id);
    Ok(Json(serde_json::json!({
        "routine": id,
        "session_id": session.id.to_string(),
        "text": outcome.text,
        "finished_cleanly": outcome.finished_cleanly,
    })))
}

#[derive(Deserialize)]
struct MemoryQueryParams {
    q: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct MemoryAddRequest {
    text: String,
    kind: Option<String>,
}

fn memory_kind_from_str(raw: Option<&str>) -> primecortex_types::MemoryKind {
    match raw
        .map(str::trim)
        .unwrap_or("fact")
        .to_ascii_lowercase()
        .as_str()
    {
        "preference" | "pref" => primecortex_types::MemoryKind::Preference,
        "lesson" => primecortex_types::MemoryKind::Lesson,
        "procedure" => primecortex_types::MemoryKind::Procedure,
        "insight" => primecortex_types::MemoryKind::Insight,
        _ => primecortex_types::MemoryKind::Fact,
    }
}

async fn list_memory(
    State(state): State<Arc<WebState>>,
    Query(params): Query<MemoryQueryParams>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Ok(Json(serde_json::json!({"memories": []})));
    };
    let now = chrono::Utc::now().timestamp();
    let q = primecortex_memory::RecallQuery::at(params.q.unwrap_or_default(), now);
    let limit = params.limit.unwrap_or(50).clamp(1, 200);
    let hits = {
        let guard = mem
            .lock()
            .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
        guard
            .recall_scored(&q, limit)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };
    let rows: Vec<serde_json::Value> = hits
        .into_iter()
        .map(|h| {
            serde_json::json!({
                "id": h.entry.id,
                "kind": format!("{:?}", h.entry.kind).to_lowercase(),
                "text": h.entry.text,
                "confidence": h.entry.confidence,
                "score": h.score.total,
                "created_at": h.entry.created_at,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({"memories": rows})))
}

async fn add_memory(
    State(state): State<Arc<WebState>>,
    Json(req): Json<MemoryAddRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "memory store not attached",
        ));
    };
    if req.text.trim().is_empty() {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            "memory text must not be empty",
        ));
    }
    let kind = memory_kind_from_str(req.kind.as_deref());
    let entry = primecortex_types::MemoryEntry::new(kind, req.text.trim().to_owned());
    let id = {
        let guard = mem
            .lock()
            .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
        guard
            .upsert(&entry)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"id": id, "ok": true})),
    ))
}

async fn delete_memory(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(mem) = &state.memory else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "memory store not attached",
        ));
    };
    let removed = {
        let guard = mem
            .lock()
            .map_err(|_| err_json(StatusCode::INTERNAL_SERVER_ERROR, "memory mutex poisoned"))?;
        guard
            .delete(&id)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    };
    Ok(Json(serde_json::json!({"deleted": removed, "id": id})))
}

#[derive(Deserialize)]
struct SkillUpsertRequest {
    raw: String,
}

fn load_web_skills_registry(
    state: &WebState,
) -> Result<primecortex_skills::SkillRegistry, (StatusCode, Json<serde_json::Value>)> {
    let personal_dir = state.skills_dir.clone().unwrap_or_default();
    let ws_candidate = std::path::Path::new(&state.cwd)
        .join(".primecortex")
        .join("skills");
    let ws_dir = ws_candidate.is_dir().then_some(ws_candidate);
    let team_dir = std::env::var("PRIMECORTEX_TEAM_SKILLS_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir());
    if !personal_dir.is_dir() && ws_dir.is_none() && team_dir.is_none() {
        return Ok(primecortex_skills::SkillRegistry::new());
    }
    primecortex_skills::SkillRegistry::load_layered(
        &personal_dir,
        ws_dir.as_deref(),
        team_dir.as_deref(),
    )
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}

async fn list_skills(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let reg = load_web_skills_registry(&state)?;
    let rows: Vec<serde_json::Value> = reg
        .names()
        .into_iter()
        .filter_map(|n| reg.get(&n))
        .map(|doc| {
            let layer = format!("{:?}", reg.layer_of(&doc.name)).to_lowercase();
            serde_json::json!({
                "name": doc.name,
                "description": doc.description,
                "status": format!("{:?}", doc.status).to_lowercase(),
                "scope": doc.scope,
                "layer": layer,
                "eval_score": doc.eval_score,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({"skills": rows})))
}

async fn get_skill(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let reg = load_web_skills_registry(&state)?;
    let Some(doc) = reg.get(&name) else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown skill `{name}`"),
        ));
    };
    let layer = format!("{:?}", reg.layer_of(&doc.name)).to_lowercase();
    Ok(Json(serde_json::json!({
        "name": doc.name,
        "description": doc.description,
        "status": format!("{:?}", doc.status).to_lowercase(),
        "layer": layer,
        "raw": primecortex_skills::render_skill_md(doc),
    })))
}

async fn save_skill(
    State(state): State<Arc<WebState>>,
    Json(req): Json<SkillUpsertRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.skills_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "skills directory not attached",
        ));
    };
    let doc = primecortex_skills::parse_skill_md(&req.raw)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let mut reg = if dir.exists() {
        primecortex_skills::SkillRegistry::load_dir(dir)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    } else {
        primecortex_skills::SkillRegistry::new()
    };
    let path = reg
        .save(dir, &doc)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"name": doc.name, "path": path.display().to_string()})),
    ))
}

#[derive(Deserialize)]
struct CreateScheduleRequest {
    label: String,
    expression: String,
    zone: Option<String>,
    prompt: String,
}

async fn list_schedules(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Ok(Json(serde_json::json!({"jobs": []})));
    };
    let now = chrono::Utc::now();
    let jobs = reg
        .list()
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let rows: Vec<serde_json::Value> = jobs
        .into_iter()
        .map(|j| {
            let next = j.next_run_after(now).ok().map(|dt| dt.to_rfc3339());
            serde_json::json!({
                "id": j.id,
                "label": j.label,
                "expression": j.expression,
                "zone": j.zone,
                "prompt": j.payload.prompt,
                "paused": j.is_paused(),
                "next_run": next,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({"jobs": rows})))
}

async fn create_schedule(
    State(state): State<Arc<WebState>>,
    Json(req): Json<CreateScheduleRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "schedule registry not attached",
        ));
    };
    let zone = req.zone.unwrap_or_else(|| "UTC".to_owned());
    let job = reg
        .create(primecortex_orchestrate::NewJob::new(
            req.label,
            req.expression,
            zone,
            req.prompt,
        ))
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"id": job.id, "expression": job.expression})),
    ))
}

async fn toggle_schedule(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "schedule registry not attached",
        ));
    };
    let job = reg
        .get(&id)
        .await
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    let updated = if job.is_paused() {
        reg.resume(&id).await
    } else {
        reg.pause(&id).await
    }
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(
        serde_json::json!({"id": updated.id, "paused": updated.is_paused()}),
    ))
}

async fn delete_schedule(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "schedule registry not attached",
        ));
    };
    let removed = reg
        .remove(&id)
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({"deleted": removed, "id": id})))
}

#[derive(Deserialize)]
struct SaveRulesRequest {
    rules: Option<Vec<primecortex_core::rules::PolicyRule>>,
    raw_toml: Option<String>,
}

async fn get_rules(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let cwd_path = std::path::Path::new(&state.cwd);
    let set = primecortex_core::rules::PolicyRuleSet::load_default(
        state.data_dir.as_deref(),
        Some(cwd_path),
    )
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let raw_toml = toml::to_string_pretty(&set).unwrap_or_default();
    Ok(Json(serde_json::json!({
        "rules": set.rules,
        "raw_toml": raw_toml,
    })))
}

async fn save_rules(
    State(state): State<Arc<WebState>>,
    Json(req): Json<SaveRulesRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let set = if let Some(raw) = req.raw_toml {
        primecortex_core::rules::PolicyRuleSet::from_toml(&raw)
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
    } else {
        primecortex_core::rules::PolicyRuleSet {
            rules: req.rules.unwrap_or_default(),
        }
    };
    std::fs::create_dir_all(dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let path = dir.join("rules.toml");
    let rendered = toml::to_string_pretty(&set)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    std::fs::write(&path, rendered)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "path": path.display().to_string(),
        "count": set.rules.len(),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fake_provider_collects_text() {
        let p = primecortex_provider::fake::FakeProvider::text_only("ready");
        assert_eq!(collect_text(&p).await, "ready");
    }

    #[tokio::test]
    async fn audit_otel_teams_routines_plugins_and_webhook_endpoints() {
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let mut s = Session::new_draft("fake", "m", "/tmp");
        s.title = Some("test-session".into());
        let msg = Message::user("hello");
        store.save(&s, &[msg]).expect("save");

        let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only(
            "webhook-ok",
        ));
        let tools = Arc::new(ToolRegistry::new());
        let runner = Arc::new(
            AgentTurnRunner::new(provider.clone(), tools.clone(), Default::default())
                .with_store(store.clone()),
        );
        let teams = Arc::new(TeamStore::in_memory());
        let routines = Arc::new(RoutineStore::in_memory());
        routines
            .upsert(RoutineSpec {
                id: "gh-hook".into(),
                name: "GitHub Hook".into(),
                trigger: RoutineTrigger::Webhook {
                    secret_env: None,
                    event: "push".into(),
                },
                prompt: "Handle {{payload}}".into(),
                cwd: Some("/tmp".into()),
                enabled: true,
                legacy_signature: false,
                last_run_at: None,
                run_count: 0,
            })
            .unwrap();

        let state = Arc::new(
            WebState::new(store, runner, "fake", "m", None, "/tmp")
                .with_delegation_runtime(provider, tools, Default::default())
                .with_teams(teams)
                .with_routines(routines),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });

        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let audit: serde_json::Value = client
            .get(format!("{base}/api/audit?days=90&limit=10"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(audit["rows"].is_array());

        let otel: serde_json::Value = client
            .get(format!("{base}/api/sessions/{}/otel", s.id))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(otel["resourceSpans"][0]["scopeSpans"][0]["spans"].is_array());

        let plugins: serde_json::Value = client
            .get(format!("{base}/api/plugins"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!plugins["plugins"].as_array().unwrap().is_empty());

        let hook_res: serde_json::Value = client
            .post(format!("{base}/api/webhooks/gh-hook"))
            .body(r#"{"ref":"main"}"#)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hook_res["text"], serde_json::json!("webhook-ok"));

        srv.abort();
    }

    #[tokio::test]
    async fn memory_skills_schedules_and_rules_endpoints() {
        let tmp = std::env::temp_dir().join(format!("pc-web-ms-{}", uuid::Uuid::new_v4()));
        let skills_root = tmp.join("skills");
        std::fs::create_dir_all(&skills_root).unwrap();
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
        let tools = Arc::new(ToolRegistry::new());
        let runner = Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
        let mem = Arc::new(std::sync::Mutex::new(
            primecortex_memory::MemoryStore::in_memory().unwrap(),
        ));
        let sched = Arc::new(primecortex_orchestrate::JobRegistry::in_memory());
        let state = Arc::new(
            WebState::new(store, runner, "fake", "m", None, tmp.display().to_string())
                .with_data_dir(tmp.clone())
                .with_memory(mem)
                .with_skills_dir(skills_root)
                .with_schedules(sched),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        let mem_add: serde_json::Value = client
            .post(format!("{base}/api/memory"))
            .json(&serde_json::json!({"text": "Rust workspace rule", "kind": "fact"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mem_id = mem_add["id"].as_str().unwrap().to_owned();
        let mem_list: serde_json::Value = client
            .get(format!("{base}/api/memory?q=Rust"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(mem_list["memories"].as_array().unwrap().len(), 1);
        let _ = client
            .delete(format!("{base}/api/memory/{mem_id}"))
            .send()
            .await
            .unwrap();

        let skill_md =
            "---\nname: web-skill\ndescription: Test skill\n---\nAlways run cargo test.\n";
        let skill_save = client
            .post(format!("{base}/api/skills"))
            .json(&serde_json::json!({"raw": skill_md}))
            .send()
            .await
            .unwrap();
        assert_eq!(skill_save.status(), 201);
        let skills_list: serde_json::Value = client
            .get(format!("{base}/api/skills"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(skills_list["skills"][0]["name"], "web-skill");

        let sched_add: serde_json::Value = client
            .post(format!("{base}/api/schedules"))
            .json(&serde_json::json!({"label": "nightly", "expression": "0 0 * * * *", "prompt": "check"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let sched_id = sched_add["id"].as_str().unwrap().to_owned();
        let tog: serde_json::Value = client
            .post(format!("{base}/api/schedules/{sched_id}/toggle"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(tog["paused"], true);

        let rules_save = client
            .post(format!("{base}/api/rules"))
            .json(&serde_json::json!({"rules": [{"tool": "shell.run", "pattern": "cargo test*", "action": "allow"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(rules_save.status(), 200);
        let rules_get: serde_json::Value = client
            .get(format!("{base}/api/rules"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rules_get["rules"].as_array().unwrap().len(), 1);

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn cookie_auth_login_protected_route_and_logout_flow() {
        let tmp = std::env::temp_dir().join(format!("pc-web-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
        let tools = Arc::new(ToolRegistry::new());
        let runner: Arc<dyn TurnRunner> =
            Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
        let pw_hash = auth::hash_password("super-secret-42").expect("hash");
        let mut mgr = auth::AuthManager::disabled();
        mgr.password = Some(auth::PasswordAuthConfig {
            username: "admin".to_owned(),
            password_hash: pw_hash,
        });
        let state = Arc::new(
            WebState::new(
                store,
                runner,
                "fake",
                "m1",
                Some("tok-999".to_owned()),
                tmp.to_string_lossy().into_owned(),
            )
            .with_auth(Arc::new(mgr)),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::new();
        // 1. Unauthenticated access to gated endpoint -> 401
        let unauth = client
            .get(format!("{base}/api/sessions"))
            .send()
            .await
            .expect("unauth");
        assert_eq!(unauth.status(), 401);

        // 2. Public /api/auth/me reports auth_required=true, authenticated=false, methods
        let me0: serde_json::Value = client
            .get(format!("{base}/api/auth/me"))
            .send()
            .await
            .expect("me0")
            .json()
            .await
            .expect("me0 json");
        assert_eq!(me0["auth_required"], true);
        assert_eq!(me0["authenticated"], false);
        assert_eq!(me0["methods"]["token"], true);
        assert_eq!(me0["methods"]["password"], true);

        // 3. Login with password -> Set-Cookie: pc_session=...; HttpOnly
        let login_resp = client
            .post(format!("{base}/api/auth/login"))
            .json(&serde_json::json!({"username": "admin", "password": "super-secret-42"}))
            .send()
            .await
            .expect("login");
        assert_eq!(login_resp.status(), 200);
        let set_cookie = login_resp
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .expect("Set-Cookie header")
            .to_owned();
        assert!(set_cookie.contains("pc_session="));
        assert!(set_cookie.contains("HttpOnly"));
        let cookie_pair = set_cookie
            .split(';')
            .next()
            .expect("cookie pair")
            .to_owned();

        // 4. Protected route succeeds with HttpOnly session cookie
        let authed = client
            .get(format!("{base}/api/sessions"))
            .header(reqwest::header::COOKIE, &cookie_pair)
            .send()
            .await
            .expect("authed");
        assert_eq!(authed.status(), 200);

        // 5. Logout revokes session -> subsequent request returns 401
        let logout = client
            .post(format!("{base}/api/auth/logout"))
            .header(reqwest::header::COOKIE, &cookie_pair)
            .send()
            .await
            .expect("logout");
        assert_eq!(logout.status(), 200);

        let after_logout = client
            .get(format!("{base}/api/sessions"))
            .header(reqwest::header::COOKIE, &cookie_pair)
            .send()
            .await
            .expect("after logout");
        assert_eq!(after_logout.status(), 401);

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn provider_allowed_models_are_exclusive_and_filter_non_chat_models() {
        let tmp = std::env::temp_dir().join(format!("pc-web-models-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let provider = Arc::new(primecortex_provider::fake::FakeProvider::text_only("ok"));
        let tools = Arc::new(ToolRegistry::new());
        let runner: Arc<dyn TurnRunner> =
            Arc::new(AgentTurnRunner::new(provider, tools, Default::default()));
        let state = Arc::new(
            WebState::new(
                store,
                runner,
                "openai",
                "gpt-5.2",
                None,
                tmp.to_string_lossy().into_owned(),
            )
            .with_data_dir(tmp.clone()),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base = format!("http://{addr}");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::new();
        // Set explicit allowed_models on `openai` (including an embedding model to test chat filtering)
        let upd = client
            .post(format!("{base}/api/providers/openai/models"))
            .json(&serde_json::json!({
                "allowed_models": ["My-Exact-Deploy", "text-embedding-3-large"],
                "only_discovered": true
            }))
            .send()
            .await
            .expect("update models");
        assert_eq!(upd.status(), 200);

        let provs: serde_json::Value = client
            .get(format!("{base}/api/providers"))
            .send()
            .await
            .expect("list")
            .json()
            .await
            .expect("json");
        let openai = provs["providers"]
            .as_array()
            .expect("arr")
            .iter()
            .find(|p| p["id"] == "openai")
            .expect("openai entry");
        assert_eq!(openai["models_source"], "custom");
        assert_eq!(openai["only_discovered"], true);
        let models: Vec<&str> = openai["models"]
            .as_array()
            .expect("models")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(models.contains(&"My-Exact-Deploy"));
        // Must NOT glue unconfigured models.dev/catalog junk like gpt-3.5-turbo onto allowed_models
        assert!(!models.contains(&"gpt-3.5-turbo"));
        // Chat-filtered list must exclude text-embedding-3-large
        let chat_ids: Vec<&str> = openai["chat_models_info"]
            .as_array()
            .expect("chat_models_info")
            .iter()
            .filter_map(|m| m["id"].as_str())
            .collect();
        assert!(chat_ids.contains(&"My-Exact-Deploy"));
        assert!(!chat_ids.contains(&"text-embedding-3-large"));

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
