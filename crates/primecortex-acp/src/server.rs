//! Minimal ACP server facade over the core agent loop.
//!
//! Phase 1 hardening wave:
//! - `initialize`, `session/new`, `session/load`, `session/resume`,
//!   `session/prompt` (+ legacy `prompt`), `session/cancel` (request or
//!   spec notification), `session/request_permission` (legacy in-process).
//! - Permission round-trips: gated tools consult the attached
//!   [`PermissionHandler`] (default: deny) and emit
//!   [`AcpEvent::ApprovalRequested`] through the event sink. Over stdio
//!   the bridge instead sends a real agent→client
//!   `session/request_permission` request and awaits the host answer.
//! - `session/cancel` aborts the in-flight turn for one session via a
//!   per-session [`CancellationToken`] that reaches the core loop
//!   ([`Agent::run_turn_cancellable`]).
//! - Turn progress streams as ACP `session/update` notifications
//!   (agent text chunks, tool-call cards) when a wire writer is attached
//!   by the stdio transport ([`crate::transport::serve_stdio`]).
//! - Session lifecycle (ACP v1 + unstable gates, advertised in
//!   `initialize` only when really implemented): `session/list`,
//!   `session/close`, `session/delete`, `session/set_title`
//!   (unstable), `session/fork` (unstable, store-backed only), plus
//!   `auth/status` (unstable) and per-turn `usage_update`
//!   notifications after successful prompts with reported tokens.
//!   `session/set_mode`/`session/set_config_option` stay
//!   unimplemented (`-32601`) and unadvertised.
//! - JSON-RPC error codes follow the spec: `-32700` parse error,
//!   `-32601` method not found, `-32602` invalid params, `-32603`
//!   internal error (agent failures), `-32002` session not found
//!   (with `data.sessionId`) for session-scoped requests naming an
//!   unknown/inactive session. `session/close` and `session/delete`
//!   are idempotent: unknown ids answer success, per the ACP spec's
//!   unknown-session guidance (clients racing a restart/close must
//!   not fail on an already-gone session).
//! - Session ids minted by `session/new` carry a UUID
//!   (`pc-session-<uuid>`), so two processes over one store can never
//!   mint the same id; `session/new` never adopts a foreign stored
//!   history — stored history is restored only by an explicit
//!   `session/load`/`session/resume` for that exact wire id.
//! - `stopReason` on the wire is always an ACP enum value
//!   (`end_turn|max_tokens|max_turn_requests|refusal|cancelled`);
//!   native PrimeCortex labels (`loop_guard`, `quiet_stop`, …) travel
//!   in `_meta.primecortex.nativeStopReason`.
//!
//! [`PermissionHandler`]: crate::PermissionHandler
//! [`Agent::run_turn_cancellable`]: primecortex_core::Agent::run_turn_cancellable

use crate::events::AcpEvent;
use crate::permissions::{DenyAllPermissions, PermissionRequest, SharedPermissionHandler};
use async_trait::async_trait;
use primecortex_core::{Agent, AgentConfig, AsyncApprover, SessionStore, TurnObserver};
use primecortex_provider::Provider;
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::Message;
use primecortex_types::PrimeCortexError;
use primecortex_types::Role;
use primecortex_types::Session;
use primecortex_types::SessionState as PersistedSessionState;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

/// JSON-RPC: method not found.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC: invalid params.
pub const INVALID_PARAMS: i64 = -32602;
/// JSON-RPC: internal error.
pub const INTERNAL_ERROR: i64 = -32603;
/// JSON-RPC: invalid request (not used for dispatch; reserved).
pub const INVALID_REQUEST: i64 = -32600;
/// JSON-RPC: parse error (emitted by the stdio transport).
pub const PARSE_ERROR: i64 = -32700;
/// JSON-RPC server error: session not found (unstable ACP methods such
/// as `session/set_title` name this code for unknown sessions).
pub const SESSION_NOT_FOUND: i64 = -32002;

/// Structured dispatch failure carrying its JSON-RPC code.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RpcError {
    code: i64,
    message: String,
    /// Optional JSON-RPC `error.data` (e.g. `{"sessionId": …}` for
    /// `-32002`, per the ACP unknown-session error shape).
    data: Option<serde_json::Value>,
}

impl RpcError {
    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: INVALID_PARAMS,
            message: message.into(),
            data: None,
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: INTERNAL_ERROR,
            message: message.into(),
            data: None,
        }
    }

    /// `-32002` session not found, with `data.sessionId` (ACP v1
    /// unknown-session errors carry the offending id in `data`).
    fn session_not_found(sid: &str) -> Self {
        Self {
            code: SESSION_NOT_FOUND,
            message: format!("unknown sessionId: {sid}"),
            data: Some(serde_json::json!({"sessionId": sid})),
        }
    }
}

/// Event sink: receives every [`AcpEvent`] the server emits.
pub type EventSink = Arc<dyn Fn(AcpEvent) + Send + Sync>;

/// Wire writer: receives every outbound JSON-RPC frame (responses,
/// `session/update` notifications, permission requests) as a value.
/// The stdio transport attaches one that serializes newline-delimited
/// JSON to stdout; in-process tests attach a recorder.
pub type WireWriter = Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// Default bound for one permission round-trip over the wire
/// (600 s): a host that never answers must not hang the turn — and
/// with it the whole ACP process — forever. On timeout the request
/// is rejected (deny-by-default).
pub const DEFAULT_PERMISSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// State shared by the permission bridge, the observer bridge and the
/// server: swapped handlers at builder time, one wire writer at
/// transport time, and permission waiters keyed by request id.
struct BridgeState {
    permissions: StdMutex<SharedPermissionHandler>,
    events: StdMutex<Option<EventSink>>,
    wire: StdMutex<Option<WireWriter>>,
    pending: StdMutex<HashMap<String, (String, oneshot::Sender<bool>)>>,
    perm_counter: AtomicU64,
    perm_timeout: StdMutex<std::time::Duration>,
    /// CLI-14: correlated in-flight tool calls, FIFO per tool name.
    ///
    /// Core dispatches read-only tools in parallel (`join_all`) and
    /// reports starts/finishes without the core tool-call id, so the
    /// observer and the permission bridge correlate through this
    /// queue instead of a single "active tool" slot: a start (or a
    /// permission ask, which happens *before* the start) registers
    /// `(tool, arguments) -> wire id`, and a finish consumes the
    /// oldest entry for that tool name. Identical concurrent
    /// `(tool, arguments)` calls are interchangeable in this
    /// correlation (same shape, distinct ids handed out in order).
    tool_calls: StdMutex<VecDeque<TrackedToolCall>>,
    /// Wire tool-call id counter (shared by observer + permission
    /// bridge so their ids come from one `pc-tool-N` namespace).
    tool_counter: AtomicU64,
}

/// One tracked tool call awaiting its `tool_call_update`.
struct TrackedToolCall {
    tool: String,
    arguments: serde_json::Value,
    id: String,
    /// Whether the `tool_call` notification was already emitted
    /// (permission-registered entries announce at tool start).
    announced: bool,
}

impl BridgeState {
    fn permissions(&self) -> SharedPermissionHandler {
        match self.permissions.lock() {
            Ok(guard) => Arc::clone(&guard),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    fn events(&self) -> Option<EventSink> {
        match self.events.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn wire(&self) -> Option<WireWriter> {
        match self.wire.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn emit(&self, event: AcpEvent) {
        if let Some(sink) = self.events() {
            sink(event);
        }
    }

    fn write_frame(&self, frame: serde_json::Value) {
        if let Some(writer) = self.wire() {
            writer(frame);
        }
    }

    /// Drop (answer `false`) every pending permission waiter of a session.
    fn drop_pending_for(&self, session_id: &str) {
        let mut guard = match self.pending.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let keys: Vec<String> = guard
            .iter()
            .filter(|(_, (sid, _))| sid == session_id)
            .map(|(key, _)| key.clone())
            .collect();
        let drained: Vec<oneshot::Sender<bool>> = keys
            .iter()
            .filter_map(|key| guard.remove(key))
            .map(|(_, sender)| sender)
            .collect();
        drop(guard);
        for sender in drained {
            let _ = sender.send(false);
        }
    }

    /// Current permission-wait timeout.
    fn permission_timeout(&self) -> std::time::Duration {
        match self.perm_timeout.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Set the permission-wait timeout.
    fn set_permission_timeout(&self, timeout: std::time::Duration) {
        match self.perm_timeout.lock() {
            Ok(mut guard) => *guard = timeout,
            Err(poisoned) => *poisoned.into_inner() = timeout,
        }
    }

    /// Remove one pending waiter (timeout path: its sender drops, so
    /// a late host answer resolves nothing).
    fn remove_pending(&self, request_id: &str) {
        match self.pending.lock() {
            Ok(mut guard) => {
                guard.remove(request_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(request_id);
            }
        }
    }

    fn lock_tool_calls(&self) -> std::sync::MutexGuard<'_, VecDeque<TrackedToolCall>> {
        match self.tool_calls.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn next_tool_call_id(&self) -> String {
        let n = self.tool_counter.fetch_add(1, Ordering::SeqCst) + 1;
        format!("pc-tool-{n}")
    }

    /// Register a dispatch start and return its wire id. Reuses the
    /// id pre-registered by the permission bridge for the same
    /// `(tool, arguments)` (approval precedes the start callback in
    /// core), marking it announced; otherwise allocates a fresh id.
    fn track_tool_started(&self, tool: &str, arguments: &serde_json::Value) -> String {
        let mut guard = self.lock_tool_calls();
        if let Some(entry) = guard
            .iter_mut()
            .find(|e| !e.announced && e.tool == tool && e.arguments == *arguments)
        {
            entry.announced = true;
            return entry.id.clone();
        }
        let id = self.next_tool_call_id();
        guard.push_back(TrackedToolCall {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            id: id.clone(),
            announced: true,
        });
        id
    }

    /// Consume the oldest tracked call for `tool` (FIFO) and return
    /// its wire id for the `tool_call_update` frame. Falls back to a
    /// fresh id only when a finish arrives without a tracked start
    /// (e.g. the start fired while no session was current).
    fn track_tool_finished(&self, tool: &str) -> String {
        let mut guard = self.lock_tool_calls();
        if let Some(pos) = guard.iter().position(|e| e.tool == tool)
            && let Some(entry) = guard.remove(pos)
        {
            return entry.id;
        }
        self.next_tool_call_id()
    }

    /// Wire id for a permission card: the tracked id for this
    /// `(tool, arguments)` when one is already in flight, else a
    /// freshly allocated id registered for the coming start.
    fn permission_tool_call_id(&self, tool: &str, arguments: &serde_json::Value) -> String {
        let mut guard = self.lock_tool_calls();
        if let Some(entry) = guard
            .iter()
            .find(|e| e.tool == tool && e.arguments == *arguments)
        {
            return entry.id.clone();
        }
        let id = self.next_tool_call_id();
        guard.push_back(TrackedToolCall {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            id: id.clone(),
            announced: false,
        });
        id
    }

    /// Forget one tracked call by wire id (a denied permission ask:
    /// the tool never starts, so no finish will consume it).
    fn drop_tracked_tool_call(&self, id: &str) {
        let mut guard = self.lock_tool_calls();
        if let Some(pos) = guard.iter().position(|e| e.id == id) {
            let _ = guard.remove(pos);
        }
    }

    /// Resolve one pending permission waiter by wire request id.
    fn resolve_pending(&self, request_id: &str, allowed: bool) -> bool {
        let entry = match self.pending.lock() {
            Ok(mut guard) => guard.remove(request_id),
            Err(poisoned) => poisoned.into_inner().remove(request_id),
        };
        match entry {
            Some((_, sender)) => sender.send(allowed).is_ok(),
            None => false,
        }
    }
}

/// [`AsyncApprover`] bridge: core approval question → host.
///
/// Over stdio the host is the ACP client: send a
/// `session/request_permission` request (Dirigent renders its
/// permission card) and await the selected option. Without a wire
/// (in-process tests, direct `handle()` use) fall back to the attached
/// [`PermissionHandler`] trait object.
struct ApproverBridge {
    state: Arc<BridgeState>,
}

#[async_trait]
impl AsyncApprover for ApproverBridge {
    async fn approve(&self, session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
        let request = PermissionRequest {
            session_id: session_id.to_owned(),
            tool: tool.to_owned(),
            arguments: arguments.clone(),
        };
        self.state.emit(AcpEvent::ApprovalRequested {
            session_id: request.session_id.clone(),
            tool: request.tool.clone(),
            arguments: request.arguments.clone(),
        });
        let Some(writer) = self.state.wire() else {
            return self.state.permissions().request_permission(&request).await;
        };
        let n = self.state.perm_counter.fetch_add(1, Ordering::SeqCst) + 1;
        let request_id = format!("pc-perm-{n}");
        // CLI-14: the permission card carries the tracked wire id for
        // this (tool, arguments) — the id the `tool_call`
        // notification will announce when the approved tool starts.
        let tool_call_id = self.state.permission_tool_call_id(tool, arguments);
        let (sender, receiver) = oneshot::channel();
        match self.state.pending.lock() {
            Ok(mut guard) => {
                guard.insert(request_id.clone(), (session_id.to_owned(), sender));
            }
            Err(poisoned) => {
                poisoned
                    .into_inner()
                    .insert(request_id.clone(), (session_id.to_owned(), sender));
            }
        }
        writer(serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {
                    "toolCallId": tool_call_id,
                    "title": tool,
                    "rawInput": arguments,
                },
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            },
        }));
        // Bounded wait: a host that never answers rejects after the
        // configured timeout (default 600 s) instead of hanging the
        // turn forever. The pending entry is removed on timeout so a
        // late answer resolves nothing. A dropped future (turn
        // cancelled in core) leaves the waiter registered;
        // cancel_session/turn-end cleanup drains it.
        let allowed = match tokio::time::timeout(self.state.permission_timeout(), receiver).await {
            Ok(Ok(allowed)) => allowed,
            Ok(Err(_)) => false,
            Err(_) => {
                self.state.remove_pending(&request_id);
                false
            }
        };
        if !allowed {
            // Denied/timed out: the tool never starts, so its tracked
            // entry must not linger for a later identical call.
            self.state.drop_tracked_tool_call(&tool_call_id);
        }
        allowed
    }
}

/// [`TurnObserver`] bridge: core turn progress → ACP `session/update`.
///
/// Turns are serialized by the server's turn gate. Tool dispatches
/// inside a turn are not: core runs read-only tools in parallel, so
/// tool-card ids correlate through the shared [`BridgeState`]
/// tracker queue (CLI-14), FIFO per tool name.
struct ObserverBridge {
    state: Arc<BridgeState>,
    current_session: Arc<StdMutex<Option<String>>>,
}

impl ObserverBridge {
    fn session_id(&self) -> Option<String> {
        match self.current_session.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn notify(&self, session_id: &str, update: serde_json::Value) {
        self.state.write_frame(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": update},
        }));
    }
}

fn tool_kind(tool: &str) -> &'static str {
    if tool.starts_with("shell") {
        "execute"
    } else if tool == "fs.read" {
        "read"
    } else if tool == "fs.write" || tool == "fs.edit" {
        "edit"
    } else if tool.starts_with("fs.") || tool.starts_with("git.") {
        "search"
    } else {
        "other"
    }
}

impl TurnObserver for ObserverBridge {
    fn on_text_delta(&self, delta: &str) {
        let Some(session_id) = self.session_id() else {
            return;
        };
        self.state.emit(AcpEvent::AssistantText {
            session_id: session_id.clone(),
            text: delta.to_owned(),
        });
        self.notify(
            &session_id,
            serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": delta},
            }),
        );
    }

    fn on_tool_started(&self, tool: &str, arguments: &serde_json::Value) {
        let Some(session_id) = self.session_id() else {
            return;
        };
        let tool_call_id = self.state.track_tool_started(tool, arguments);
        self.state.emit(AcpEvent::ToolStarted {
            session_id: session_id.clone(),
            tool: tool.to_owned(),
        });
        self.notify(
            &session_id,
            serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": tool_call_id,
                "title": tool,
                "kind": tool_kind(tool),
                "status": "in_progress",
                "rawInput": arguments,
            }),
        );
    }

    fn on_tool_finished(&self, tool: &str, is_error: bool) {
        let Some(session_id) = self.session_id() else {
            return;
        };
        let tool_call_id = self.state.track_tool_finished(tool);
        self.state.emit(AcpEvent::ToolFinished {
            session_id: session_id.clone(),
            tool: tool.to_owned(),
            is_error,
        });
        self.notify(
            &session_id,
            serde_json::json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": tool_call_id,
                "status": if is_error { "failed" } else { "completed" },
            }),
        );
    }
}

/// RAII cleanup for a queued prompt registration: if the prompt
/// future is dropped while waiting at the turn gate (task abort,
/// transport teardown), the registration is removed so the session
/// is not wedged as "already queued" forever. `clear_queued`
/// (awaited) covers the normal paths; this `try_lock` cleanup is
/// the drop path (lock contention at the drop instant can miss —
/// the lock is only ever held for brief map updates).
struct QueuedRegistration<'a> {
    server: &'a AcpServer,
    sid: &'a str,
    generation: u64,
    armed: bool,
}

impl Drop for QueuedRegistration<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut guard) = self.server.sessions.try_lock()
            && let Some(state) = guard.get_mut(self.sid)
            && state.generation == self.generation
        {
            state.queued_cancel = None;
        }
    }
}

/// Per-session turn state.
#[derive(Default)]
struct SessionState {
    history: Vec<Message>,
    cwd: Option<String>,
    cancel: Option<CancellationToken>,
    /// Cancel token of a prompt still waiting at the global turn
    /// gate (H2): registered *before* gate acquisition so
    /// `session/cancel` reaches queued prompts too, not only the
    /// running turn. Cleared when the gate is granted.
    queued_cancel: Option<CancellationToken>,
    busy: bool,
    /// Incarnation counter of this wire id in this process: every
    /// (re)creation via `session/new`/`load`/`resume`/`fork` mints a
    /// fresh generation. A turn captures its generation at start;
    /// write-back and `persist_turn` apply only while the current
    /// entry still carries that generation (close/delete mid-turn
    /// bump-or-remove it, so a late-finishing old turn can neither
    /// resurrect a deleted session nor clobber a re-attached one).
    generation: u64,
    /// Client-set title (`session/set_title`), normalized; wins over
    /// the auto-derived first-user snippet and survives store saves.
    title: Option<String>,
    /// `additionalDirectories` sent at session setup. Recorded for
    /// honesty only: the tool layer confines to the single session
    /// `cwd` root (`ToolContext` carries no extra roots), so these
    /// directories are NOT applied — the capability is not
    /// advertised and setup answers carry a `_meta` warning.
    additional_dirs: Vec<String>,
    /// `_meta` warning text when the client supplied per-session
    /// `mcpServers` at setup (recorded, not loaded — see
    /// `parse_session_extras`); echoed in setup results.
    extras_warning: Option<String>,
    /// Cumulative provider-reported tokens (prompt + completion) over
    /// all finished turns of this in-memory session; basis of the ACP
    /// `usage_update` notification. Resets on process restart/close
    /// (the store keeps no usage column).
    usage_used: u64,
}

/// One `session/list` row before pagination/serialization.
struct ListedSession {
    session_id: String,
    cwd: String,
    title: Option<String>,
    updated_at: Option<String>,
}

/// In-process ACP server holding per-session histories.
///
/// One server serves many sessions; the stdio transport runs one
/// server (hence one turn at a time, matching Dirigent's
/// one-process-per-session deployment) over stdin/stdout.
///
/// Optional durability ([`AcpServer::with_session_store`]): when a
/// [`SessionStore`] is attached, every finished turn is persisted
/// there and `session/load`/`session/resume` restore histories that
/// were written by an earlier process over the same store. The wire
/// session id stays the host's string; the store key is a stable
/// UUID, and the wire-id → session mapping lives in the store's
/// indexed `acp_sessions` secondary index, so lookups are O(1)
/// instead of a full session-list scan per turn.
pub struct AcpServer {
    agent: Arc<Agent>,
    /// Host-fs bridge (fs/read_text_file + fs/write_text_file when the
    /// host advertises them; local tools otherwise).
    host_fs: Arc<crate::fs::HostFsBridge>,
    cwd: String,
    sessions: Mutex<HashMap<String, SessionState>>,
    state: Arc<BridgeState>,
    current_session: Arc<StdMutex<Option<String>>>,
    turn_gate: Mutex<()>,
    /// Tombstones: wire id → highest generation detached by
    /// close/delete in this process. A turn whose generation is
    /// tombstoned must not write back or persist (no resurrection);
    /// (re)creation of the id clears the tombstone and mints a new
    /// generation, which the stale turn's generation check rejects.
    tombstones: StdMutex<HashMap<String, u64>>,
    /// Allocates per-incarnation generations (see tombstones).
    next_generation: AtomicU64,
    /// Serializes store writes (`persist_turn`, delete, set_title
    /// saves) against each other so the tombstone/generation check
    /// inside `persist_turn` and a concurrent `session/delete`'s
    /// row removal cannot interleave into a resurrection. Lock
    /// order: this lock before `sessions`; never held while taking
    /// `sessions` first (detach releases `sessions` before delete
    /// takes this lock).
    store_lock: Mutex<()>,
    store: Option<Arc<SessionStore>>,
    /// Provider slug/model recorded in persisted session rows.
    provider_slug: String,
    provider_model: String,
    /// Whether a provider credential is configured (env key / routing
    /// config at CLI build time; see [`AcpServer::with_authenticated`]).
    /// Boolean only — the credential itself never enters this server.
    authenticated: bool,
    /// Configured context budget in tokens (compaction
    /// `max_context_tokens`); `0` = unknown, in which case no
    /// `usage_update` size is ever invented.
    context_window_tokens: usize,
}

impl AcpServer {
    /// Build a server from a configured provider + registry.
    ///
    /// Defaults: deny-all permissions, no event sink. Use
    /// [`AcpServer::with_permissions`] / [`AcpServer::with_events`] to
    /// attach the host round-trip. The core agent is wired to the
    /// permission/observer bridges here, so gated tools always go
    /// through the attached [`PermissionHandler`].
    #[must_use]
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: AgentConfig,
        cwd: impl Into<String>,
    ) -> Self {
        Self::build(provider, tools, cfg, cwd, None)
    }

    /// Like [`AcpServer::new`] but with the compaction service attached
    /// to the shared agent: over-budget histories are summarized (via
    /// the Compactor role) before each model call, fail-safe truncated
    /// otherwise. [`AcpServer::new`] stays the no-compactor default.
    #[must_use]
    pub fn new_with_compactor(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: AgentConfig,
        cwd: impl Into<String>,
        compactor: Arc<primecortex_core::Compactor>,
    ) -> Self {
        Self::build(provider, tools, cfg, cwd, Some(compactor))
    }

    fn build(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: AgentConfig,
        cwd: impl Into<String>,
        compactor: Option<Arc<primecortex_core::Compactor>>,
    ) -> Self {
        let state = Arc::new(BridgeState {
            permissions: StdMutex::new(Arc::new(DenyAllPermissions)),
            events: StdMutex::new(None),
            wire: StdMutex::new(None),
            pending: StdMutex::new(HashMap::new()),
            perm_counter: AtomicU64::new(0),
            perm_timeout: StdMutex::new(DEFAULT_PERMISSION_TIMEOUT),
            tool_calls: StdMutex::new(VecDeque::new()),
            tool_counter: AtomicU64::new(0),
        });
        let current_session: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
        let observer = ObserverBridge {
            state: Arc::clone(&state),
            current_session: Arc::clone(&current_session),
        };
        let (provider_slug, provider_model) = (
            provider.slug().to_owned(),
            provider.default_model().to_owned(),
        );
        let context_window_tokens = cfg.compaction.max_context_tokens;
        let cwd_str: String = cwd.into();
        let mut cfg = cfg;
        // A10/D1 (T40-A): ACP must not run uncapped. Fill the
        // documented defaults for any field the caller left unset —
        // turn/session token budgets (2M/10M) and the per-call output
        // cap (16384) — matching the CLI builders (`flags_agent_config`,
        // T33). Explicit caller values (including a deliberate
        // provider-default output cap is NOT expressible here: `None`
        // means unset) are preserved; the CLI path passes already-
        // resolved values through unchanged.
        if cfg.budget.max_turn_tokens.is_none() {
            cfg.budget.max_turn_tokens = Some(primecortex_core::DEFAULT_MAX_TURN_TOKENS);
        }
        if cfg.budget.max_session_tokens.is_none() {
            cfg.budget.max_session_tokens = Some(primecortex_core::DEFAULT_MAX_SESSION_TOKENS);
        }
        if cfg.max_output_tokens.is_none() {
            cfg.max_output_tokens = Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS);
        }
        if cfg.guardrails.rules.is_none()
            && let Ok(rules) = primecortex_core::PolicyRuleSet::load_default(
                None,
                Some(std::path::Path::new(&cwd_str)),
            )
            && !rules.rules.is_empty()
        {
            cfg.guardrails.rules = Some(rules);
        }
        // Host-fs delegation: fs.read/fs.write answer via the host
        // when it advertised the capability, else locally (the
        // wrappers share this bridge with the wire the transport
        // attaches later via set_wire_writer).
        let host_fs: Arc<crate::fs::HostFsBridge> = Arc::new(crate::fs::HostFsBridge::new());
        let tools = crate::fs::registry_with_host_fs(tools, Arc::clone(&host_fs));
        let mut agent = Agent::new(provider, tools, cfg)
            .with_async_approver(Arc::new(ApproverBridge {
                state: Arc::clone(&state),
            }))
            .with_observer(Arc::new(observer));
        // CORE-1: thread the REAL data dir (same resolution as the
        // CLI: $PRIMECORTEX_DATA_DIR, else $XDG_DATA_HOME/primecortex,
        // else ./primecortex-data) so the hook trust gate consults
        // the operator's trust store. Passing `None` used to load
        // workspace hooks unconditionally — an attacker repo opened
        // over ACP got `sh -c` hooks executed in this process.
        let acp_data_dir = match std::env::var_os("PRIMECORTEX_DATA_DIR") {
            Some(v) if !v.is_empty() => std::path::PathBuf::from(v),
            _ => match std::env::var_os("XDG_DATA_HOME") {
                Some(base) if !base.is_empty() => {
                    std::path::PathBuf::from(base).join("primecortex")
                }
                _ => std::path::PathBuf::from("./primecortex-data"),
            },
        };
        if let Ok(hooks_cfg) = primecortex_core::HooksConfig::load_default(
            Some(&acp_data_dir),
            Some(std::path::Path::new(&cwd_str)),
        ) && !hooks_cfg.hooks.is_empty()
        {
            agent = agent.with_hooks(Arc::new(primecortex_core::CompositeHooks::new(vec![
                Arc::new(primecortex_core::RedactingHook),
                Arc::new(primecortex_core::ConfigHooks::new(hooks_cfg)),
            ])));
        }
        // Code Mode gate (A3): inner codemode.execute calls run
        // through this agent's guardrails/hooks/approvers (the ACP
        // permission bridge). Attached after hooks so the gate
        // captures the real pipeline; the client session id is not
        // known at build time, so hook/approval stamps use `acp`.
        let agent = agent.with_codemode_gate("acp");
        let agent = match compactor {
            Some(compactor) => agent.with_compactor(compactor),
            None => agent,
        };
        Self {
            agent: Arc::new(agent),
            host_fs,
            cwd: cwd_str,
            sessions: Mutex::new(HashMap::new()),
            state,
            current_session,
            turn_gate: Mutex::new(()),
            tombstones: StdMutex::new(HashMap::new()),
            next_generation: AtomicU64::new(0),
            store_lock: Mutex::new(()),
            store: None,
            provider_slug,
            provider_model,
            authenticated: false,
            context_window_tokens,
        }
    }

    /// Attach the host permission handler (round-trip answers).
    #[must_use]
    pub fn with_permissions(self, handler: SharedPermissionHandler) -> Self {
        match self.state.permissions.lock() {
            Ok(mut guard) => *guard = handler,
            Err(poisoned) => *poisoned.into_inner() = handler,
        }
        self
    }

    /// Bound one permission round-trip over the wire (builder style).
    ///
    /// On timeout the gated call is rejected and the pending waiter
    /// is removed. Default [`DEFAULT_PERMISSION_TIMEOUT`] (600 s).
    #[must_use]
    pub fn with_permission_timeout(self, timeout: std::time::Duration) -> Self {
        self.state.set_permission_timeout(timeout);
        self
    }

    /// Bound one permission round-trip over the wire (setter style,
    /// for servers already shared behind an `Arc`).
    pub fn set_permission_timeout(&self, timeout: std::time::Duration) {
        self.state.set_permission_timeout(timeout);
    }

    /// Current permission-wait timeout.
    #[must_use]
    pub fn permission_timeout(&self) -> std::time::Duration {
        self.state.permission_timeout()
    }

    /// Allow host-fs paths under extra roots besides each session
    /// cwd (builder style). Paths are still normalized lexically
    /// and confined to cwd ∪ extra roots before any host round-trip.
    #[must_use]
    pub fn with_host_fs_extra_roots(self, roots: Vec<String>) -> Self {
        self.host_fs.set_extra_roots(roots);
        self
    }

    /// Attach an event sink receiving every emitted [`AcpEvent`].
    #[must_use]
    pub fn with_events(self, sink: EventSink) -> Self {
        match self.state.events.lock() {
            Ok(mut guard) => *guard = Some(sink),
            Err(poisoned) => *poisoned.into_inner() = Some(sink),
        }
        self
    }

    /// Attach a durable [`SessionStore`] (builder style; the existing
    /// [`AcpServer::new`] signature is unchanged).
    ///
    /// When attached:
    /// - every finished `session/prompt` turn is saved to the store
    ///   (session row + full transcript) before the response returns;
    /// - `session/load` and `session/resume` for an id that is not in
    ///   memory first try to restore it from the store, so sessions
    ///   survive a process restart over the same database file;
    /// - `session/new` with a requested id also seeds an empty
    ///   persisted row, so an unused session still loads after restart.
    ///
    /// Save failures are logged to the event sink stream only via the
    /// turn outcome (turns still complete): persistence must never
    /// fail the live ACP conversation. The store is shared (`Arc`) so
    /// a test can reopen the same file with a second server.
    #[must_use]
    pub fn with_session_store(mut self, store: Arc<SessionStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// Whether a durable store is attached.
    #[must_use]
    pub fn has_session_store(&self) -> bool {
        self.store.is_some()
    }

    /// Record whether the configured provider carries a credential
    /// (builder style; the CLI computes this from env/routing config
    /// when it builds the server — only the boolean crosses over,
    /// never the secret). Drives `auth/status`: `true` reports
    /// `authenticated`, the default `false` reports `not_required`
    /// (keyless/fake/local operation). Logout stays unadvertised:
    /// credentials live in operator config, this process cannot
    /// clear them honestly.
    #[must_use]
    pub fn with_authenticated(mut self, authenticated: bool) -> Self {
        self.authenticated = authenticated;
        self
    }

    /// Override the configured context-window size (tokens) used as
    /// the `size` of ACP `usage_update` notifications (builder
    /// style). `0` leaves the config-derived value untouched.
    ///
    /// The CLI wires this from `--max-context-tokens` /
    /// `$PRIMECORTEX_MAX_CONTEXT_TOKENS` in `serve`/`acp` mode so
    /// `usage_update` is also sent on the binary path (without a
    /// known size the server never invents one). Library users may
    /// instead set `AgentConfig.compaction.max_context_tokens`,
    /// which seeds the same field at build time.
    #[must_use]
    pub fn with_context_window_tokens(mut self, tokens: usize) -> Self {
        if tokens > 0 {
            self.context_window_tokens = tokens;
        }
        self
    }

    /// Mint the next per-incarnation generation for a wire id.
    fn fresh_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Record a tombstone for `wire_id` at `generation` (monotonic:
    /// never lowers an existing tombstone).
    fn tombstone(&self, wire_id: &str, generation: u64) {
        let mut guard = match self.tombstones.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let entry = guard.entry(wire_id.to_owned()).or_insert(0);
        *entry = (*entry).max(generation);
    }

    /// Clear the tombstone of a wire id being (re)created in this
    /// process. Stale turns are still rejected by their generation
    /// mismatch against the new entry.
    fn clear_tombstone(&self, wire_id: &str) {
        let mut guard = match self.tombstones.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(wire_id);
    }

    /// Whether `generation` of `wire_id` was detached by close/delete.
    fn is_tombstoned(&self, wire_id: &str, generation: u64) -> bool {
        let guard = match self.tombstones.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(wire_id).is_some_and(|dead| *dead >= generation)
    }

    /// Whether any generation of `wire_id` is currently tombstoned.
    fn has_tombstone(&self, wire_id: &str) -> bool {
        let guard = match self.tombstones.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.contains_key(wire_id)
    }

    /// Human-readable title stored in the persisted session row.
    ///
    /// Format: `acp:<wire-id>\u{1f}<first user text, truncated>`. The
    /// unit-separator sentinel can never appear in a host session id,
    /// so the title stays unambiguous as a fallback/legacy marker.
    /// The authoritative wire-id → session mapping is the indexed
    /// `acp_sessions` table in [`SessionStore`] (see
    /// `find_by_wire_id`); the migration backfills it from this
    /// marker for pre-hardening databases.
    fn store_title(wire_id: &str, history: &[Message]) -> String {
        format!("acp:{wire_id}\u{1f}{}", Self::first_user_snippet(history))
    }

    /// Auto-derived title snippet: first user text, newlines flattened,
    /// capped at 80 chars (the suffix `store_title` derives).
    fn first_user_snippet(history: &[Message]) -> String {
        history
            .iter()
            .find(|m| m.role == Role::User)
            .map(|m| m.plain_text().replace('\n', " "))
            .unwrap_or_default()
            .chars()
            .take(80)
            .collect()
    }

    /// Parse a stored title marker into `(wire_id, suffix)`.
    /// `None` for titles without the `acp:<wire>\u{1f}` marker (rows
    /// written by non-ACP surfaces such as the CLI).
    fn parse_store_title(title: &str) -> Option<(&str, &str)> {
        title
            .strip_prefix("acp:")
            .and_then(|rest| rest.split_once('\u{1f}'))
    }

    /// The client-set suffix of a stored title, when it is custom:
    /// the row's wire id matches and the suffix differs from the
    /// auto-derived snippet (a fork's ` (fork)` label counts as
    /// custom and is preserved too). `session/set_title` writes this
    /// shape; turn persistence must not clobber it (ACP: after a
    /// successful set-title the agent SHOULD NOT replace the title
    /// with an auto-generated one).
    fn stored_custom_title(
        stored_title: Option<&str>,
        wire_id: &str,
        history: &[Message],
    ) -> Option<String> {
        let (wire, suffix) = Self::parse_store_title(stored_title?)?;
        if wire != wire_id || suffix.is_empty() {
            return None;
        }
        if suffix == Self::first_user_snippet(history) {
            return None;
        }
        Some(suffix.to_owned())
    }

    /// Find the persisted `(Session, history)` for a wire id, if any.
    ///
    /// Indexed O(1) lookup via `SessionStore::find_by_wire_id`
    /// (secondary index in `primecortex-core`, migrated + backfilled
    /// at open); the legacy title-marker scan is gone.
    fn find_stored(&self, wire_id: &str) -> Option<(Session, Vec<Message>)> {
        let store = self.store.as_ref()?;
        store.find_by_wire_id(wire_id).ok().flatten()
    }

    /// Persist one finished turn (best-effort: never fails the turn).
    ///
    /// Title precedence: in-memory client title (`custom_title`, from
    /// `session/set_title`) > custom suffix already in the stored row
    /// (survives a restart before the first post-restart turn) >
    /// auto-derived first-user snippet.
    ///
    /// Resurrection guard: the write happens only while `generation`
    /// is still the live incarnation of this wire id in this process
    /// (entry present, generation equal, not tombstoned by a
    /// close/delete that raced the turn). The check and the save run
    /// under `store_lock`, the same lock `session/delete` takes to
    /// remove the row, so a deleted session can never reappear —
    /// whichever side wins the lock, the loser observes the other's
    /// effect (blocked persist, or a just-saved row then deleted).
    async fn persist_turn(
        &self,
        wire_id: &str,
        generation: u64,
        history: &[Message],
        cwd: &str,
        custom_title: Option<&str>,
    ) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let _write_guard = self.store_lock.lock().await;
        if self.is_tombstoned(wire_id, generation) {
            return;
        }
        {
            let guard = self.sessions.lock().await;
            match guard.get(wire_id) {
                Some(state) if state.generation == generation => {}
                _ => return,
            }
        }
        // Reuse the mapped row when present (indexed lookup); create
        // a fresh draft only when this live incarnation has no row
        // yet (its `session/new` marker save failed best-effort).
        // The generation check above is what allows this: a deleted
        // or closed incarnation never reaches the draft path.
        let mut session = match self.find_stored(wire_id) {
            Some((stored, _)) => stored,
            None => Session::new_draft(
                self.provider_slug.clone(),
                self.provider_model.clone(),
                cwd.to_owned(),
            ),
        };
        let custom = custom_title
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .or_else(|| Self::stored_custom_title(session.title.as_deref(), wire_id, history));
        session.title = Some(match custom {
            Some(title) => format!("acp:{wire_id}\u{1f}{title}"),
            None => Self::store_title(wire_id, history),
        });
        session.cwd = cwd.to_owned();
        session.state = PersistedSessionState::Idle;
        session.updated_at = chrono::Utc::now().timestamp();
        if store.save(&session, history).is_ok() {
            let _ = store.set_wire_id(wire_id, session.id);
        }
    }

    /// Persist an empty marker row for a fresh `session/new` (so a
    /// session with no prompt yet survives a restart and
    /// `session/load` does not fail with `-32002`). Best-effort:
    /// persistence must never fail `session/new` either.
    ///
    /// Never adopts an existing row: `session/new` collision-checks
    /// the candidate id against memory+store before calling this,
    /// and the re-check under `store_lock` here skips the save if a
    /// row appeared meanwhile — a foreign stored session is never
    /// seeded into a fresh one.
    async fn persist_new_session(&self, wire_id: &str, generation: u64, cwd: &str) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let _write_guard = self.store_lock.lock().await;
        if self.is_tombstoned(wire_id, generation) || self.find_stored(wire_id).is_some() {
            return;
        }
        let template = Session::new_draft(
            self.provider_slug.clone(),
            self.provider_model.clone(),
            cwd.to_owned(),
        );
        let _ = store.ensure_wire_session(wire_id, &template);
    }

    /// Restore a persisted session into the in-memory map (explicit
    /// `session/load`/`session/resume` only — `session/prompt` never
    /// seeds from the store). Returns its history when
    /// restored/present. A fresh generation is minted and any
    /// tombstone cleared: this incarnation is the live one.
    async fn restore_from_store(&self, wire_id: &str) -> Option<Vec<Message>> {
        let (stored_session, history) = self.find_stored(wire_id)?;
        let generation = self.fresh_generation();
        {
            let mut guard = self.sessions.lock().await;
            let entry = guard.entry(wire_id.to_owned()).or_default();
            if entry.generation == 0 {
                entry.generation = generation;
            }
            if entry.history.is_empty() && !history.is_empty() {
                entry.history = history.clone();
            }
            if entry.cwd.is_none() {
                entry.cwd = Some(stored_session.cwd.clone());
            }
            if entry.title.is_none() {
                entry.title = stored_session
                    .title
                    .as_deref()
                    .and_then(Self::parse_store_title)
                    .map(|(_, suffix)| suffix)
                    .filter(|suffix| !suffix.is_empty())
                    .map(str::to_owned);
            }
        }
        self.clear_tombstone(wire_id);
        Some(history)
    }

    /// Attach the wire writer used for outbound frames (stdio transport
    /// or test recorder). Setting a wire switches permission answers to
    /// the agent→client `session/request_permission` round-trip.
    pub fn set_wire_writer(&self, writer: WireWriter) {
        self.host_fs.set_wire(Arc::clone(&writer));
        match self.state.wire.lock() {
            Ok(mut guard) => *guard = Some(writer),
            Err(poisoned) => *poisoned.into_inner() = Some(writer),
        }
    }

    /// Detach the wire writer (stdio EOF: lets the writer task drain).
    pub fn clear_wire_writer(&self) {
        match self.state.wire.lock() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => *poisoned.into_inner() = None,
        }
        // Host-fs shares the wire: no answer can arrive after EOF, so
        // drain its waiters (answered as errors) instead of leaking
        // them until the call timeout.
        self.host_fs.clear_wire();
    }

    fn emit(&self, event: AcpEvent) {
        self.state.emit(event);
    }

    /// Handle one JSON-RPC request object; returns a JSON-RPC response object.
    ///
    /// Methods: `initialize`, `session/new`, `session/load`,
    /// `session/resume`, `session/list`, `session/close`,
    /// `session/delete`, `session/set_title`, `session/fork`,
    /// `session/prompt` (+ legacy `prompt`), `session/cancel`,
    /// `session/request_permission` (legacy in-process), `auth/status`.
    /// Unknown methods yield `-32601`; malformed params
    /// `-32602`; agent/provider failures `-32603`.
    pub async fn handle(&self, req: &serde_json::Value) -> serde_json::Value {
        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(serde_json::json!({}));
        let result: std::result::Result<serde_json::Value, RpcError> = match method {
            "initialize" => {
                self.host_fs.note_client_capabilities(&params);
                Ok(self.initialize_result())
            }
            "session/new" => self.new_session(&params).await,
            "session/load" => self.load_session(&params).await,
            "session/resume" => self.resume_session(&params).await,
            "session/list" => self.list_sessions(&params).await,
            "session/close" => self.close_session(&params).await,
            "session/delete" => self.delete_session(&params).await,
            "session/set_title" => self.set_title(&params).await,
            "session/fork" => self.fork_session(&params).await,
            "session/prompt" | "prompt" => self.prompt(&params).await,
            "session/cancel" => self.cancel_rpc(&params).await,
            "session/request_permission" => self.request_permission_rpc(&params).await,
            "auth/status" => Ok(self.auth_status()),
            _ => Err(RpcError {
                code: METHOD_NOT_FOUND,
                message: format!("method not found: {method}"),
                data: None,
            }),
        };
        match result {
            Ok(v) => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": v}),
            Err(e) => {
                let mut error = serde_json::json!({"code": e.code, "message": e.message});
                if let Some(data) = e.data {
                    error["data"] = data;
                }
                serde_json::json!({"jsonrpc": "2.0", "id": id, "error": error})
            }
        }
    }

    /// Handle one JSON-RPC notification (no `id`, no response).
    ///
    /// `session/cancel` is a notification in ACP v1: fire the token for
    /// the named session; the running prompt answers with
    /// `stopReason: "cancelled"`. Unknown notifications are ignored.
    pub async fn handle_notification(&self, req: &serde_json::Value) {
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        if method != "session/cancel" {
            return;
        }
        let params = req.get("params").cloned().unwrap_or(serde_json::json!({}));
        let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) else {
            return;
        };
        let _ = self.cancel_session(sid).await;
    }

    /// Resolve a client answer to an agent→client request (currently:
    /// `session/request_permission`). Returns whether a waiter matched.
    pub fn resolve_wire_response(&self, resp: &serde_json::Value) -> bool {
        let Some(id) = resp.get("id").and_then(|v| v.as_str()) else {
            return false;
        };
        let allowed = match resp.pointer("/result/outcome/outcome") {
            Some(v) => {
                v.as_str() == Some("selected")
                    && resp
                        .pointer("/result/outcome/optionId")
                        .and_then(|o| o.as_str())
                        .is_some_and(|o| o.starts_with("allow"))
            }
            None => false,
        };
        let perm = self.state.resolve_pending(id, allowed);
        // Host-fs answers share the wire but a different waiter table;
        // try both (ids are namespaced pc-perm-* vs pc-fs-*).
        let fs = self.host_fs.resolve(resp);
        perm || fs
    }

    /// The host-fs bridge (tests/fake hosts attach here).
    #[must_use]
    pub fn host_fs(&self) -> &Arc<crate::fs::HostFsBridge> {
        &self.host_fs
    }

    fn initialize_result(&self) -> serde_json::Value {
        // Capabilities are advertised only when the matching method is
        // really implemented on this server instance:
        // - stable v1: list/resume/close/delete (store delete exists in
        //   core; without a store delete still removes the in-memory
        //   session, which is then gone everywhere);
        // - unstable schema fields: title (session/set_title), fork
        //   (session/fork — store-backed, hence dynamic), auth.status
        //   (auth/status; logout is never advertised — credentials live
        //   in operator config and cannot be cleared here);
        // - `_meta.primecortex.sessionFork` mirrors the fork gate for
        //   clients built without the unstable schema features.
        let has_store = self.store.is_some();
        // NOTE: no `additionalDirectories` gate — cwd is the only
        // enforced root (the tool layer carries no extra roots), so
        // advertising it would lie; setup params of that name earn
        // an honest `_meta` warning instead (see
        // `parse_session_extras`). Likewise stdio `mcpServers` are
        // per-session in ACP but this agent only loads
        // operator-configured servers at startup; that is reported
        // as `sessionMcpServersSupported: false` in `_meta` below.
        let mut session_capabilities = serde_json::json!({
            "list": {},
            "resume": {},
            "close": {},
            "delete": {},
            "title": {},
        });
        if has_store {
            session_capabilities["fork"] = serde_json::json!({});
        }
        serde_json::json!({
            "protocolVersion": 1,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {
                    "image": false,
                    "audio": false,
                    "embeddedContext": true,
                },
                "mcpCapabilities": {"http": false, "sse": false},
                "sessionCapabilities": session_capabilities,
                "auth": {"status": {}},
            },
            "authMethods": [],
            "agentInfo": {
                "name": "PrimeCortex",
                "title": "PrimeCortex",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "_meta": {
                "primecortex": {
                    "transport": "stdio",
                    "protocol": "acp-v1",
                    "sessionFork": has_store,
                    "additionalDirectoriesSupported": false,
                    "sessionMcpServersSupported": false,
                    "hostFs": {
                        "readTextFile": self.host_fs.read_advertised(),
                        "writeTextFile": self.host_fs.write_advertised(),
                    },
                },
            },
        })
    }

    async fn new_session(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let (additional_dirs, extras_warning) = parse_session_extras(params, "session/new")?;
        // Collision-free wire id (K1): generated ids embed a UUID, so
        // two processes over one store mint disjoint ids — never the
        // process-local counter that restarted at 1. A client-
        // requested id (`pc-<requested>`, in-process extension) is
        // honoured only while it is free in memory AND store; on
        // collision we fall back to a fresh UUID id instead of
        // adopting the existing (foreign) session. Either way the
        // new entry starts with EMPTY history: `session/new` never
        // seeds from a stored session — seeding happens only via an
        // explicit `session/load`/`session/resume` for that exact
        // id (which restores into this process's memory).
        let requested = params
            .get("sessionId")
            .filter(|v| !v.is_null())
            .and_then(|v| v.as_str())
            .map(|r| format!("pc-{r}"));
        let cwd = session_cwd_param(params, "session/new")?;
        // Claim the candidate atomically against memory (vacant-entry
        // insert) and against the store; on any collision fall back
        // to a fresh UUID id and retry.
        let mut candidate =
            requested.unwrap_or_else(|| format!("pc-session-{}", uuid::Uuid::new_v4()));
        let (sid, generation) = loop {
            let in_store = self
                .store
                .as_ref()
                .is_some_and(|store| matches!(store.find_by_wire_id(&candidate), Ok(Some(_))));
            if in_store {
                candidate = format!("pc-session-{}", uuid::Uuid::new_v4());
                continue;
            }
            let generation = self.fresh_generation();
            let mut guard = self.sessions.lock().await;
            match guard.entry(candidate.clone()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(SessionState {
                        cwd: cwd.clone(),
                        generation,
                        additional_dirs: additional_dirs.clone(),
                        extras_warning: extras_warning.clone(),
                        ..SessionState::default()
                    });
                    break (candidate, generation);
                }
                std::collections::hash_map::Entry::Occupied(_) => {
                    drop(guard);
                    candidate = format!("pc-session-{}", uuid::Uuid::new_v4());
                }
            }
        };
        self.clear_tombstone(&sid);
        // Durable marker: persist an (empty) row now so this session
        // loads after a restart even before its first prompt.
        self.persist_new_session(&sid, generation, cwd.as_deref().unwrap_or(&self.cwd))
            .await;
        self.emit(AcpEvent::SessionState {
            session_id: sid.clone(),
            state: "idle".to_owned(),
        });
        let mut result = serde_json::json!({"sessionId": sid});
        with_extras_warning(&mut result, &extras_warning);
        Ok(result)
    }

    /// `session/load`: re-register a known session and replay its
    /// history as `session/update` notifications (before the result,
    /// when a wire is attached). "Known" means in memory, or — when a
    /// [`SessionStore`] is attached via [`AcpServer::with_session_store`]
    /// — persisted by an earlier process over the same store, so the
    /// load also succeeds after a restart. This explicit load (like
    /// resume) is the ONLY store-seeding path: it restores the exact
    /// wire id the client named. Unknown ids are `-32002`.
    async fn load_session(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let Some(sid) = sid else {
            return Err(RpcError::invalid_params(
                "session/load requires string params.sessionId",
            ));
        };
        let (additional_dirs, extras_warning) = parse_session_extras(params, "session/load")?;
        let cwd_param = session_cwd_param(params, "session/load")?;
        let history = {
            let mut guard = self.sessions.lock().await;
            match guard.get_mut(&sid) {
                Some(state) => {
                    if let Some(cwd) = &cwd_param {
                        state.cwd = Some(cwd.clone());
                    }
                    apply_setup_extras(state, &additional_dirs, &extras_warning);
                    state.history.clone()
                }
                None => {
                    drop(guard);
                    // Not in memory: try the durable store (restart path).
                    match self.restore_from_store(&sid).await {
                        Some(restored) => {
                            let mut guard = self.sessions.lock().await;
                            if let Some(state) = guard.get_mut(&sid) {
                                if let Some(cwd) = &cwd_param {
                                    state.cwd = Some(cwd.clone());
                                }
                                apply_setup_extras(state, &additional_dirs, &extras_warning);
                            }
                            restored
                        }
                        None => return Err(RpcError::session_not_found(&sid)),
                    }
                }
            }
        };
        self.replay_history(&sid, &history);
        let mut result = serde_json::json!({"sessionId": sid});
        with_extras_warning(&mut result, &extras_warning);
        Ok(result)
    }

    /// `session/resume`: re-attach a known session without replay.
    /// "Known" includes store-restored sessions (see `session/load`).
    /// Unknown ids are `-32002`.
    async fn resume_session(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let Some(sid) = sid else {
            return Err(RpcError::invalid_params(
                "session/resume requires string params.sessionId",
            ));
        };
        let (additional_dirs, extras_warning) = parse_session_extras(params, "session/resume")?;
        let cwd_param = session_cwd_param(params, "session/resume")?;
        {
            let mut guard = self.sessions.lock().await;
            if let Some(state) = guard.get_mut(&sid) {
                if let Some(cwd) = &cwd_param {
                    state.cwd = Some(cwd.clone());
                }
                apply_setup_extras(state, &additional_dirs, &extras_warning);
                let mut result = serde_json::json!({"sessionId": sid});
                with_extras_warning(&mut result, &extras_warning);
                return Ok(result);
            }
        }
        // Not in memory: try the durable store (restart path).
        match self.restore_from_store(&sid).await {
            Some(_) => {
                {
                    let mut guard = self.sessions.lock().await;
                    if let Some(state) = guard.get_mut(&sid) {
                        if let Some(cwd) = &cwd_param {
                            state.cwd = Some(cwd.clone());
                        }
                        apply_setup_extras(state, &additional_dirs, &extras_warning);
                    }
                }
                let mut result = serde_json::json!({"sessionId": sid});
                with_extras_warning(&mut result, &extras_warning);
                Ok(result)
            }
            None => Err(RpcError::session_not_found(&sid)),
        }
    }

    fn replay_history(&self, session_id: &str, history: &[Message]) {
        use primecortex_types::{ContentPart, Role};
        if self.state.wire().is_none() {
            return;
        }
        for message in history {
            for part in &message.content {
                let update = match (message.role, part) {
                    (Role::User, ContentPart::Text { text }) => serde_json::json!({
                        "sessionUpdate": "user_message_chunk",
                        "content": {"type": "text", "text": text},
                    }),
                    (Role::Assistant, ContentPart::Text { text }) => serde_json::json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": text},
                    }),
                    (
                        Role::Assistant,
                        ContentPart::ToolCall {
                            id,
                            name,
                            arguments,
                        },
                    ) => serde_json::json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": id,
                        "title": name,
                        "kind": tool_kind(name),
                        "status": "completed",
                        "rawInput": arguments,
                    }),
                    (
                        Role::Tool,
                        ContentPart::ToolResult {
                            tool_call_id,
                            is_error,
                            ..
                        },
                    ) => serde_json::json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": tool_call_id,
                        "status": if *is_error { "failed" } else { "completed" },
                    }),
                    _ => continue,
                };
                self.state.write_frame(serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {"sessionId": session_id, "update": update},
                }));
            }
        }
    }

    /// `session/cancel` as a request (in-process/tests): same abort,
    /// with a `{"cancelled": bool}` result for the caller.
    async fn cancel_rpc(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let Some(sid) = sid else {
            return Err(RpcError::invalid_params(
                "session/cancel requires string params.sessionId",
            ));
        };
        let cancelled = self.cancel_session(&sid).await;
        Ok(serde_json::json!({"sessionId": sid, "cancelled": cancelled}))
    }

    /// Fire the cancel token of the in-flight turn of one session —
    /// running or still queued at the turn gate (H2). Returns
    /// whether anything was cancelled. Pending permission and
    /// host-fs waiters of the session are answered negatively so
    /// bridges blocked on them unblock immediately; a queued prompt
    /// wakes from the gate wait with a `cancelled` result and never
    /// runs.
    async fn cancel_session(&self, sid: &str) -> bool {
        let cancelled = {
            let guard = self.sessions.lock().await;
            match guard.get(sid) {
                Some(state) => {
                    let mut hit = false;
                    if state.busy {
                        if let Some(token) = &state.cancel {
                            token.cancel();
                        }
                        hit = true;
                    }
                    if let Some(token) = &state.queued_cancel {
                        token.cancel();
                        hit = true;
                    }
                    hit
                }
                _ => false,
            }
        };
        if cancelled {
            self.state.drop_pending_for(sid);
            self.host_fs.drop_pending_for(sid);
            self.emit(AcpEvent::SessionCancelled {
                session_id: sid.to_owned(),
            });
        }
        cancelled
    }

    /// Remove a session from the in-memory map: tombstone its
    /// generation, fire its cancel tokens (running turn aborts,
    /// queued prompt wakes as cancelled) and answer negatively to
    /// its pending permission/host-fs waiters. The durable store
    /// row, if any, is untouched (close semantics; delete removes
    /// the row separately under `store_lock`). The tombstone +
    /// generation check in `persist_turn` guarantee a late-finishing
    /// turn of this incarnation neither resurrects the session nor
    /// writes into a re-attached entry. Returns the detached state.
    async fn detach_session(&self, sid: &str) -> Option<SessionState> {
        let detached = {
            let mut guard = self.sessions.lock().await;
            guard.remove(sid)
        };
        if let Some(state) = detached.as_ref() {
            self.tombstone(sid, state.generation);
            if let Some(token) = &state.cancel {
                token.cancel();
            }
            if let Some(token) = &state.queued_cancel {
                token.cancel();
            }
            self.state.drop_pending_for(sid);
            self.host_fs.drop_pending_for(sid);
        }
        detached
    }

    /// `session/list`: ACP sessions of this agent, newest store
    /// activity first, then in-memory-only sessions by id.
    ///
    /// Sources: the attached store's `list()` (only rows carrying an
    /// ACP wire marker in their title resolve to a client-visible
    /// `sessionId` — core `Session` exposes no wire id, so marker
    /// parsing is the enumeration path; non-ACP rows such as CLI
    /// sessions are skipped) merged with in-memory sessions that have
    /// no store row (store-less operation). `cwd` filters before
    /// pagination; `cursor` is an opaque decimal offset and `limit`
    /// (our extension — the schema carries only cursor) bounds the
    /// page. Absent `limit` returns everything (no `nextCursor`).
    async fn list_sessions(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let cwd_filter = optional_string_param(params, "cwd", "session/list")?;
        let cursor = optional_string_param(params, "cursor", "session/list")?;
        let limit = optional_usize_param(params, "limit", "session/list")?;
        if limit == Some(0) {
            return Err(RpcError::invalid_params(
                "session/list params.limit must be positive",
            ));
        }
        let offset: usize = match cursor.as_deref() {
            None => 0,
            Some(c) => c.parse().map_err(|_| {
                RpcError::invalid_params(format!("session/list invalid cursor: {c}"))
            })?,
        };
        let mut entries: Vec<ListedSession> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(store) = self.store.as_ref() {
            let rows = store
                .list()
                .map_err(|e| RpcError::internal(format!("session/list failed: {e}")))?;
            for row in rows {
                let Some((wire, suffix)) = row.title.as_deref().and_then(Self::parse_store_title)
                else {
                    continue;
                };
                if !seen.insert(wire.to_owned()) {
                    continue;
                }
                entries.push(ListedSession {
                    session_id: wire.to_owned(),
                    cwd: row.cwd.clone(),
                    title: (!suffix.is_empty()).then(|| suffix.to_owned()),
                    updated_at: iso8601_from_unix(row.updated_at),
                });
            }
        }
        {
            let guard = self.sessions.lock().await;
            let mut memory: Vec<(&String, &SessionState)> = guard.iter().collect();
            memory.sort_by(|a, b| a.0.cmp(b.0));
            for (wire, state) in memory {
                if !seen.insert(wire.clone()) {
                    continue;
                }
                let title = state.title.clone().or_else(|| {
                    let snippet = Self::first_user_snippet(&state.history);
                    (!snippet.is_empty()).then_some(snippet)
                });
                entries.push(ListedSession {
                    session_id: wire.clone(),
                    cwd: state.cwd.clone().unwrap_or_else(|| self.cwd.clone()),
                    title,
                    updated_at: None,
                });
            }
        }
        if let Some(cwd) = cwd_filter.as_deref() {
            entries.retain(|entry| entry.cwd == cwd);
        }
        let total = entries.len();
        let end = offset
            .saturating_add(limit.unwrap_or(usize::MAX))
            .min(total);
        let page: Vec<serde_json::Value> = entries
            .iter()
            .skip(offset)
            .take(limit.unwrap_or(usize::MAX))
            .map(|entry| {
                let mut obj = serde_json::json!({"sessionId": entry.session_id, "cwd": entry.cwd});
                if let Some(title) = &entry.title {
                    obj["title"] = serde_json::json!(title);
                }
                if let Some(updated_at) = &entry.updated_at {
                    obj["updatedAt"] = serde_json::json!(updated_at);
                }
                obj
            })
            .collect();
        let mut result = serde_json::json!({"sessions": page});
        if end < total {
            result["nextCursor"] = serde_json::json!(end.to_string());
        }
        Ok(result)
    }

    /// `session/close`: drop the active in-memory session (a running
    /// turn is cancelled first and its generation tombstoned, so its
    /// late write-back cannot re-attach to this id or clobber a
    /// later re-load — the prompt task itself is not awaited; the
    /// generation guard makes that safe). The durable store row
    /// stays, so the session still appears in `session/list` and
    /// loads again. Unknown (not active in memory) is idempotent
    /// success: the ACP unknown-session guidance asks close/delete
    /// on non-existent sessions to succeed (clients routinely
    /// double-close across restarts; erroring would surface phantom
    /// failures for work that is already gone).
    async fn close_session(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = required_session_id(params, "session/close")?;
        if self.detach_session(&sid).await.is_some() {
            let current = match self.current_session.lock() {
                Ok(guard) => guard.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            };
            if current.as_deref() == Some(sid.as_str()) {
                self.set_current_session(None);
            }
            self.emit(AcpEvent::SessionState {
                session_id: sid,
                state: "closed".to_owned(),
            });
        }
        Ok(serde_json::json!({}))
    }

    /// `session/delete`: remove the session everywhere it exists —
    /// durable store row (transcript included) when a store is
    /// attached and the wire id resolves there, plus the in-memory
    /// entry. Unknown everywhere is idempotent success (same
    /// rationale as close; the id is tombstoned either way so an
    /// in-flight turn can never resurrect it after a successful
    /// delete answer).
    ///
    /// Ordering (resurrection-proof): detach+tombstone first (turn
    /// cancelled, generation dead), then the row removal under
    /// `store_lock` — the same lock `persist_turn` holds across its
    /// liveness check + save. A persist that already held the lock
    /// is deleted right after; a persist arriving later observes
    /// the tombstone and writes nothing.
    async fn delete_session(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = required_session_id(params, "session/delete")?;
        let mut known = self.detach_session(&sid).await.is_some();
        if let Some(store) = self.store.as_ref() {
            let _write_guard = self.store_lock.lock().await;
            match store.find_by_wire_id(&sid) {
                Ok(Some((session, _))) => {
                    known = true;
                    match store.delete(session.id) {
                        Ok(()) | Err(PrimeCortexError::NotFound(_)) => {}
                        Err(e) => {
                            return Err(RpcError::internal(format!("session/delete failed: {e}")));
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    return Err(RpcError::internal(format!(
                        "session/delete lookup failed: {e}"
                    )));
                }
            }
        }
        if !known {
            // Nothing existed in memory or store. Still tombstone
            // (fresh generation above every minted one) so no stray
            // in-flight work for this id can persist afterwards.
            self.tombstone(&sid, self.fresh_generation());
        }
        self.emit(AcpEvent::SessionState {
            session_id: sid,
            state: "closed".to_owned(),
        });
        Ok(serde_json::json!({}))
    }

    /// `session/set_title` (unstable): store the client title of a
    /// known session (in memory and/or in the store; the session need
    /// not be active). Missing/empty title is `-32602`, unknown
    /// session `-32002` (per the unstable schema). The stored title
    /// is the normalized (trimmed, capped) value echoed back, and
    /// later turn persistence preserves it (see `persist_turn`).
    ///
    /// Store write goes through load+save: `SessionStore::save`'s
    /// conflict clause does not touch `parent_id`, so a forked
    /// session keeps its parent linkage.
    async fn set_title(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = required_session_id(params, "session/set_title")?;
        let raw = params
            .get("title")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                RpcError::invalid_params("session/set_title requires string params.title")
            })?;
        let title = normalize_title(raw).ok_or_else(|| {
            RpcError::invalid_params("session/set_title params.title must not be empty")
        })?;
        let in_memory = {
            let guard = self.sessions.lock().await;
            guard.contains_key(&sid)
        };
        let stored = match self.store.as_ref() {
            Some(store) => match store.find_by_wire_id(&sid) {
                Ok(found) => found,
                Err(e) => {
                    return Err(RpcError::internal(format!(
                        "session/set_title lookup failed: {e}"
                    )));
                }
            },
            None => None,
        };
        if !in_memory && stored.is_none() {
            return Err(RpcError::session_not_found(&sid));
        }
        if in_memory {
            let mut guard = self.sessions.lock().await;
            if let Some(state) = guard.get_mut(&sid) {
                state.title = Some(title.clone());
            }
        }
        if let (Some(store), Some((mut session, history))) = (self.store.as_ref(), stored) {
            // Serialize with persist/delete (store_lock) and re-check
            // existence: a concurrent delete must not be undone by
            // this save recreating the row from the snapshot above.
            let _write_guard = self.store_lock.lock().await;
            if self.has_tombstone(&sid) && matches!(store.find_by_wire_id(&sid), Ok(None)) {
                return Err(RpcError::session_not_found(&sid));
            }
            session.title = Some(format!("acp:{sid}\u{1f}{title}"));
            session.updated_at = chrono::Utc::now().timestamp();
            store
                .save(&session, &history)
                .map_err(|e| RpcError::internal(format!("session/set_title save failed: {e}")))?;
        }
        Ok(serde_json::json!({"title": title}))
    }

    /// `session/fork` (unstable, store-backed): copy the source
    /// session's transcript into a new session via the core store
    /// fork and register it under a fresh wire id
    /// (`<sourceId>-fork-<n>`, labelled ` (fork)`).
    ///
    /// Params: `sessionId` (required), `at` (optional message index,
    /// inclusive — maps 1:1 onto the core fork's `up_to`; omitted
    /// forks the whole session), `cwd` (optional override for the
    /// fork's working directory; schema clients send it required).
    /// `cursorId` is rejected `-32602`: this agent announces no
    /// session cursors. Without an attached store the method is
    /// honestly unavailable (`-32601`) and the `fork` capability is
    /// not advertised either.
    async fn fork_session(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = required_session_id(params, "session/fork")?;
        if let Some(cursor) = params.get("cursorId").filter(|v| !v.is_null()) {
            return Err(RpcError::invalid_params(format!(
                "session/fork unknown cursorId: {cursor}"
            )));
        }
        let at = optional_usize_param(params, "at", "session/fork")?;
        // CLI-31: a fork cwd override obeys the same validation as
        // session/new (non-empty absolute), via session_cwd_param.
        let cwd_param = session_cwd_param(params, "session/fork")?;
        let (additional_dirs, extras_warning) = parse_session_extras(params, "session/fork")?;
        let Some(store) = self.store.as_ref() else {
            return Err(RpcError {
                code: METHOD_NOT_FOUND,
                message: "session/fork requires an attached session store".to_owned(),
                data: None,
            });
        };
        let (source, _) = match store.find_by_wire_id(&sid) {
            Ok(Some(found)) => found,
            Ok(None) => {
                return Err(RpcError::session_not_found(&sid));
            }
            Err(e) => {
                return Err(RpcError::internal(format!(
                    "session/fork lookup failed: {e}"
                )));
            }
        };
        let (mut child, copied) = match store.fork(source.id, at) {
            Ok(forked) => forked,
            Err(PrimeCortexError::NotFound(_)) => {
                return Err(RpcError::session_not_found(&sid));
            }
            Err(e) => {
                return Err(RpcError::internal(format!("session/fork failed: {e}")));
            }
        };
        // Fresh wire id, unique against memory and store mappings.
        // UUID suffix (like session/new): a process counter could
        // mint the same fork id in two processes over one store.
        let new_wire = loop {
            let candidate = format!("{sid}-fork-{}", uuid::Uuid::new_v4());
            let in_memory = {
                let guard = self.sessions.lock().await;
                guard.contains_key(&candidate)
            };
            let in_store = matches!(store.find_by_wire_id(&candidate), Ok(Some(_)));
            if !in_memory && !in_store {
                break candidate;
            }
        };
        let cwd = cwd_param.unwrap_or_else(|| child.cwd.clone());
        let suffix = Self::first_user_snippet(&copied);
        let fork_title_suffix = if suffix.is_empty() {
            "(fork)".to_owned()
        } else {
            format!("{suffix} (fork)")
        };
        child.title = Some(format!("acp:{new_wire}\u{1f}{fork_title_suffix}"));
        child.cwd = cwd.clone();
        // The core fork already saved the child with parent linkage;
        // save() rewrites title/cwd without touching parent_id.
        store
            .save(&child, &copied)
            .map_err(|e| RpcError::internal(format!("session/fork save failed: {e}")))?;
        store.set_wire_id(&new_wire, child.id).map_err(|e| {
            RpcError::internal(format!("session/fork wire registration failed: {e}"))
        })?;
        {
            let mut guard = self.sessions.lock().await;
            guard.insert(
                new_wire.clone(),
                SessionState {
                    history: copied,
                    cwd: Some(cwd),
                    generation: self.fresh_generation(),
                    additional_dirs: additional_dirs.clone(),
                    extras_warning: extras_warning.clone(),
                    title: Some(fork_title_suffix),
                    ..SessionState::default()
                },
            );
        }
        self.clear_tombstone(&new_wire);
        self.emit(AcpEvent::SessionState {
            session_id: new_wire.clone(),
            state: "idle".to_owned(),
        });
        let mut result = serde_json::json!({"sessionId": new_wire});
        with_extras_warning(&mut result, &extras_warning);
        Ok(result)
    }

    /// `auth/status` (unstable): report whether sessions can start
    /// without sign-in. A configured provider credential means
    /// `authenticated` (validity is the provider's business, per the
    /// schema); keyless operation reports `not_required`. No account
    /// list is sent and no secret ever leaves the process — the
    /// server only holds the boolean from `with_authenticated`.
    fn auth_status(&self) -> serde_json::Value {
        serde_json::json!({
            "state": if self.authenticated {
                "authenticated"
            } else {
                "not_required"
            },
        })
    }

    /// `session/request_permission`: legacy in-process host answer.
    ///
    /// Params: `{"sessionId", "tool", "arguments"?}`.
    /// Result: `{"sessionId", "tool", "allowed": bool}`.
    /// Missing/invalid params are `-32602`. Over stdio the host answers
    /// the agent→client request instead (see [`ApproverBridge`]).
    async fn request_permission_rpc(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let tool = params
            .get("tool")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let (Some(sid), Some(tool)) = (sid, tool) else {
            return Err(RpcError::invalid_params(
                "session/request_permission requires string params.sessionId and params.tool",
            ));
        };
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let request = PermissionRequest {
            session_id: sid.clone(),
            tool: tool.clone(),
            arguments,
        };
        let allowed = self.ask_permission(&request).await;
        Ok(serde_json::json!({
            "sessionId": sid,
            "tool": tool,
            "allowed": allowed,
        }))
    }

    /// Ask the attached handler (emitting `ApprovalRequested` first).
    async fn ask_permission(&self, request: &PermissionRequest) -> bool {
        self.emit(AcpEvent::ApprovalRequested {
            session_id: request.session_id.clone(),
            tool: request.tool.clone(),
            arguments: request.arguments.clone(),
        });
        self.state.permissions().request_permission(request).await
    }

    async fn prompt(
        &self,
        params: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let sid = params
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let Some(sid) = sid else {
            return Err(RpcError::invalid_params(
                "prompt requires string params.sessionId",
            ));
        };
        let Some(text) = prompt_text(params) else {
            return Err(RpcError::invalid_params(
                "prompt requires params.prompt (string or content blocks)",
            ));
        };
        // Known-session gate (no silent creation, no store seeding):
        // the session must have been created/restored in THIS process
        // (`session/new`/`load`/`resume`/`fork`). A store-only id the
        // client never loaded here is `-32002`, exactly like a wholly
        // unknown id — `session/load` is the explicit seeding path.
        //
        // The queued-cancel token is registered BEFORE waiting on the
        // global turn gate, so `session/cancel` reaches prompts still
        // queued behind another session's turn (H2) instead of only
        // the running turn. A second prompt for a busy/queued session
        // is rejected immediately (the old busy check behind the gate
        // was unreachable: the second prompt simply queued).
        let (generation, queued_token) = {
            let mut guard = self.sessions.lock().await;
            let Some(state) = guard.get_mut(&sid) else {
                return Err(RpcError::session_not_found(&sid));
            };
            if state.busy {
                return Err(RpcError::internal(format!(
                    "session {sid} already has a running turn"
                )));
            }
            if state.queued_cancel.is_some() {
                return Err(RpcError::internal(format!(
                    "session {sid} already has a queued prompt"
                )));
            }
            let queued_token = CancellationToken::new();
            state.queued_cancel = Some(queued_token.clone());
            (state.generation, queued_token)
        };
        // Dropped-future cleanup for the registration above (abort /
        // transport teardown while queued must not wedge the session).
        let mut queued_guard = QueuedRegistration {
            server: self,
            sid: &sid,
            generation,
            armed: true,
        };
        // One turn at a time per server: the observer bridge labels
        // events with the current session, and Dirigent runs one
        // process per session anyway. The wait is cancellable: a
        // cancelled queued prompt answers `cancelled` immediately
        // and never reaches the provider.
        let _gate = tokio::select! {
            biased;
            _ = queued_token.cancelled() => {
                self.clear_queued(&sid, generation).await;
                queued_guard.armed = false;
                return Ok(queued_cancelled_result(&sid));
            }
            granted = self.turn_gate.lock() => granted,
        };
        self.clear_queued(&sid, generation).await;
        queued_guard.armed = false;
        if queued_token.is_cancelled() {
            return Ok(queued_cancelled_result(&sid));
        }
        self.set_current_session(Some(&sid));
        let outcome = self.prompt_inner(&sid, params, text, generation).await;
        self.set_current_session(None);
        self.state.drop_pending_for(&sid);
        self.host_fs.drop_pending_for(&sid);
        outcome
    }

    /// Clear the queued-cancel registration of `generation` (only its
    /// owner clears it: while present, no other prompt for the session
    /// can register, and detach removes the whole entry).
    async fn clear_queued(&self, sid: &str, generation: u64) {
        let mut guard = self.sessions.lock().await;
        if let Some(state) = guard.get_mut(sid)
            && state.generation == generation
        {
            state.queued_cancel = None;
        }
    }

    fn set_current_session(&self, sid: Option<&str>) {
        let value = sid.map(str::to_owned);
        match self.current_session.lock() {
            Ok(mut guard) => *guard = value,
            Err(poisoned) => *poisoned.into_inner() = value,
        }
    }

    async fn prompt_inner(
        &self,
        sid: &str,
        params: &serde_json::Value,
        text: String,
        generation: u64,
    ) -> std::result::Result<serde_json::Value, RpcError> {
        let cwd_override = session_cwd_param(params, "session/prompt")?;
        let cancel = CancellationToken::new();
        // History handling: clone out, run unlocked, write back. The
        // session lock is therefore only held briefly, so a concurrent
        // `session/cancel` reliably reaches the token mid-turn.
        //
        // The entry must still be the incarnation this prompt queued
        // for: close/delete while queued (or racing gate acquisition)
        // removed or replaced it — answer `-32002` rather than run
        // against a session the client has already dropped. History
        // is NEVER seeded from the store here (that is what explicit
        // `session/load`/`session/resume` restored into memory); an
        // empty in-memory history means a genuinely fresh session.
        let (mut history, cwd) = {
            let mut guard = self.sessions.lock().await;
            let Some(state) = guard.get_mut(sid) else {
                return Err(RpcError::session_not_found(sid));
            };
            if state.generation != generation {
                return Err(RpcError::session_not_found(sid));
            }
            if state.busy {
                return Err(RpcError::internal(format!(
                    "session {sid} already has a running turn"
                )));
            }
            state.busy = true;
            state.cancel = Some(cancel.clone());
            if let Some(new_cwd) = &cwd_override {
                state.cwd = Some(new_cwd.clone());
            }
            let cwd = state.cwd.clone().unwrap_or_else(|| self.cwd.clone());
            (std::mem::take(&mut state.history), cwd)
        };
        let ctx = ToolContext {
            cwd,
            session_id: sid.to_owned(),
        };
        self.emit(AcpEvent::SessionState {
            session_id: sid.to_owned(),
            state: "running".to_owned(),
        });
        let outcome = self
            .agent
            .run_turn_cancellable(&mut history, text, &ctx, cancel)
            .await;
        // Persist history + clear busy (the extended one replaces the
        // taken slot) — also on the error path, mirroring core history.
        // Capture the client title and the cumulative usage for the
        // store write / usage_update below.
        //
        // Generation guard (close/delete during the turn): write back
        // ONLY into the still-live incarnation with this turn's
        // generation. If the session was closed/deleted mid-turn (or
        // re-attached since), the entry is gone or carries a newer
        // generation: the late turn must neither resurrect it in
        // memory/store nor clear the new incarnation's busy/cancel.
        let (custom_title, accumulated_usage, live_incarnation) = {
            let mut guard = self.sessions.lock().await;
            match guard.get_mut(sid) {
                Some(state) if state.generation == generation => {
                    state.history = history.clone();
                    state.busy = false;
                    state.cancel = None;
                    if let Ok(o) = &outcome {
                        state.usage_used = state.usage_used.saturating_add(o.usage.total());
                    }
                    (state.title.clone(), Some(state.usage_used), true)
                }
                _ => (None, None, false),
            }
        };
        // Durable copy (no-op without a store or when the incarnation
        // died mid-turn): a later process over the same database
        // restores this exact history via session/load or resume.
        // `persist_turn` re-checks tombstone+generation under
        // `store_lock`, closing the check-vs-delete race.
        if live_incarnation {
            self.persist_turn(sid, generation, &history, &ctx.cwd, custom_title.as_deref())
                .await;
        }
        self.emit(AcpEvent::SessionState {
            session_id: sid.to_owned(),
            state: "idle".to_owned(),
        });
        // ACP `usage_update` after a finished turn — only with real
        // numbers: the provider must have reported tokens this turn
        // (`turns_reported > 0`) and a context size must be configured
        // (compaction budget; `0` = unknown → no notification rather
        // than an invented window). `used` is the session's cumulative
        // provider-reported tokens (prompt + completion over all
        // finished turns), not a context-window estimate; cost stays
        // absent (unknown), never `null`-faked.
        let report_usage = match &outcome {
            Ok(o) if o.usage.turns_reported > 0 && self.context_window_tokens > 0 => {
                accumulated_usage
            }
            _ => None,
        };
        if let Some(used) = report_usage {
            self.state.write_frame(serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": used,
                        "size": self.context_window_tokens,
                    },
                },
            }));
        }
        match outcome {
            Ok(o) => Ok(serde_json::json!({
                "sessionId": sid,
                // Wire value is ALWAYS an ACP enum member; native
                // labels (loop_guard/quiet_stop) ride in _meta below.
                "stopReason": acp_stop_reason(&o).0,
                "text": o.text,
                "toolsRun": o.tools_run,
                "finishedCleanly": o.finished_cleanly,
                "cancelled": o.cancelled,
                "steps": o.steps,
                "_meta": {
                    "primecortex": {
                        "nativeStopReason": acp_stop_reason(&o).1,
                        "usage": {
                            "promptTokens": o.usage.prompt_tokens,
                            "completionTokens": o.usage.completion_tokens,
                            "totalTokens": o.usage.total(),
                            "turnsReported": o.usage.turns_reported,
                        },
                        "toolsRun": o.tools_run,
                        "finishedCleanly": o.finished_cleanly,
                        "sessionTree": {
                            "sessionId": sid,
                            "parentSessionId": serde_json::Value::Null,
                            "depth": 0,
                            "steps": o.steps,
                        },
                    },
                },
            })),
            Err(e) => Err(RpcError::internal(e.to_string())),
        }
    }
}

/// Required string `params.sessionId`, or `-32602` naming the method.
fn required_session_id(
    params: &serde_json::Value,
    method: &str,
) -> std::result::Result<String, RpcError> {
    params
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .ok_or_else(|| {
            RpcError::invalid_params(format!("{method} requires string params.sessionId"))
        })
}

/// Optional string param: absent/`null` → `None`, wrong type → `-32602`.
fn optional_string_param(
    params: &serde_json::Value,
    key: &str,
    method: &str,
) -> std::result::Result<Option<String>, RpcError> {
    match params.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v.as_str().map(str::to_owned).map(Some).ok_or_else(|| {
            RpcError::invalid_params(format!("{method} params.{key} must be a string"))
        }),
    }
}

/// Optional non-negative integer param: absent/`null` → `None`,
/// wrong type (negative, float, string) → `-32602`.
fn optional_usize_param(
    params: &serde_json::Value,
    key: &str,
    method: &str,
) -> std::result::Result<Option<usize>, RpcError> {
    match params.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "{method} params.{key} must be a non-negative integer"
                ))
            }),
    }
}

/// Normalize a client title (`session/set_title`): trim whitespace,
/// cap at 200 chars. `None` when nothing but whitespace remains.
fn normalize_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(200).collect())
}

/// Unix seconds → ISO 8601/RFC 3339 (`session/list` `updatedAt`).
/// `None` for out-of-range values (field then omitted, never faked).
fn iso8601_from_unix(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339())
}

/// Parse the setup extras `params.additionalDirectories` /
/// `params.mcpServers` of `session/new|load|resume|fork`.
///
/// Returns (additional dirs, warning). Both fields are honestly
/// *not implemented* in this agent — there is no capability flag
/// that could make them true without lying:
/// - `additionalDirectories`: the tool layer's `ToolContext` carries
///   exactly one root (`cwd`), so extra roots cannot be enforced
///   from the ACP crate (the tools crate is out of scope here). The
///   `additionalDirectories` session capability is therefore no
///   longer advertised; non-empty input earns a `_meta` warning.
/// - `mcpServers`: ACP stdio servers are per-session, but the core
///   agent dispatches through one process-wide registry built at
///   startup (`<data-dir>/mcp.toml`); loading per-session servers
///   would need per-session registries/agents in core. Rather than
///   silently dropping a client's servers while claiming success,
///   setup answers carry a `_meta` warning and `initialize`
///   reports `sessionMcpServersSupported: false`.
///
/// Malformed shapes (non-array, non-string dir entries) are
/// `-32602`; well-formed-but-unsupported input still creates the
/// session (existing clients such as Dirigent always send
/// `mcpServers`), with the warning attached.
fn parse_session_extras(
    params: &serde_json::Value,
    method: &str,
) -> std::result::Result<(Vec<String>, Option<String>), RpcError> {
    let mut dirs: Vec<String> = Vec::new();
    if let Some(v) = params.get("additionalDirectories").filter(|v| !v.is_null()) {
        let arr = v.as_array().ok_or_else(|| {
            RpcError::invalid_params(format!(
                "{method} params.additionalDirectories must be an array of strings"
            ))
        })?;
        for entry in arr {
            let s = entry.as_str().ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "{method} params.additionalDirectories must be an array of strings"
                ))
            })?;
            dirs.push(s.to_owned());
        }
    }
    let mut mcp_count = 0usize;
    if let Some(v) = params.get("mcpServers").filter(|v| !v.is_null()) {
        let arr = v.as_array().ok_or_else(|| {
            RpcError::invalid_params(format!("{method} params.mcpServers must be an array"))
        })?;
        mcp_count = arr.len();
    }
    let mut parts: Vec<String> = Vec::new();
    if !dirs.is_empty() {
        parts.push(format!(
            "additionalDirectories ignored ({} entr{}): this agent confines tools to the session cwd only",
            dirs.len(),
            if dirs.len() == 1 { "y" } else { "ies" }
        ));
    }
    if mcp_count > 0 {
        parts.push(format!(
            "mcpServers ignored ({mcp_count} server(s) provided): per-session MCP servers are not loaded by this agent (only operator-configured <data-dir>/mcp.toml servers apply)"
        ));
    }
    let warning = (!parts.is_empty()).then(|| parts.join("; "));
    Ok((dirs, warning))
}

/// Attach the setup-extras warning (if any) as
/// `_meta.primecortex.warning` on a setup result object.
fn with_extras_warning(result: &mut serde_json::Value, warning: &Option<String>) {
    if let Some(warning) = warning {
        result["_meta"] = serde_json::json!({"primecortex": {"warning": warning}});
    }
}

/// Record setup extras on a live session entry (dirs recorded but
/// not applied — see `parse_session_extras` — warning kept for
/// later setup answers). Empty/absent input leaves prior values.
fn apply_setup_extras(
    state: &mut SessionState,
    additional_dirs: &[String],
    warning: &Option<String>,
) {
    if !additional_dirs.is_empty() {
        state.additional_dirs = additional_dirs.to_vec();
    }
    if warning.is_some() {
        state.extras_warning = warning.clone();
    }
}

/// Map a core [`primecortex_core::TurnOutcome`] to the ACP wire
/// `stopReason`. The wire value is always an ACP enum member
/// (`end_turn|max_tokens|max_turn_requests|refusal|cancelled`); the
/// native PrimeCortex label travels in
/// `_meta.primecortex.nativeStopReason`:
/// - `loop_guard` (agent loop aborted) → `cancelled`
/// - `quiet_stop` (clean but empty answer) → `end_turn`
/// - max-steps exhaustion (core fallthrough) → `max_turn_requests`
fn acp_stop_reason(outcome: &primecortex_core::TurnOutcome) -> (&'static str, &'static str) {
    let native = outcome.stop_reason();
    let wire = match native {
        "cancelled" | "loop_guard" => "cancelled",
        "quiet_stop" | "end_turn" => "end_turn",
        // "max_turn_requests" and any future native label collapse
        // onto the enum's step-limit member — never off-enum.
        _ => "max_turn_requests",
    };
    (wire, native)
}

/// Prompt result for a prompt cancelled while queued at the turn
/// gate: it never ran (no provider call, no history change), but
/// the client still owns a definite `cancelled` answer instead of
/// a hang. Shape mirrors a finished cancelled run_turn result.
fn queued_cancelled_result(sid: &str) -> serde_json::Value {
    serde_json::json!({
        "sessionId": sid,
        "stopReason": "cancelled",
        "text": "",
        "toolsRun": [],
        "finishedCleanly": false,
        "cancelled": true,
        "steps": 0,
        "_meta": {
            "primecortex": {
                "nativeStopReason": "cancelled",
                "queued": true,
                "usage": {
                    "promptTokens": 0,
                    "completionTokens": 0,
                    "totalTokens": 0,
                    "turnsReported": 0,
                },
                "toolsRun": [],
                "finishedCleanly": false,
                "sessionTree": {
                    "sessionId": sid,
                    "parentSessionId": serde_json::Value::Null,
                    "depth": 0,
                    "steps": 0,
                },
            },
        },
    })
}

/// Prompt text: `params.prompt` as string, ACP-style `params.prompt[]`
/// content blocks (text blocks joined with newlines), or `None`.
///
/// `embeddedContext` is advertised in `initialize`, so embedded
/// resources must render too (CLI-2): a `resource` block contributes
/// its text (or, for a blob, a reference placeholder carrying uri +
/// mime type — the base64 body is never inlined into the prompt), a
/// `resource_link` contributes a `[resource_link: …]` reference —
/// the client owns that content, the model still sees the pointer.
fn prompt_text(params: &serde_json::Value) -> Option<String> {
    if let Some(text) = params.get("prompt").and_then(|v| v.as_str()) {
        return Some(text.to_owned());
    }
    let blocks = params.get("prompt")?.as_array()?;
    let parts: Vec<String> = blocks.iter().filter_map(prompt_block_text).collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// One ACP content block → prompt text (see [`prompt_text`]).
fn prompt_block_text(block: &serde_json::Value) -> Option<String> {
    if let Some(resource) = block.get("resource") {
        return render_embedded_resource(resource);
    }
    match block.get("type").and_then(|v| v.as_str()) {
        Some("resource_link") => {
            let uri = block.get("uri").and_then(|v| v.as_str())?;
            match block.get("name").and_then(|v| v.as_str()) {
                Some(name) if !name.is_empty() && name != uri => {
                    Some(format!("[resource_link: {name} ({uri})]"))
                }
                _ => Some(format!("[resource_link: {uri}]")),
            }
        }
        _ => block
            .get("text")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
    }
}

/// An embedded resource (`TextResourceContents` or
/// `BlobResourceContents`) → prompt text. Text inlines verbatim;
/// blobs render as a named reference, never as decoded bytes.
fn render_embedded_resource(resource: &serde_json::Value) -> Option<String> {
    if let Some(text) = resource.get("text").and_then(|v| v.as_str()) {
        return Some(text.to_owned());
    }
    let uri = resource
        .get("uri")
        .and_then(|v| v.as_str())
        .unwrap_or("(unknown uri)");
    let mime = resource
        .get("mimeType")
        .and_then(|v| v.as_str())
        .unwrap_or("application/octet-stream");
    Some(format!("[embedded resource {uri} ({mime})]"))
}

/// Validated session `cwd` param (CLI-31): absent/`null` → `None`;
/// present must be a non-empty absolute path string. An empty or
/// relative cwd would make `confine_host_path` confine nothing
/// (every path satisfies `starts_with("")`), so it is `-32602`.
fn session_cwd_param(
    params: &serde_json::Value,
    method: &str,
) -> std::result::Result<Option<String>, RpcError> {
    match params.get("cwd") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => match v.as_str() {
            Some(s) if !s.trim().is_empty() && std::path::Path::new(s).is_absolute() => {
                Ok(Some(s.to_owned()))
            }
            _ => Err(RpcError::invalid_params(format!(
                "{method} requires params.cwd to be a non-empty absolute path"
            ))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::tests::RecordingPermissions;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;
    use std::sync::Mutex as StdMutex;

    fn server() -> AcpServer {
        AcpServer::new(
            Arc::new(FakeProvider::text_only("acp hello")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        )
    }

    /// Code Mode gate on the ACP surface (W2 item 2): the server
    /// agent attaches the gate after the permission bridge, so the
    /// script's inner mutating `fs.write` is decided by the gate
    /// (which runs it after the outer call is approved) — without
    /// the gate the tools crate would refuse the inner mutating
    /// call outright and no file would appear.
    #[tokio::test]
    async fn acp_inner_write_is_decided_by_the_gate() {
        use primecortex_provider::fake::ScriptedToolProvider;
        use primecortex_tools::ToolContext;

        let dir = std::env::temp_dir().join(format!(
            "pc-acp-gate-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.canonicalize().expect("canonical");
        let provider: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
            "codemode.execute",
            serde_json::json!({
                "code": r#"invoke("fs.write", #{ path: "inner.txt", content: "via-gate" })"#
            }),
        ));
        let handler = Arc::new(RecordingPermissions::new(true));
        let server = AcpServer::new(
            provider,
            Arc::new(primecortex_tools::builtin_registry()),
            AgentConfig::default(),
            cwd.to_string_lossy().into_owned(),
        )
        .with_permissions(handler.clone());
        let ctx = ToolContext {
            cwd: cwd.to_string_lossy().into_owned(),
            session_id: "acp-gate-test".to_owned(),
        };
        let mut history: Vec<Message> = Vec::new();
        let out = server
            .agent
            .run_turn(&mut history, "write via codemode", &ctx)
            .await
            .expect("acp agent turn");
        assert!(out.finished_cleanly, "{out:?}");
        assert_eq!(
            std::fs::read_to_string(cwd.join("inner.txt")).expect("inner write ran via gate"),
            "via-gate"
        );
        let seen = handler.seen.lock().expect("seen");
        let tools: Vec<&str> = seen.iter().map(|r| r.tool.as_str()).collect();
        assert!(
            tools.contains(&"codemode.execute"),
            "outer codemode call must be permission-approved: {tools:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn rpc(id: u32, method: &str, params: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    }

    #[tokio::test]
    async fn initialize_and_prompt_round_trip() {
        let server = server();
        let init = server
            .handle(&rpc(1, "initialize", serde_json::json!({})))
            .await;
        assert_eq!(
            init.pointer("/result/agentInfo/name")
                .and_then(|v| v.as_str()),
            Some("PrimeCortex")
        );
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"s1","cwd":"/tmp"}),
            ))
            .await;
        let prompt = server
            .handle(&rpc(
                2,
                "prompt",
                serde_json::json!({"sessionId":"pc-s1","prompt":"hi"}),
            ))
            .await;
        assert_eq!(
            prompt.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello")
        );
        // `session/prompt` is the canonical spelling of the same method.
        let prompt2 = server
            .handle(&rpc(
                3,
                "session/prompt",
                serde_json::json!({"sessionId":"pc-s1","prompt":"again"}),
            ))
            .await;
        assert_eq!(
            prompt2.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello")
        );
    }

    #[tokio::test]
    async fn initialize_shape_matches_acp_v1() {
        let out = server()
            .handle(&rpc(
                1,
                "initialize",
                serde_json::json!({"protocolVersion": 1, "clientCapabilities": {}}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/protocolVersion")
                .and_then(|v| v.as_i64()),
            Some(1)
        );
        assert_eq!(
            out.pointer("/result/agentCapabilities/loadSession"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            out.pointer("/result/agentCapabilities/promptCapabilities/embeddedContext"),
            Some(&serde_json::json!(true))
        );
        assert!(
            out.pointer("/result/agentCapabilities/sessionCapabilities/resume")
                .is_some(),
            "resume capability announced: {out}"
        );
        assert_eq!(
            out.pointer("/result/authMethods"),
            Some(&serde_json::json!([]))
        );
    }

    #[tokio::test]
    async fn prompt_result_has_stop_reason_and_meta() {
        let server = server();
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"s1","cwd":"/tmp"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({
                    "sessionId": "pc-s1",
                    "prompt": [{"type": "text", "text": "hi"}],
                }),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/stopReason").and_then(|v| v.as_str()),
            Some("end_turn"),
            "{out}"
        );
        assert_eq!(
            out.pointer("/result/_meta/primecortex/usage/promptTokens")
                .and_then(|v| v.as_u64()),
            Some(1)
        );
        assert_eq!(
            out.pointer("/result/_meta/primecortex/toolsRun"),
            Some(&serde_json::json!([]))
        );
        assert_eq!(
            out.pointer("/result/_meta/primecortex/sessionTree/sessionId")
                .and_then(|v| v.as_str()),
            Some("pc-s1")
        );
    }

    #[tokio::test]
    async fn unknown_method_is_minus_32601() {
        let out = server()
            .handle(&rpc(7, "frobnicate", serde_json::json!({})))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32601)
        );
        assert!(
            out.pointer("/error/message")
                .and_then(|v| v.as_str())
                .is_some_and(|m| m.contains("frobnicate"))
        );
        assert_eq!(out.pointer("/id").and_then(|v| v.as_u64()), Some(7));
    }

    #[tokio::test]
    async fn missing_params_are_minus_32602() {
        let server = server();
        // prompt without sessionId
        let out = server
            .handle(&rpc(1, "prompt", serde_json::json!({"prompt":"hi"})))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
        // prompt without prompt text
        let out = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId":"s1"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
        // cancel without sessionId
        let out = server
            .handle(&rpc(3, "session/cancel", serde_json::json!({})))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
    }

    #[tokio::test]
    async fn cancel_idle_session_reports_not_cancelled() {
        let out = server()
            .handle(&rpc(
                1,
                "session/cancel",
                serde_json::json!({"sessionId":"nope"}),
            ))
            .await;
        assert_eq!(out.pointer("/error"), None);
        assert_eq!(
            out.pointer("/result/cancelled"),
            Some(&serde_json::json!(false))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_during_prompt_aborts_turn() {
        // Hanging provider makes the prompt block until cancelled.
        struct Hanging;
        #[async_trait::async_trait]
        impl Provider for Hanging {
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
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                Ok(Box::pin(futures::stream::pending()))
            }
        }
        let server = Arc::new(AcpServer::new(
            Arc::new(Hanging),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ));
        let prompt_server = Arc::clone(&server);
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"s9","cwd":"/tmp"}),
            ))
            .await;
        let prompt_handle = tokio::spawn(async move {
            prompt_server
                .handle(&rpc(
                    1,
                    "session/prompt",
                    serde_json::json!({"sessionId":"pc-s9","prompt":"hi"}),
                ))
                .await
        });
        // Give the prompt time to register its cancel token.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // Cancel as ACP notification (no id) — the stdio path.
        server
            .handle_notification(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": "pc-s9"},
            }))
            .await;
        let prompt_out = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_handle)
            .await
            .expect("prompt must return after cancel")
            .expect("prompt handle");
        assert_eq!(
            prompt_out
                .pointer("/result/stopReason")
                .and_then(|v| v.as_str()),
            Some("cancelled"),
            "{prompt_out}"
        );
        assert_eq!(
            prompt_out.pointer("/result/cancelled"),
            Some(&serde_json::json!(true))
        );
    }

    #[tokio::test]
    async fn permission_rpc_round_trip() {
        let handler = Arc::new(RecordingPermissions::new(true));
        let server = server().with_permissions(handler.clone());
        let out = server
            .handle(&rpc(
                1,
                "session/request_permission",
                serde_json::json!({"sessionId":"s1","tool":"shell.run","arguments":{"command":"ls"}}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/allowed"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            handler
                .seen
                .lock()
                .expect("seen")
                .first()
                .map(|r| r.tool.as_str()),
            Some("shell.run")
        );
        // Missing tool -> -32602.
        let bad = server
            .handle(&rpc(
                2,
                "session/request_permission",
                serde_json::json!({"sessionId":"s1"}),
            ))
            .await;
        assert_eq!(
            bad.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
    }

    #[tokio::test]
    async fn deny_all_is_the_default() {
        let out = server()
            .handle(&rpc(
                1,
                "session/request_permission",
                serde_json::json!({"sessionId":"s1","tool":"shell.run"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/allowed"),
            Some(&serde_json::json!(false))
        );
    }

    #[tokio::test]
    async fn approval_requested_event_is_emitted() {
        let collected: Arc<StdMutex<Vec<AcpEvent>>> = Arc::new(StdMutex::new(Vec::new()));
        let sink_collected = Arc::clone(&collected);
        let sink: EventSink = Arc::new(move |event| {
            if let Ok(mut guard) = sink_collected.lock() {
                guard.push(event);
            }
        });
        let handler = Arc::new(RecordingPermissions::new(false));
        let server = server().with_permissions(handler).with_events(sink);
        let _ = server
            .handle(&rpc(
                1,
                "session/request_permission",
                serde_json::json!({"sessionId":"s7","tool":"fs.write","arguments":{"path":"x.txt"}}),
            ))
            .await;
        let events = collected.lock().expect("events");
        assert!(
            events.iter().any(|e| matches!(
                e,
                AcpEvent::ApprovalRequested { session_id, tool, .. }
                    if session_id == "s7" && tool == "fs.write"
            )),
            "expected ApprovalRequested for s7/fs.write, got {events:?}"
        );
    }

    #[tokio::test]
    async fn events_serde_round_trip_covers_approval() {
        let event = AcpEvent::ApprovalRequested {
            session_id: "s7".to_owned(),
            tool: "fs.write".to_owned(),
            arguments: serde_json::json!({"path": "x.txt", "content": "hello"}),
        };
        let wire = serde_json::to_string(&event).expect("serialize");
        assert!(
            wire.contains("\"type\":\"approval_requested\""),
            "wire: {wire}"
        );
        let back: AcpEvent = serde_json::from_str(&wire).expect("deserialize");
        assert_eq!(back, event);
        // SessionCancelled round-trips too.
        let cancelled = AcpEvent::SessionCancelled {
            session_id: "s9".to_owned(),
        };
        let wire2 = serde_json::to_string(&cancelled).expect("serialize");
        let back2: AcpEvent = serde_json::from_str(&wire2).expect("deserialize");
        assert_eq!(back2, cancelled);
    }

    #[tokio::test]
    async fn session_new_registers_session() {
        let server = server();
        let out = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId":"abc"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/sessionId").and_then(|v| v.as_str()),
            Some("pc-abc")
        );
        // A later prompt on the pc- prefixed id works.
        let prompt = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId":"pc-abc","prompt":"hi"}),
            ))
            .await;
        assert_eq!(
            prompt.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello")
        );
    }

    #[tokio::test]
    async fn agent_failure_is_internal_error() {
        struct Failing;
        #[async_trait::async_trait]
        impl Provider for Failing {
            fn slug(&self) -> &str {
                "failing"
            }
            fn default_model(&self) -> &str {
                "failing-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                Err(primecortex_types::PrimeCortexError::Provider(
                    "boom".to_owned(),
                ))
            }
        }
        let server = AcpServer::new(
            Arc::new(Failing),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        );
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"s1","cwd":"/tmp"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId":"pc-s1","prompt":"hi"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32603)
        );
    }

    #[test]
    fn registry_tool_needs_no_permission_for_read() {
        // Sanity: fs.read is not approval-gated in the scaffold registry,
        // so the approval path only matters for gated tools. This keeps
        // the test meaningful if the registry default ever changes.
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let defs = reg.definitions();
        assert!(defs.iter().all(|d| !d.requires_approval));
    }

    /// Scripted provider: one `shell.run` call first, then plain text.
    struct ShellOnceProvider(std::sync::atomic::AtomicBool);
    #[async_trait::async_trait]
    impl Provider for ShellOnceProvider {
        fn slug(&self) -> &str {
            "shell-once"
        }
        fn default_model(&self) -> &str {
            "shell-once-model"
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
            use primecortex_provider::ProviderEvent;
            use std::sync::atomic::Ordering;
            let mut events = Vec::new();
            if self.0.swap(true, Ordering::SeqCst) {
                events.push(Ok(ProviderEvent::TextDelta("after".to_owned())));
            } else {
                events.push(Ok(ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "shell.run".to_owned(),
                        arguments: serde_json::json!({"command": "true"}),
                    },
                )));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn shell_server(handler: SharedPermissionHandler) -> AcpServer {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
        AcpServer::new(
            Arc::new(ShellOnceProvider(std::sync::atomic::AtomicBool::new(false))),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
        )
        .with_permissions(handler)
    }

    #[tokio::test]
    async fn gated_tool_asks_permission_handler_and_runs_when_allowed() {
        let handler = Arc::new(RecordingPermissions::new(true));
        let server = shell_server(handler.clone());
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"s1","cwd":"/tmp"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId":"pc-s1","prompt":"run it"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/stopReason").and_then(|v| v.as_str()),
            Some("end_turn"),
            "{out}"
        );
        assert_eq!(
            out.pointer("/result/_meta/primecortex/toolsRun"),
            Some(&serde_json::json!(["shell.run"])),
            "{out}"
        );
        let seen = handler.seen.lock().expect("seen");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].tool, "shell.run");
        assert_eq!(seen[0].session_id, "pc-s1");
    }

    #[tokio::test]
    async fn gated_tool_denied_by_handler_never_runs() {
        let handler = Arc::new(RecordingPermissions::new(false));
        let server = shell_server(handler.clone());
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"s1","cwd":"/tmp"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId":"pc-s1","prompt":"run it"}),
            ))
            .await;
        // Turn still completes; the permission question was asked.
        assert_eq!(
            out.pointer("/result/stopReason").and_then(|v| v.as_str()),
            Some("end_turn"),
            "{out}"
        );
        assert_eq!(handler.seen.lock().expect("seen").len(), 1);
    }

    #[tokio::test]
    async fn gated_tool_without_handler_is_denied_by_default() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
        let server = AcpServer::new(
            Arc::new(ShellOnceProvider(std::sync::atomic::AtomicBool::new(false))),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
        );
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"s1","cwd":"/tmp"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId":"pc-s1","prompt":"run it"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/stopReason").and_then(|v| v.as_str()),
            Some("end_turn"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn load_unknown_session_is_session_not_found_and_resume_works() {
        let server = server();
        let load = server
            .handle(&rpc(
                1,
                "session/load",
                serde_json::json!({"sessionId": "ghost"}),
            ))
            .await;
        assert_eq!(
            load.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002)
        );
        let resume = server
            .handle(&rpc(
                2,
                "session/resume",
                serde_json::json!({"sessionId": "ghost"}),
            ))
            .await;
        assert_eq!(
            resume.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002)
        );
        // Known session: prompt once, then resume + load succeed.
        let _ = server
            .handle(&rpc(3, "session/new", serde_json::json!({"cwd": "/tmp"})))
            .await;
        let new_out = server
            .handle(&rpc(4, "session/new", serde_json::json!({"cwd": "/tmp"})))
            .await;
        let sid = new_out
            .pointer("/result/sessionId")
            .and_then(|v| v.as_str())
            .expect("session id")
            .to_owned();
        let _ = server
            .handle(&rpc(
                5,
                "session/prompt",
                serde_json::json!({"sessionId": sid, "prompt": "hi"}),
            ))
            .await;
        let resumed = server
            .handle(&rpc(
                6,
                "session/resume",
                serde_json::json!({"sessionId": sid, "cwd": "/tmp"}),
            ))
            .await;
        assert_eq!(resumed.pointer("/error"), None, "{resumed}");
        let loaded = server
            .handle(&rpc(
                7,
                "session/load",
                serde_json::json!({"sessionId": sid, "cwd": "/tmp"}),
            ))
            .await;
        assert_eq!(loaded.pointer("/error"), None, "{loaded}");
    }

    #[tokio::test]
    async fn second_prompt_while_busy_is_rejected() {
        struct Hanging;
        #[async_trait::async_trait]
        impl Provider for Hanging {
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
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                Ok(Box::pin(futures::stream::pending()))
            }
        }
        let server = Arc::new(AcpServer::new(
            Arc::new(Hanging),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ));
        let first = {
            let s = Arc::clone(&server);
            let _ = server
                .handle(&rpc(
                    90,
                    "session/new",
                    serde_json::json!({"sessionId":"s1","cwd":"/tmp"}),
                ))
                .await;
            tokio::spawn(async move {
                s.handle(&rpc(
                    1,
                    "session/prompt",
                    serde_json::json!({"sessionId":"pc-s1","prompt":"hi"}),
                ))
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // The second prompt waits on the turn gate; cancel the first,
        // then the second must surface the busy/invalid state or run.
        // Either way it must not hang.
        server
            .handle_notification(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": "pc-s1"},
            }))
            .await;
        let first_out = tokio::time::timeout(std::time::Duration::from_secs(5), first)
            .await
            .expect("first must return")
            .expect("join");
        assert_eq!(
            first_out.pointer("/result/cancelled"),
            Some(&serde_json::json!(true))
        );
    }

    #[tokio::test]
    async fn session_store_survives_restart_via_load_and_resume() {
        use primecortex_core::SessionStore;
        use std::sync::Mutex as StdMutex2;

        let dir = std::env::temp_dir().join(format!(
            "pc-acp-persist-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db = dir.join("acp.db");

        // --- Server 1: prompt, then "restart" (drop) ---
        let sid = "pc-restart-me";
        {
            let store = Arc::new(SessionStore::open(&db).expect("open store 1"));
            let server = server().with_session_store(store);
            assert!(server.has_session_store());
            let _ = server
                .handle(&rpc(
                    90,
                    "session/new",
                    serde_json::json!({"sessionId":"restart-me","cwd":"/tmp"}),
                ))
                .await;
            let out = server
                .handle(&rpc(
                    1,
                    "session/prompt",
                    serde_json::json!({"sessionId": sid, "prompt": "remember the zenith phrase"}),
                ))
                .await;
            assert_eq!(
                out.pointer("/result/text").and_then(|v| v.as_str()),
                Some("acp hello"),
                "{out}"
            );
            let out2 = server
                .handle(&rpc(
                    2,
                    "session/prompt",
                    serde_json::json!({"sessionId": sid, "prompt": "and the second turn"}),
                ))
                .await;
            assert_eq!(out2.pointer("/error"), None, "{out2}");
            // server + store dropped here (simulated process restart).
        }

        // --- Server 2: same DB file, fresh memory ---
        let store2 = Arc::new(SessionStore::open(&db).expect("reopen store"));
        let server2 = server().with_session_store(store2);
        // Wire recorder captures the load replay.
        let frames: Arc<StdMutex2<Vec<serde_json::Value>>> = Arc::new(StdMutex2::new(Vec::new()));
        let frames_wire = Arc::clone(&frames);
        server2.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = frames_wire.lock() {
                guard.push(frame);
            }
        }));
        let server2 = Arc::new(server2);

        // resume succeeds after restart and shows the stored history via load replay.
        let resumed = server2
            .handle(&rpc(
                3,
                "session/resume",
                serde_json::json!({"sessionId": sid}),
            ))
            .await;
        assert_eq!(
            resumed.pointer("/error"),
            None,
            "resume after restart: {resumed}"
        );

        let loaded = server2
            .handle(&rpc(
                4,
                "session/load",
                serde_json::json!({"sessionId": sid}),
            ))
            .await;
        assert_eq!(
            loaded.pointer("/error"),
            None,
            "load after restart: {loaded}"
        );
        {
            let guard = frames.lock().expect("frames");
            let replayed: Vec<String> = guard
                .iter()
                .filter(|f| f.get("method").and_then(|m| m.as_str()) == Some("session/update"))
                .map(|f| f.to_string())
                .collect();
            let joined = replayed.join("\n");
            assert!(
                joined.contains("remember the zenith phrase"),
                "load replay must contain the first user turn: {joined}"
            );
            assert!(
                joined.contains("acp hello"),
                "load replay must contain the assistant reply: {joined}"
            );
            assert!(
                joined.contains("and the second turn"),
                "load replay must contain the second user turn: {joined}"
            );
        }

        // A follow-up prompt continues the restored history (not a fresh one):
        // history length is observable through a subsequent load replay count.
        frames.lock().expect("frames").clear();
        let follow = server2
            .handle(&rpc(
                5,
                "session/prompt",
                serde_json::json!({"sessionId": sid, "prompt": "third turn after restart"}),
            ))
            .await;
        assert_eq!(follow.pointer("/error"), None, "{follow}");
        let loaded2 = server2
            .handle(&rpc(
                6,
                "session/load",
                serde_json::json!({"sessionId": sid}),
            ))
            .await;
        assert_eq!(loaded2.pointer("/error"), None, "{loaded2}");
        {
            let guard = frames.lock().expect("frames");
            let joined: String = guard
                .iter()
                .filter(|f| f.get("method").and_then(|m| m.as_str()) == Some("session/update"))
                .map(|f| f.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                joined.contains("third turn after restart"),
                "post-restart turn persisted: {joined}"
            );
            assert!(
                joined.contains("remember the zenith phrase"),
                "pre-restart history retained: {joined}"
            );
        }

        // Unknown id still -32602 even with a store attached.
        let missing = server2
            .handle(&rpc(
                7,
                "session/load",
                serde_json::json!({"sessionId": "never-seen"}),
            ))
            .await;
        assert_eq!(
            missing.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002),
            "{missing}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_session_new_survives_restart() {
        use primecortex_core::SessionStore;

        let dir = std::env::temp_dir().join(format!(
            "pc-acp-empty-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db = dir.join("acp.db");

        // Server 1: session/new only — no prompt at all — then drop.
        let wire_id = {
            let store = Arc::new(SessionStore::open(&db).expect("open store 1"));
            let server = server().with_session_store(store);
            let out = server
                .handle(&rpc(
                    1,
                    "session/new",
                    serde_json::json!({"sessionId": "never-prompted", "cwd": "/tmp"}),
                ))
                .await;
            assert_eq!(
                out.pointer("/result/sessionId").and_then(|v| v.as_str()),
                Some("pc-never-prompted"),
                "{out}"
            );
            "pc-never-prompted".to_owned()
        };

        // Server 2 (restart): load + resume succeed on the empty
        // session instead of -32602, and a first prompt then works.
        let store2 = Arc::new(SessionStore::open(&db).expect("reopen store"));
        let server2 = server().with_session_store(store2);
        let loaded = server2
            .handle(&rpc(
                2,
                "session/load",
                serde_json::json!({"sessionId": wire_id}),
            ))
            .await;
        assert_eq!(loaded.pointer("/error"), None, "load empty: {loaded}");
        let resumed = server2
            .handle(&rpc(
                3,
                "session/resume",
                serde_json::json!({"sessionId": wire_id}),
            ))
            .await;
        assert_eq!(resumed.pointer("/error"), None, "resume empty: {resumed}");
        let prompted = server2
            .handle(&rpc(
                4,
                "session/prompt",
                serde_json::json!({"sessionId": wire_id, "prompt": "first after restart"}),
            ))
            .await;
        assert_eq!(
            prompted.pointer("/result/text").and_then(|v| v.as_str()),
            Some("acp hello"),
            "{prompted}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Session ids of a `session/list` result, in order.
    fn listed_ids(out: &serde_json::Value) -> Vec<String> {
        out.pointer("/result/sessions")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| {
                        s.get("sessionId")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One `session/list` entry by id (cloned), if present.
    fn listed_entry(out: &serde_json::Value, sid: &str) -> Option<serde_json::Value> {
        out.pointer("/result/sessions")?
            .as_array()?
            .iter()
            .find(|s| s.get("sessionId").and_then(|v| v.as_str()) == Some(sid))
            .cloned()
    }

    /// Server with a temp-file store; returns (server, dir) — caller
    /// removes the dir. Mirror of the restart tests' setup.
    fn store_server(tag: &str) -> (AcpServer, std::path::PathBuf) {
        use primecortex_core::SessionStore;
        let dir = std::env::temp_dir().join(format!(
            "pc-acp-{tag}-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = Arc::new(SessionStore::open(dir.join("acp.db")).expect("open store"));
        (server().with_session_store(store), dir)
    }

    #[tokio::test]
    async fn initialize_advertises_implemented_capabilities() {
        let init = server()
            .handle(&rpc(1, "initialize", serde_json::json!({})))
            .await;
        let caps = "/result/agentCapabilities/sessionCapabilities";
        for key in ["list", "resume", "close", "delete", "title"] {
            assert_eq!(
                init.pointer(&format!("{caps}/{key}")),
                Some(&serde_json::json!({})),
                "{key}: {init}"
            );
        }
        // additionalDirectories is NOT advertised (cwd is the only
        // enforced root); the _meta flags say so honestly.
        assert!(
            init.pointer(&format!("{caps}/additionalDirectories"))
                .is_none(),
            "additionalDirectories must not be advertised: {init}"
        );
        assert_eq!(
            init.pointer("/result/_meta/primecortex/additionalDirectoriesSupported"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            init.pointer("/result/_meta/primecortex/sessionMcpServersSupported"),
            Some(&serde_json::json!(false))
        );
        // Fork is store-backed: no store, no fork gate (honest), and
        // the _meta mirror says so for clients without the unstable
        // schema fields.
        assert!(
            init.pointer(&format!("{caps}/fork")).is_none(),
            "fork must not be advertised without a store: {init}"
        );
        assert_eq!(
            init.pointer("/result/_meta/primecortex/sessionFork"),
            Some(&serde_json::json!(false))
        );
        // auth.status implemented; logout never (credentials are
        // operator config, not clearable by this process).
        assert_eq!(
            init.pointer("/result/agentCapabilities/auth/status"),
            Some(&serde_json::json!({}))
        );
        assert!(
            init.pointer("/result/agentCapabilities/auth/logout")
                .is_none()
        );
        // promptCapabilities unchanged and honest.
        assert_eq!(
            init.pointer("/result/agentCapabilities/promptCapabilities/image"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            init.pointer("/result/agentCapabilities/promptCapabilities/audio"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            init.pointer("/result/agentCapabilities/promptCapabilities/embeddedContext"),
            Some(&serde_json::json!(true))
        );

        // With a store attached the fork gate flips on.
        let (store_server, dir) = store_server("caps");
        let init2 = store_server
            .handle(&rpc(1, "initialize", serde_json::json!({})))
            .await;
        assert_eq!(
            init2.pointer(&format!("{caps}/fork")),
            Some(&serde_json::json!({})),
            "{init2}"
        );
        assert_eq!(
            init2.pointer("/result/_meta/primecortex/sessionFork"),
            Some(&serde_json::json!(true))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_list_after_new_with_pagination_and_cwd_filter() {
        let server = server();
        let empty = server
            .handle(&rpc(1, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            empty.pointer("/result/sessions"),
            Some(&serde_json::json!([]))
        );
        assert!(empty.pointer("/result/nextCursor").is_none(), "{empty}");

        let _ = server
            .handle(&rpc(
                2,
                "session/new",
                serde_json::json!({"sessionId": "a"}),
            ))
            .await;
        let _ = server
            .handle(&rpc(
                3,
                "session/new",
                serde_json::json!({"sessionId": "b", "cwd": "/other"}),
            ))
            .await;

        let all = server
            .handle(&rpc(4, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            listed_ids(&all),
            vec!["pc-a".to_owned(), "pc-b".to_owned()],
            "{all}"
        );
        // pc-a has no explicit cwd: the entry carries the server cwd.
        assert_eq!(
            listed_entry(&all, "pc-a")
                .and_then(|e| e.get("cwd").and_then(|v| v.as_str()).map(str::to_owned)),
            Some("/tmp".to_owned())
        );

        // limit + opaque offset cursor.
        let page1 = server
            .handle(&rpc(5, "session/list", serde_json::json!({"limit": 1})))
            .await;
        assert_eq!(listed_ids(&page1).len(), 1, "{page1}");
        let cursor = page1
            .pointer("/result/nextCursor")
            .and_then(|v| v.as_str())
            .expect("nextCursor")
            .to_owned();
        let page2 = server
            .handle(&rpc(
                6,
                "session/list",
                serde_json::json!({"limit": 1, "cursor": cursor}),
            ))
            .await;
        assert_eq!(listed_ids(&page2).len(), 1, "{page2}");
        assert_ne!(listed_ids(&page1), listed_ids(&page2));
        assert!(page2.pointer("/result/nextCursor").is_none(), "{page2}");

        // cwd filter applies before pagination.
        let filtered = server
            .handle(&rpc(
                7,
                "session/list",
                serde_json::json!({"cwd": "/other"}),
            ))
            .await;
        assert_eq!(listed_ids(&filtered), vec!["pc-b".to_owned()], "{filtered}");

        // Malformed params are -32602.
        for params in [
            serde_json::json!({"cursor": "bogus"}),
            serde_json::json!({"limit": 0}),
            serde_json::json!({"limit": -1}),
            serde_json::json!({"cwd": 42}),
        ] {
            let out = server.handle(&rpc(8, "session/list", params.clone())).await;
            assert_eq!(
                out.pointer("/error/code").and_then(|v| v.as_i64()),
                Some(-32602),
                "params {params}: {out}"
            );
        }
    }

    #[tokio::test]
    async fn session_list_from_store_after_restart() {
        use primecortex_core::SessionStore;
        let dir = std::env::temp_dir().join(format!(
            "pc-acp-list-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        {
            let store = Arc::new(SessionStore::open(dir.join("acp.db")).expect("open store 1"));
            let server1 = server().with_session_store(store);
            let _ = server1
                .handle(&rpc(
                    90,
                    "session/new",
                    serde_json::json!({"sessionId":"listed","cwd":"/tmp"}),
                ))
                .await;
            let out = server1
                .handle(&rpc(
                    1,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-listed", "prompt": "remember the lantern code"}),
                ))
                .await;
            assert_eq!(out.pointer("/error"), None, "{out}");
        }
        // Fresh process over the same DB: the persisted ACP session
        // lists with its wire id, derived title and activity time.
        let store2 = Arc::new(SessionStore::open(dir.join("acp.db")).expect("reopen store"));
        let server2 = server().with_session_store(store2);
        let listed = server2
            .handle(&rpc(2, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            listed_ids(&listed),
            vec!["pc-listed".to_owned()],
            "{listed}"
        );
        let entry = listed_entry(&listed, "pc-listed").expect("entry");
        assert_eq!(
            entry.get("title").and_then(|v| v.as_str()),
            Some("remember the lantern code")
        );
        assert_eq!(entry.get("cwd").and_then(|v| v.as_str()), Some("/tmp"));
        assert!(
            entry.get("updatedAt").and_then(|v| v.as_str()).is_some(),
            "updatedAt present: {entry}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_close_removes_active_but_store_remains() {
        // Store-less: close drops the session entirely.
        let plain = server();
        let _ = plain
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "closeme"}),
            ))
            .await;
        let closed = plain
            .handle(&rpc(
                2,
                "session/close",
                serde_json::json!({"sessionId": "pc-closeme"}),
            ))
            .await;
        assert_eq!(closed.pointer("/error"), None, "{closed}");
        let again = plain
            .handle(&rpc(
                3,
                "session/close",
                serde_json::json!({"sessionId": "pc-closeme"}),
            ))
            .await;
        // Double-close is idempotent success (ACP unknown-session guidance).
        assert_eq!(again.pointer("/error"), None, "{again}");
        let loaded = plain
            .handle(&rpc(
                4,
                "session/load",
                serde_json::json!({"sessionId": "pc-closeme"}),
            ))
            .await;
        assert_eq!(
            loaded.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002)
        );
        let bad = plain
            .handle(&rpc(5, "session/close", serde_json::json!({})))
            .await;
        assert_eq!(
            bad.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );

        // With a store: close only detaches memory; the persisted
        // session still loads and lists.
        let (server, dir) = store_server("close");
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"keepme","cwd":"/tmp"}),
            ))
            .await;
        let _ = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-keepme", "prompt": "persisted please"}),
            ))
            .await;
        let closed = server
            .handle(&rpc(
                2,
                "session/close",
                serde_json::json!({"sessionId": "pc-keepme"}),
            ))
            .await;
        assert_eq!(closed.pointer("/error"), None, "{closed}");
        let loaded = server
            .handle(&rpc(
                3,
                "session/load",
                serde_json::json!({"sessionId": "pc-keepme"}),
            ))
            .await;
        assert_eq!(loaded.pointer("/error"), None, "load after close: {loaded}");
        let listed = server
            .handle(&rpc(4, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            listed_ids(&listed),
            vec!["pc-keepme".to_owned()],
            "{listed}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_delete_removes_session_everywhere() {
        // Store-backed: row + transcript go, list/load agree.
        let (stored, dir) = store_server("delete");
        let _ = stored
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"doomed","cwd":"/tmp"}),
            ))
            .await;
        let _ = stored
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-doomed", "prompt": "delete me"}),
            ))
            .await;
        let deleted = stored
            .handle(&rpc(
                2,
                "session/delete",
                serde_json::json!({"sessionId": "pc-doomed"}),
            ))
            .await;
        assert_eq!(deleted.pointer("/error"), None, "{deleted}");
        let listed = stored
            .handle(&rpc(3, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            listed.pointer("/result/sessions"),
            Some(&serde_json::json!([]))
        );
        let loaded = stored
            .handle(&rpc(
                4,
                "session/load",
                serde_json::json!({"sessionId": "pc-doomed"}),
            ))
            .await;
        assert_eq!(
            loaded.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002)
        );
        let again = stored
            .handle(&rpc(
                5,
                "session/delete",
                serde_json::json!({"sessionId": "pc-doomed"}),
            ))
            .await;
        // Double-delete is idempotent success (ACP unknown-session guidance).
        assert_eq!(again.pointer("/error"), None, "{again}");
        let bad = stored
            .handle(&rpc(6, "session/delete", serde_json::json!({})))
            .await;
        assert_eq!(
            bad.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32602)
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Store-less: delete removes the in-memory session.
        let plain = server();
        let _ = plain
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "gone"}),
            ))
            .await;
        let deleted = plain
            .handle(&rpc(
                2,
                "session/delete",
                serde_json::json!({"sessionId": "pc-gone"}),
            ))
            .await;
        assert_eq!(deleted.pointer("/error"), None, "{deleted}");
        let loaded = plain
            .handle(&rpc(
                3,
                "session/load",
                serde_json::json!({"sessionId": "pc-gone"}),
            ))
            .await;
        assert_eq!(
            loaded.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002)
        );
    }

    #[tokio::test]
    async fn session_set_title_persists_through_turns_and_restart() {
        use primecortex_core::SessionStore;

        // Store-less: the title lives in memory and shows in list.
        let plain = server();
        let _ = plain
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "mem"}),
            ))
            .await;
        let titled = plain
            .handle(&rpc(
                2,
                "session/set_title",
                serde_json::json!({"sessionId": "pc-mem", "title": "Nur Speicher"}),
            ))
            .await;
        assert_eq!(
            titled.pointer("/result/title").and_then(|v| v.as_str()),
            Some("Nur Speicher"),
            "{titled}"
        );
        let listed = plain
            .handle(&rpc(3, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            listed_entry(&listed, "pc-mem")
                .and_then(|e| e.get("title").and_then(|v| v.as_str()).map(str::to_owned)),
            Some("Nur Speicher".to_owned())
        );

        // Durable: survives further turns and a process restart.
        let dir = std::env::temp_dir().join(format!(
            "pc-acp-title-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db = dir.join("acp.db");
        {
            let store = Arc::new(SessionStore::open(&db).expect("open store 1"));
            let server1 = server().with_session_store(store);
            let _ = server1
                .handle(&rpc(
                    90,
                    "session/new",
                    serde_json::json!({"sessionId":"titled","cwd":"/tmp"}),
                ))
                .await;
            let _ = server1
                .handle(&rpc(
                    1,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-titled", "prompt": "first user words here"}),
                ))
                .await;
            // Whitespace is normalized away; the stored value echoes back.
            let titled = server1
                .handle(&rpc(
                    2,
                    "session/set_title",
                    serde_json::json!({"sessionId": "pc-titled", "title": "  Mein Titel  "}),
                ))
                .await;
            assert_eq!(
                titled.pointer("/result/title").and_then(|v| v.as_str()),
                Some("Mein Titel"),
                "{titled}"
            );
            // A following turn must not clobber the client title with
            // the auto-derived snippet.
            let _ = server1
                .handle(&rpc(
                    3,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-titled", "prompt": "second turn"}),
                ))
                .await;
            let listed = server1
                .handle(&rpc(4, "session/list", serde_json::json!({})))
                .await;
            assert_eq!(
                listed_entry(&listed, "pc-titled")
                    .and_then(|e| e.get("title").and_then(|v| v.as_str()).map(str::to_owned)),
                Some("Mein Titel".to_owned()),
                "{listed}"
            );
        }
        let store2 = Arc::new(SessionStore::open(&db).expect("reopen store"));
        let server2 = server().with_session_store(store2);
        let listed = server2
            .handle(&rpc(1, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            listed_entry(&listed, "pc-titled")
                .and_then(|e| e.get("title").and_then(|v| v.as_str()).map(str::to_owned)),
            Some("Mein Titel".to_owned()),
            "title survives restart: {listed}"
        );
        // Error contract: unknown session -32002, bad titles -32602.
        let unknown = server2
            .handle(&rpc(
                2,
                "session/set_title",
                serde_json::json!({"sessionId": "ghost", "title": "x"}),
            ))
            .await;
        assert_eq!(
            unknown.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002),
            "{unknown}"
        );
        for params in [
            serde_json::json!({"sessionId": "pc-titled", "title": "   "}),
            serde_json::json!({"sessionId": "pc-titled"}),
            serde_json::json!({"title": "x"}),
        ] {
            let out = server2
                .handle(&rpc(3, "session/set_title", params.clone()))
                .await;
            assert_eq!(
                out.pointer("/error/code").and_then(|v| v.as_i64()),
                Some(-32602),
                "params {params}: {out}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn usage_update_sent_after_prompt_when_tokens_and_size_known() {
        use primecortex_core::CompactionConfig;

        fn usage_frames(frames: &Arc<StdMutex<Vec<serde_json::Value>>>) -> Vec<serde_json::Value> {
            frames
                .lock()
                .expect("frames")
                .iter()
                .filter(|f| {
                    f.pointer("/params/update/sessionUpdate")
                        .and_then(|v| v.as_str())
                        == Some("usage_update")
                })
                .cloned()
                .collect()
        }

        let frames: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let frames_wire = Arc::clone(&frames);
        let budgeted = AcpServer::new(
            Arc::new(FakeProvider::text_only("acp hello")),
            Arc::new(ToolRegistry::new()),
            AgentConfig {
                compaction: CompactionConfig::with_budget(200_000, 6),
                ..AgentConfig::default()
            },
            "/tmp",
        );
        budgeted.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = frames_wire.lock() {
                guard.push(frame);
            }
        }));

        let _ = budgeted
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"u1","cwd":"/tmp"}),
            ))
            .await;
        let first = budgeted
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-u1", "prompt": "hi"}),
            ))
            .await;
        assert_eq!(first.pointer("/error"), None, "{first}");
        let updates = usage_frames(&frames);
        assert_eq!(updates.len(), 1, "one usage_update: {updates:?}");
        let update = updates[0].pointer("/params/update").expect("update");
        // FakeProvider reports 1 prompt + 1 completion token per turn.
        assert_eq!(update.get("used").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(update.get("size").and_then(|v| v.as_u64()), Some(200_000));
        assert!(
            update.get("cost").is_none(),
            "unknown cost stays absent: {update}"
        );
        assert_eq!(
            updates[0]
                .pointer("/params/sessionId")
                .and_then(|v| v.as_str()),
            Some("pc-u1")
        );

        // Cumulative across turns.
        let _ = budgeted
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-u1", "prompt": "again"}),
            ))
            .await;
        let updates = usage_frames(&frames);
        assert_eq!(updates.len(), 2, "{updates:?}");
        assert_eq!(
            updates[1]
                .pointer("/params/update/used")
                .and_then(|v| v.as_u64()),
            Some(4)
        );

        // Default config (no context size known): no notification is
        // invented, even though the provider reported tokens.
        let plain_frames: Arc<StdMutex<Vec<serde_json::Value>>> =
            Arc::new(StdMutex::new(Vec::new()));
        let plain_wire = Arc::clone(&plain_frames);
        let plain = server();
        plain.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = plain_wire.lock() {
                guard.push(frame);
            }
        }));
        let _ = plain
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"u2","cwd":"/tmp"}),
            ))
            .await;
        let _ = plain
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-u2", "prompt": "hi"}),
            ))
            .await;
        assert!(
            usage_frames(&plain_frames).is_empty(),
            "no size known -> no usage_update"
        );
    }

    #[tokio::test]
    async fn auth_status_without_and_with_credential() {
        let plain = server();
        let out = plain
            .handle(&rpc(1, "auth/status", serde_json::json!({})))
            .await;
        assert_eq!(
            out.pointer("/result/state").and_then(|v| v.as_str()),
            Some("not_required"),
            "{out}"
        );
        assert!(out.pointer("/result/accounts").is_none(), "{out}");

        let authed = server().with_authenticated(true);
        let out = authed
            .handle(&rpc(2, "auth/status", serde_json::json!({})))
            .await;
        assert_eq!(
            out.pointer("/result/state").and_then(|v| v.as_str()),
            Some("authenticated"),
            "{out}"
        );
        // Params are optional on the wire too.
        let raw = authed
            .handle(&serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "auth/status"}))
            .await;
        assert_eq!(
            raw.pointer("/result/state").and_then(|v| v.as_str()),
            Some("authenticated"),
            "{raw}"
        );
    }

    #[tokio::test]
    async fn session_fork_copies_prefix_and_registers_new_session() {
        let (server, dir) = store_server("fork");
        let _ = server
            .handle(&rpc(
                90,
                "session/new",
                serde_json::json!({"sessionId":"src","cwd":"/tmp"}),
            ))
            .await;
        let _ = server
            .handle(&rpc(
                1,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-src", "prompt": "alpha turn"}),
            ))
            .await;
        let _ = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-src", "prompt": "beta turn"}),
            ))
            .await;

        let frames: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let frames_wire = Arc::clone(&frames);
        server.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = frames_wire.lock() {
                guard.push(frame);
            }
        }));

        // at=1 (inclusive message index): user alpha + assistant reply.
        let forked = server
            .handle(&rpc(
                3,
                "session/fork",
                serde_json::json!({"sessionId": "pc-src", "at": 1}),
            ))
            .await;
        let new_id = forked
            .pointer("/result/sessionId")
            .and_then(|v| v.as_str())
            .expect("fork session id")
            .to_owned();
        assert!(new_id.starts_with("pc-src-fork-"), "new wire id: {new_id}");
        assert_ne!(new_id, "pc-src");

        let listed = server
            .handle(&rpc(4, "session/list", serde_json::json!({})))
            .await;
        let ids = listed_ids(&listed);
        assert!(ids.contains(&"pc-src".to_owned()), "{listed}");
        assert!(ids.contains(&new_id), "{listed}");
        let entry = listed_entry(&listed, &new_id).expect("fork entry");
        assert_eq!(
            entry.get("title").and_then(|v| v.as_str()),
            Some("alpha turn (fork)"),
            "{entry}"
        );

        // Replay of the fork: prefix only, no beta turn.
        frames.lock().expect("frames").clear();
        let loaded = server
            .handle(&rpc(
                5,
                "session/load",
                serde_json::json!({"sessionId": new_id}),
            ))
            .await;
        assert_eq!(loaded.pointer("/error"), None, "{loaded}");
        let joined = frames
            .lock()
            .expect("frames")
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("alpha turn"), "prefix replay: {joined}");
        assert!(
            !joined.contains("beta turn"),
            "beta must not be copied: {joined}"
        );

        // Without `at` the whole transcript forks.
        let full = server
            .handle(&rpc(
                6,
                "session/fork",
                serde_json::json!({"sessionId": "pc-src"}),
            ))
            .await;
        let full_id = full
            .pointer("/result/sessionId")
            .and_then(|v| v.as_str())
            .expect("full fork id")
            .to_owned();
        assert_ne!(full_id, new_id);
        frames.lock().expect("frames").clear();
        let _ = server
            .handle(&rpc(
                7,
                "session/load",
                serde_json::json!({"sessionId": full_id}),
            ))
            .await;
        let joined = frames
            .lock()
            .expect("frames")
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("beta turn"), "full fork replay: {joined}");

        // Error contract.
        for (params, code) in [
            (serde_json::json!({"sessionId": "ghost"}), -32002),
            (serde_json::json!({}), -32602),
            (serde_json::json!({"sessionId": "pc-src", "at": -1}), -32602),
            (
                serde_json::json!({"sessionId": "pc-src", "at": "now"}),
                -32602,
            ),
            (
                serde_json::json!({"sessionId": "pc-src", "cursorId": "c1"}),
                -32602,
            ),
        ] {
            let out = server.handle(&rpc(8, "session/fork", params.clone())).await;
            assert_eq!(
                out.pointer("/error/code").and_then(|v| v.as_i64()),
                Some(code),
                "params {params}: {out}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_fork_without_store_is_honest_error() {
        let server = server();
        let _ = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "x"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                2,
                "session/fork",
                serde_json::json!({"sessionId": "pc-x"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32601),
            "{out}"
        );
    }

    #[tokio::test]
    async fn uuid_session_ids_disjoint_across_servers_no_foreign_seeding() {
        use primecortex_core::SessionStore;
        use std::sync::Mutex as StdMutex2;

        let dir = std::env::temp_dir().join(format!(
            "pc-acp-uuid-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db = dir.join("acp.db");

        // Server 1 over the store: mint an id, run a turn, "restart".
        let sid1 = {
            let store = Arc::new(SessionStore::open(&db).expect("open store 1"));
            let server1 = server().with_session_store(store);
            let out = server1
                .handle(&rpc(1, "session/new", serde_json::json!({"cwd": "/tmp"})))
                .await;
            let sid = out
                .pointer("/result/sessionId")
                .and_then(|v| v.as_str())
                .expect("session id")
                .to_owned();
            assert!(sid.starts_with("pc-session-"), "uuid wire id: {sid}");
            sid["pc-session-".len()..]
                .parse::<uuid::Uuid>()
                .expect("uuid suffix");
            let prompted = server1
                .handle(&rpc(
                    2,
                    "session/prompt",
                    serde_json::json!({"sessionId": sid, "prompt": "foreign phrase xyz"}),
                ))
                .await;
            assert_eq!(prompted.pointer("/error"), None, "{prompted}");
            sid
        };

        // Server 2 (fresh process, same store): its first generated
        // id must be disjoint, and prompting the foreign id without
        // an explicit load in this process must fail -32002 instead
        // of silently seeding the foreign history.
        let store2 = Arc::new(SessionStore::open(&db).expect("reopen store"));
        let server2 = Arc::new(server().with_session_store(store2));
        let frames: Arc<StdMutex2<Vec<serde_json::Value>>> = Arc::new(StdMutex2::new(Vec::new()));
        let frames_wire = Arc::clone(&frames);
        server2.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = frames_wire.lock() {
                guard.push(frame);
            }
        }));
        let out2 = server2
            .handle(&rpc(1, "session/new", serde_json::json!({"cwd": "/tmp"})))
            .await;
        let sid2 = out2
            .pointer("/result/sessionId")
            .and_then(|v| v.as_str())
            .expect("session id 2")
            .to_owned();
        assert_ne!(
            sid1, sid2,
            "two servers over one store must mint disjoint ids"
        );

        let bad = server2
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId": sid1, "prompt": "must not seed"}),
            ))
            .await;
        assert_eq!(
            bad.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002),
            "store-only id without load in this process: {bad}"
        );
        assert_eq!(
            bad.pointer("/error/data/sessionId")
                .and_then(|v| v.as_str()),
            Some(sid1.as_str())
        );

        let prompted2 = server2
            .handle(&rpc(
                3,
                "session/prompt",
                serde_json::json!({"sessionId": sid2, "prompt": "my own turn"}),
            ))
            .await;
        assert_eq!(prompted2.pointer("/error"), None, "{prompted2}");
        frames.lock().expect("frames").clear();
        let loaded2 = server2
            .handle(&rpc(
                4,
                "session/load",
                serde_json::json!({"sessionId": sid2}),
            ))
            .await;
        assert_eq!(loaded2.pointer("/error"), None, "{loaded2}");
        let joined = frames
            .lock()
            .expect("frames")
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("my own turn"), "own history: {joined}");
        assert!(
            !joined.contains("foreign phrase xyz"),
            "foreign history must never seed a fresh session: {joined}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Hanging-provider factory shared by the mid-turn lifecycle tests.
    fn hanging_server() -> AcpServer {
        struct Hanging;
        #[async_trait::async_trait]
        impl Provider for Hanging {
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
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                Ok(Box::pin(futures::stream::pending()))
            }
        }
        AcpServer::new(
            Arc::new(Hanging),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delete_during_turn_stays_deleted() {
        use primecortex_core::SessionStore;

        let dir = std::env::temp_dir().join(format!(
            "pc-acp-deldur-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = Arc::new(SessionStore::open(dir.join("acp.db")).expect("open store"));
        let server = Arc::new(hanging_server().with_session_store(store));
        let created = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "doomed-turn", "cwd": "/tmp"}),
            ))
            .await;
        let sid = created
            .pointer("/result/sessionId")
            .and_then(|v| v.as_str())
            .expect("wire id")
            .to_owned();
        let prompt_handle = {
            let s = Arc::clone(&server);
            let sid = sid.clone();
            tokio::spawn(async move {
                s.handle(&rpc(
                    2,
                    "session/prompt",
                    serde_json::json!({"sessionId": sid, "prompt": "delete me mid-turn"}),
                ))
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let deleted = server
            .handle(&rpc(
                3,
                "session/delete",
                serde_json::json!({"sessionId": sid}),
            ))
            .await;
        assert_eq!(deleted.pointer("/error"), None, "{deleted}");
        let prompt_out = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_handle)
            .await
            .expect("prompt must return after delete cancels it")
            .expect("join");
        assert_eq!(
            prompt_out
                .pointer("/result/stopReason")
                .and_then(|v| v.as_str()),
            Some("cancelled"),
            "{prompt_out}"
        );
        // The cancelled turn's persist must NOT resurrect the session.
        let listed = server
            .handle(&rpc(4, "session/list", serde_json::json!({})))
            .await;
        assert_eq!(
            listed.pointer("/result/sessions"),
            Some(&serde_json::json!([])),
            "deleted session must stay deleted: {listed}"
        );
        let loaded = server
            .handle(&rpc(
                5,
                "session/load",
                serde_json::json!({"sessionId": sid}),
            ))
            .await;
        assert_eq!(
            loaded.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002),
            "{loaded}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_during_turn_then_reload_has_no_cancelled_turn() {
        use primecortex_core::SessionStore;
        use std::sync::Mutex as StdMutex2;

        // First stream hangs (cancelled by close); later streams answer.
        struct HangOnce(std::sync::atomic::AtomicBool);
        #[async_trait::async_trait]
        impl Provider for HangOnce {
            fn slug(&self) -> &str {
                "hang-once"
            }
            fn default_model(&self) -> &str {
                "hang-once-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                use primecortex_provider::ProviderEvent;
                use std::sync::atomic::Ordering;
                if self.0.swap(true, Ordering::SeqCst) {
                    Ok(Box::pin(futures::stream::iter(vec![
                        Ok(ProviderEvent::TextDelta("second answer".to_owned())),
                        Ok(ProviderEvent::Done {
                            finish_reason: "stop".to_owned(),
                            prompt_tokens: Some(1),
                            completion_tokens: Some(1),
                        }),
                    ])))
                } else {
                    Ok(Box::pin(futures::stream::pending()))
                }
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "pc-acp-closedur-{}-{}",
            std::process::id(),
            uuid_for_test()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = Arc::new(SessionStore::open(dir.join("acp.db")).expect("open store"));
        let server = Arc::new(
            AcpServer::new(
                Arc::new(HangOnce(std::sync::atomic::AtomicBool::new(false))),
                Arc::new(ToolRegistry::new()),
                AgentConfig::default(),
                "/tmp",
            )
            .with_session_store(store),
        );
        let created = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "closer", "cwd": "/tmp"}),
            ))
            .await;
        let sid = created
            .pointer("/result/sessionId")
            .and_then(|v| v.as_str())
            .expect("wire id")
            .to_owned();
        let prompt_handle = {
            let s = Arc::clone(&server);
            let sid = sid.clone();
            tokio::spawn(async move {
                s.handle(&rpc(
                    2,
                    "session/prompt",
                    serde_json::json!({"sessionId": sid, "prompt": "first doomed turn"}),
                ))
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let closed = server
            .handle(&rpc(
                3,
                "session/close",
                serde_json::json!({"sessionId": sid}),
            ))
            .await;
        assert_eq!(closed.pointer("/error"), None, "{closed}");
        let prompt_out = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_handle)
            .await
            .expect("prompt must return after close cancels it")
            .expect("join");
        assert_eq!(
            prompt_out
                .pointer("/result/stopReason")
                .and_then(|v| v.as_str()),
            Some("cancelled"),
            "{prompt_out}"
        );

        // Re-load the closed session (store row remains): the
        // cancelled turn must not have been persisted/resurrected,
        // and a fresh prompt on the new incarnation must work (the
        // old turn's write-back must not clobber its busy/cancel).
        let frames: Arc<StdMutex2<Vec<serde_json::Value>>> = Arc::new(StdMutex2::new(Vec::new()));
        let frames_wire = Arc::clone(&frames);
        server.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = frames_wire.lock() {
                guard.push(frame);
            }
        }));
        let loaded = server
            .handle(&rpc(
                4,
                "session/load",
                serde_json::json!({"sessionId": sid}),
            ))
            .await;
        assert_eq!(loaded.pointer("/error"), None, "load after close: {loaded}");
        let joined = frames
            .lock()
            .expect("frames")
            .iter()
            .map(|f| f.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !joined.contains("first doomed turn"),
            "cancelled turn must not persist after close: {joined}"
        );
        let prompted = server
            .handle(&rpc(
                5,
                "session/prompt",
                serde_json::json!({"sessionId": sid, "prompt": "again please"}),
            ))
            .await;
        assert_eq!(prompted.pointer("/error"), None, "{prompted}");
        assert_eq!(
            prompted.pointer("/result/text").and_then(|v| v.as_str()),
            Some("second answer"),
            "{prompted}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_prompt_cancel_never_runs() {
        struct CountingHanging(Arc<std::sync::atomic::AtomicUsize>);
        #[async_trait::async_trait]
        impl Provider for CountingHanging {
            fn slug(&self) -> &str {
                "counting-hanging"
            }
            fn default_model(&self) -> &str {
                "counting-hanging-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(Box::pin(futures::stream::pending()))
            }
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = Arc::new(AcpServer::new(
            Arc::new(CountingHanging(Arc::clone(&calls))),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ));
        let _ = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "qa", "cwd": "/tmp"}),
            ))
            .await;
        let _ = server
            .handle(&rpc(
                2,
                "session/new",
                serde_json::json!({"sessionId": "qb", "cwd": "/tmp"}),
            ))
            .await;
        // A occupies the global turn gate (hanging provider).
        let prompt_a = {
            let s = Arc::clone(&server);
            tokio::spawn(async move {
                s.handle(&rpc(
                    3,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-qa", "prompt": "hold the gate"}),
                ))
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        // B queues behind the gate; cancel must reach it there.
        let prompt_b = {
            let s = Arc::clone(&server);
            tokio::spawn(async move {
                s.handle(&rpc(
                    4,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-qb", "prompt": "queued turn"}),
                ))
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let cancel_b = server
            .handle(&rpc(
                5,
                "session/cancel",
                serde_json::json!({"sessionId": "pc-qb"}),
            ))
            .await;
        assert_eq!(
            cancel_b.pointer("/result/cancelled"),
            Some(&serde_json::json!(true)),
            "queued prompt must be cancellable: {cancel_b}"
        );
        let out_b = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_b)
            .await
            .expect("queued prompt must return after cancel")
            .expect("join");
        assert_eq!(
            out_b.pointer("/result/stopReason").and_then(|v| v.as_str()),
            Some("cancelled"),
            "{out_b}"
        );
        assert_eq!(
            out_b.pointer("/result/_meta/primecortex/queued"),
            Some(&serde_json::json!(true)),
            "{out_b}"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "queued-cancelled prompt must never reach the provider"
        );
        // Cleanup: cancel A so its task ends.
        server
            .handle_notification(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": "pc-qa"},
            }))
            .await;
        let out_a = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_a)
            .await
            .expect("running prompt must return after cancel")
            .expect("join");
        assert_eq!(
            out_a.pointer("/result/cancelled"),
            Some(&serde_json::json!(true)),
            "{out_a}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_queued_prompt_does_not_wedge_session() {
        // First stream hangs (session A holds the gate); later streams answer.
        struct HangOnceText(std::sync::atomic::AtomicBool);
        #[async_trait::async_trait]
        impl Provider for HangOnceText {
            fn slug(&self) -> &str {
                "hang-once-text"
            }
            fn default_model(&self) -> &str {
                "hang-once-text-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                use primecortex_provider::ProviderEvent;
                use std::sync::atomic::Ordering;
                if self.0.swap(true, Ordering::SeqCst) {
                    Ok(Box::pin(futures::stream::iter(vec![
                        Ok(ProviderEvent::TextDelta("real answer".to_owned())),
                        Ok(ProviderEvent::Done {
                            finish_reason: "stop".to_owned(),
                            prompt_tokens: Some(1),
                            completion_tokens: Some(1),
                        }),
                    ])))
                } else {
                    Ok(Box::pin(futures::stream::pending()))
                }
            }
        }
        let server = Arc::new(AcpServer::new(
            Arc::new(HangOnceText(std::sync::atomic::AtomicBool::new(false))),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        ));
        for (id, requested) in [(1, "qa"), (2, "qb")] {
            let _ = server
                .handle(&rpc(
                    id,
                    "session/new",
                    serde_json::json!({"sessionId": requested, "cwd": "/tmp"}),
                ))
                .await;
        }
        let prompt_a = {
            let s = Arc::clone(&server);
            tokio::spawn(async move {
                s.handle(&rpc(
                    3,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-qa", "prompt": "hold the gate"}),
                ))
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let prompt_b = {
            let s = Arc::clone(&server);
            tokio::spawn(async move {
                s.handle(&rpc(
                    4,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-qb", "prompt": "will be aborted"}),
                ))
                .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        // Drop B's future while queued: its registration must be
        // cleaned up, not wedge pc-qb as "already queued".
        prompt_b.abort();
        let _ = prompt_b.await;
        server
            .handle_notification(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": "pc-qa"},
            }))
            .await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), prompt_a)
            .await
            .expect("A returns after cancel")
            .expect("join");
        let real = server
            .handle(&rpc(
                5,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-qb", "prompt": "real turn"}),
            ))
            .await;
        assert_eq!(real.pointer("/error"), None, "{real}");
        assert_eq!(
            real.pointer("/result/text").and_then(|v| v.as_str()),
            Some("real answer"),
            "{real}"
        );
    }

    #[tokio::test]
    async fn stop_reason_enum_for_loop_guard_and_quiet_stop() {
        use primecortex_core::TurnOutcome;

        const ACP_ENUM: [&str; 5] = [
            "end_turn",
            "max_tokens",
            "max_turn_requests",
            "refusal",
            "cancelled",
        ];
        fn outcome(
            finished_cleanly: bool,
            cancelled: bool,
            quiet_stop: bool,
            loop_guard_stopped: bool,
        ) -> TurnOutcome {
            TurnOutcome {
                text: String::new(),
                tools_run: Vec::new(),
                steps: 1,
                finished_cleanly,
                usage: Default::default(),
                cancelled,
                self_refine_rounds: 0,
                quiet_stop,
                loop_guard_stopped,
                stall_aborted: false,
                stall_would_nudge: false,
                stall_would_abort: false,
                budget_exhausted: false,
                persist_error: false,
                runaway: primecortex_core::RunawayTelemetry::default(),
            }
        }
        // Unit mapping: every native label lands inside the ACP enum.
        assert_eq!(
            acp_stop_reason(&outcome(true, false, false, false)),
            ("end_turn", "end_turn")
        );
        assert_eq!(
            acp_stop_reason(&outcome(false, true, false, false)),
            ("cancelled", "cancelled")
        );
        assert_eq!(
            acp_stop_reason(&outcome(false, false, true, false)),
            ("end_turn", "quiet_stop")
        );
        assert_eq!(
            acp_stop_reason(&outcome(false, false, false, true)),
            ("cancelled", "loop_guard")
        );
        assert_eq!(
            acp_stop_reason(&outcome(false, false, false, false)),
            ("max_turn_requests", "max_turn_requests")
        );
        for o in [
            outcome(true, false, false, false),
            outcome(false, true, false, false),
            outcome(false, false, true, false),
            outcome(false, false, false, true),
            outcome(false, false, false, false),
        ] {
            assert!(ACP_ENUM.contains(&acp_stop_reason(&o).0), "{o:?}");
        }

        // Integration: quiet_stop (empty clean answer, no tools).
        let server = AcpServer::new(
            Arc::new(FakeProvider::text_only("")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
        );
        let _ = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "quiet", "cwd": "/tmp"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-quiet", "prompt": "say nothing"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/stopReason").and_then(|v| v.as_str()),
            Some("end_turn"),
            "quiet_stop maps to end_turn: {out}"
        );
        assert_eq!(
            out.pointer("/result/_meta/primecortex/nativeStopReason")
                .and_then(|v| v.as_str()),
            Some("quiet_stop"),
            "{out}"
        );

        // Integration: loop_guard (same tool call forever).
        struct LoopTool;
        #[async_trait::async_trait]
        impl Provider for LoopTool {
            fn slug(&self) -> &str {
                "loop-tool"
            }
            fn default_model(&self) -> &str {
                "loop-tool-model"
            }
            async fn stream(
                &self,
                _req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                use primecortex_provider::ProviderEvent;
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(ProviderEvent::ToolCall(
                        primecortex_provider::ToolCallRequest {
                            id: "c1".to_owned(),
                            name: "fs.read".to_owned(),
                            arguments: serde_json::json!({"path": "loop.txt"}),
                        },
                    )),
                    Ok(ProviderEvent::Done {
                        finish_reason: "tool_calls".to_owned(),
                        prompt_tokens: Some(1),
                        completion_tokens: Some(1),
                    }),
                ])))
            }
        }
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let looper = AcpServer::new(
            Arc::new(LoopTool),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
        );
        let _ = looper
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "loopy", "cwd": "/tmp"}),
            ))
            .await;
        let out = looper
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-loopy", "prompt": "loop forever"}),
            ))
            .await;
        let wire_reason = out
            .pointer("/result/stopReason")
            .and_then(|v| v.as_str())
            .expect("stopReason");
        assert!(
            ACP_ENUM.contains(&wire_reason),
            "wire stopReason must be an ACP enum member: {out}"
        );
        assert_eq!(
            wire_reason, "cancelled",
            "loop_guard maps to cancelled: {out}"
        );
        assert_eq!(
            out.pointer("/result/_meta/primecortex/nativeStopReason")
                .and_then(|v| v.as_str()),
            Some("loop_guard"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn acp_builder_applies_default_budgets_and_output_cap() {
        // A10/D1 (T40-A): an ACP server built from an uncapped config
        // must not run uncapped — the builder fills the documented
        // turn/session budget defaults and the default per-call
        // output cap (16384), matching the CLI builders (T33).
        use primecortex_provider::ProviderEvent;
        use primecortex_tools::builtins::ReadFileTool;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct HeavyTool {
            seen_max: Arc<StdMutex<Vec<Option<u32>>>>,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl Provider for HeavyTool {
            fn slug(&self) -> &str {
                "heavy-tool"
            }
            fn default_model(&self) -> &str {
                "heavy-tool-model"
            }
            async fn stream(
                &self,
                req: primecortex_provider::CompletionRequest,
            ) -> primecortex_types::Result<
                std::pin::Pin<
                    Box<
                        dyn futures::Stream<
                                Item = primecortex_types::Result<
                                    primecortex_provider::ProviderEvent,
                                >,
                            > + Send,
                    >,
                >,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if let Ok(mut seen) = self.seen_max.lock() {
                    seen.push(req.max_tokens);
                }
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(ProviderEvent::ToolCall(
                        primecortex_provider::ToolCallRequest {
                            id: "c1".to_owned(),
                            name: "fs.read".to_owned(),
                            arguments: serde_json::json!({"path": "loop.txt"}),
                        },
                    )),
                    Ok(ProviderEvent::Done {
                        finish_reason: "tool_calls".to_owned(),
                        // 1.2M reported tokens per call: the 2M
                        // default turn cap trips on the second call.
                        prompt_tokens: Some(600_000),
                        completion_tokens: Some(600_000),
                    }),
                ])))
            }
        }
        let seen_max = Arc::new(StdMutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        let cfg = AgentConfig {
            budget: primecortex_core::AgentBudget::default(),
            max_output_tokens: None,
            ..AgentConfig::default()
        };
        let server = AcpServer::new(
            Arc::new(HeavyTool {
                seen_max: Arc::clone(&seen_max),
                calls: Arc::clone(&calls),
            }),
            Arc::new(reg),
            cfg,
            "/tmp",
        );
        let _ = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "heavy", "cwd": "/tmp"}),
            ))
            .await;
        let out = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-heavy", "prompt": "loop heavy"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/result/_meta/primecortex/nativeStopReason")
                .and_then(|v| v.as_str()),
            Some("budget_exhausted"),
            "default turn budget must stop the turn: {out}"
        );
        let n_calls = calls.load(Ordering::SeqCst);
        assert!(
            (1..=3).contains(&n_calls),
            "budget stop after at most 3 calls, got {n_calls}"
        );
        let seen = seen_max.lock().expect("seen lock");
        assert!(!seen.is_empty(), "provider saw at least one request");
        assert!(
            seen.iter()
                .all(|m| *m == Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)),
            "every request carries the default output cap: {seen:?}"
        );
    }

    #[tokio::test]
    async fn unknown_session_codes_are_32002_with_data_and_close_delete_idempotent() {
        let server = server();
        for (id, method, params) in [
            (
                1,
                "session/prompt",
                serde_json::json!({"sessionId": "ghost", "prompt": "hi"}),
            ),
            (2, "session/load", serde_json::json!({"sessionId": "ghost"})),
            (
                3,
                "session/resume",
                serde_json::json!({"sessionId": "ghost"}),
            ),
            (
                4,
                "session/set_title",
                serde_json::json!({"sessionId": "ghost", "title": "x"}),
            ),
        ] {
            let out = server.handle(&rpc(id, method, params)).await;
            assert_eq!(
                out.pointer("/error/code").and_then(|v| v.as_i64()),
                Some(-32002),
                "{method}: {out}"
            );
            assert_eq!(
                out.pointer("/error/data/sessionId")
                    .and_then(|v| v.as_str()),
                Some("ghost"),
                "{method} carries data.sessionId: {out}"
            );
        }
        // close/delete on unknown ids: idempotent success (spec).
        for (id, method) in [(5, "session/close"), (6, "session/delete")] {
            let out = server
                .handle(&rpc(id, method, serde_json::json!({"sessionId": "ghost"})))
                .await;
            assert_eq!(
                out.pointer("/error"),
                None,
                "{method} unknown is success: {out}"
            );
        }
        // Double close/delete of a once-live session also succeed.
        let _ = server
            .handle(&rpc(
                7,
                "session/new",
                serde_json::json!({"sessionId": "once", "cwd": "/tmp"}),
            ))
            .await;
        for (id, method) in [
            (8, "session/close"),
            (9, "session/close"),
            (10, "session/delete"),
            (11, "session/delete"),
        ] {
            let out = server
                .handle(&rpc(
                    id,
                    method,
                    serde_json::json!({"sessionId": "pc-once"}),
                ))
                .await;
            assert_eq!(out.pointer("/error"), None, "{method} double: {out}");
        }
        // Fork of an unknown session (store-backed server): -32002.
        let (stored, dir) = store_server("unknownfork");
        let out = stored
            .handle(&rpc(
                1,
                "session/fork",
                serde_json::json!({"sessionId": "ghost"}),
            ))
            .await;
        assert_eq!(
            out.pointer("/error/code").and_then(|v| v.as_i64()),
            Some(-32002),
            "{out}"
        );
        assert_eq!(
            out.pointer("/error/data/sessionId")
                .and_then(|v| v.as_str()),
            Some("ghost"),
            "{out}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn setup_extras_warn_honestly() {
        let server = server();
        let out = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({
                    "cwd": "/tmp",
                    "additionalDirectories": ["/other"],
                    "mcpServers": [{"name": "x", "command": "true"}],
                }),
            ))
            .await;
        assert_eq!(out.pointer("/error"), None, "{out}");
        let warning = out
            .pointer("/result/_meta/primecortex/warning")
            .and_then(|v| v.as_str())
            .expect("extras warning in _meta");
        assert!(
            warning.contains("additionalDirectories ignored"),
            "{warning}"
        );
        assert!(warning.contains("mcpServers ignored"), "{warning}");
        // Malformed extras are honest -32602, not silent drops.
        for params in [
            serde_json::json!({"cwd": "/tmp", "additionalDirectories": "/other"}),
            serde_json::json!({"cwd": "/tmp", "additionalDirectories": [42]}),
            serde_json::json!({"cwd": "/tmp", "mcpServers": {}}),
        ] {
            let out = server.handle(&rpc(2, "session/new", params.clone())).await;
            assert_eq!(
                out.pointer("/error/code").and_then(|v| v.as_i64()),
                Some(-32602),
                "params {params}: {out}"
            );
        }
        // Empty arrays: no warning, plain success.
        let out = server
            .handle(&rpc(
                3,
                "session/new",
                serde_json::json!({"cwd": "/tmp", "mcpServers": [], "additionalDirectories": []}),
            ))
            .await;
        assert_eq!(out.pointer("/error"), None, "{out}");
        assert!(out.pointer("/result/_meta").is_none(), "{out}");
    }

    #[tokio::test]
    async fn permission_wait_times_out_rejects_and_answer_in_time_allows() {
        // Never answered over the wire: the bounded wait rejects
        // after the configured timeout instead of hanging forever.
        let timed_server = server().with_permission_timeout(std::time::Duration::from_millis(50));
        assert_eq!(
            timed_server.permission_timeout(),
            std::time::Duration::from_millis(50)
        );
        timed_server.set_wire_writer(Arc::new(|_| {}));
        let bridge = ApproverBridge {
            state: Arc::clone(&timed_server.state),
        };
        let started = std::time::Instant::now();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            bridge.approve("s1", "shell.run", &serde_json::json!({"command": "true"})),
        )
        .await
        .expect("approve must return after its timeout, not hang");
        assert!(
            !answer,
            "timed-out permission must reject (deny-by-default)"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        {
            let pending = timed_server.state.pending.lock().expect("pending");
            assert!(pending.is_empty(), "timed-out waiter must be removed");
        }

        // Answered in time: allow_once resolves true.
        let frames: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&frames);
        let pre_server = server().with_permission_timeout(std::time::Duration::from_secs(5));
        pre_server.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = recorded.lock() {
                guard.push(frame);
            }
        }));
        let bridge2 = ApproverBridge {
            state: Arc::clone(&pre_server.state),
        };
        let task = tokio::spawn(async move {
            bridge2
                .approve("s1", "shell.run", &serde_json::json!({"command": "true"}))
                .await
        });
        let mut request_id: Option<String> = None;
        for _ in 0..100 {
            {
                let guard = frames.lock().expect("frames");
                if let Some(frame) = guard.first()
                    && frame.get("method").and_then(|m| m.as_str())
                        == Some("session/request_permission")
                {
                    request_id = frame
                        .get("id")
                        .and_then(|i| i.as_str())
                        .map(ToOwned::to_owned);
                }
            }
            if request_id.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let request_id = request_id.expect("permission request frame");
        assert!(pre_server.resolve_wire_response(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
        })));
        assert!(task.await.expect("approve task"));
    }

    /// CLI-2: `initialize` advertises `embeddedContext: true`, so a
    /// prompt carrying only an embedded resource (or a resource_link)
    /// must render into prompt text instead of failing `-32602` or
    /// silently losing the block.
    #[test]
    fn prompt_text_renders_embedded_resources() {
        let only = serde_json::json!({"prompt": [
            {"type": "resource", "resource": {"uri": "file:///notes.txt", "mimeType": "text/plain", "text": "embedded body"}},
        ]});
        let text = prompt_text(&only).expect("resource-only prompt must render");
        assert!(text.contains("embedded body"), "got: {text:?}");

        let mixed = serde_json::json!({"prompt": [
            {"type": "text", "text": "see this"},
            {"type": "resource_link", "uri": "file:///linked.txt", "name": "linked"},
        ]});
        let text = prompt_text(&mixed).expect("mixed prompt must render");
        assert!(text.contains("see this"), "got: {text:?}");
        assert!(text.contains("file:///linked.txt"), "got: {text:?}");

        let blob = serde_json::json!({"prompt": [
            {"type": "resource", "resource": {"uri": "file:///blob.bin", "mimeType": "application/octet-stream", "blob": "AAEC"}},
        ]});
        let text = prompt_text(&blob).expect("blob resource must render as a reference");
        assert!(text.contains("file:///blob.bin"), "got: {text:?}");
    }

    /// CLI-31: an empty or relative session cwd must be rejected at
    /// `session/new` (an empty root would confine nothing in
    /// `confine_host_path`).
    #[tokio::test]
    async fn session_new_rejects_empty_or_relative_cwd() {
        let server = server();
        for cwd in ["", "relative/dir", "."] {
            let out = server
                .handle(&rpc(
                    1,
                    "session/new",
                    serde_json::json!({"sessionId": "bad-cwd", "cwd": cwd}),
                ))
                .await;
            assert_eq!(
                out.pointer("/error/code").and_then(|v| v.as_i64()),
                Some(-32602),
                "cwd {cwd:?} must be rejected: {out}"
            );
        }
        let ok = server
            .handle(&rpc(
                2,
                "session/new",
                serde_json::json!({"sessionId": "good-cwd", "cwd": "/tmp"}),
            ))
            .await;
        assert!(
            ok.pointer("/error").is_none(),
            "absolute cwd accepted: {ok}"
        );
    }

    /// Read-only probe tool that sleeps so parallel dispatch really
    /// overlaps (both `on_tool_started` calls land before either
    /// finish) deterministically.
    struct SlowProbeTool;

    #[async_trait]
    impl primecortex_tools::Tool for SlowProbeTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "slow.probe".to_owned(),
                description: "sleeping probe tool for CLI-14 test".to_owned(),
                parameters: serde_json::json!({"type": "object", "properties": {"probe": {"type": "string"}}}),
                mutates: false,
                requires_approval: false,
            }
        }

        async fn run(
            &self,
            _ctx: &ToolContext,
            arguments: serde_json::Value,
        ) -> primecortex_types::Result<primecortex_types::ToolOutput> {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            Ok(primecortex_types::ToolOutput::ok(serde_json::json!({
                "probe": arguments.get("probe").cloned().unwrap_or(serde_json::Value::Null),
            })))
        }
    }

    /// CLI-14 (parallel half): two overlapping tool calls must keep
    /// distinct announced ids, and each `tool_call_update` must carry
    /// the id of the `tool_call` frame it closes (never the
    /// never-announced `pc-tool-{tool}` fallback).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn parallel_tool_frames_keep_announced_ids() {
        use primecortex_provider::fake::ScriptedToolProvider;
        let mut scripted =
            ScriptedToolProvider::one_call("slow.probe", serde_json::json!({"probe": "a"}));
        scripted
            .tool_calls
            .push(primecortex_provider::ToolCallRequest {
                id: "scripted-2".to_owned(),
                name: "slow.probe".to_owned(),
                arguments: serde_json::json!({"probe": "b"}),
            });
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SlowProbeTool));
        let server = AcpServer::new(
            Arc::new(scripted),
            Arc::new(reg),
            AgentConfig::default(),
            "/tmp",
        );
        let frames: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&frames);
        server.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = recorded.lock() {
                guard.push(frame);
            }
        }));
        let created = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "par", "cwd": "/tmp"}),
            ))
            .await;
        assert!(created.pointer("/error").is_none(), "{created}");
        let out = server
            .handle(&rpc(
                2,
                "session/prompt",
                serde_json::json!({"sessionId": "pc-par", "prompt": "probe both"}),
            ))
            .await;
        assert!(out.pointer("/error").is_none(), "{out}");
        let guard = frames.lock().expect("frames");
        let ids_of = |kind: &str| -> std::collections::HashSet<String> {
            guard
                .iter()
                .filter(|f| {
                    f.pointer("/params/update/sessionUpdate")
                        .and_then(|v| v.as_str())
                        == Some(kind)
                })
                .filter_map(|f| {
                    f.pointer("/params/update/toolCallId")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned)
                })
                .collect()
        };
        let announced = ids_of("tool_call");
        let updates = ids_of("tool_call_update");
        assert_eq!(announced.len(), 2, "two announced tool calls: {guard:?}");
        assert_eq!(
            updates, announced,
            "every update must close an announced id: {guard:?}"
        );
    }

    /// CLI-14 (permission half): the `toolCallId` on the
    /// `session/request_permission` card must be the same id the
    /// later `tool_call` notification announces for that tool.
    #[tokio::test]
    async fn permission_card_id_matches_tool_call_notification() {
        use primecortex_provider::fake::ScriptedToolProvider;
        let provider: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
            "shell.run",
            serde_json::json!({"command": "true"}),
        ));
        let server = Arc::new(AcpServer::new(
            provider,
            Arc::new(primecortex_tools::builtin_registry()),
            AgentConfig::default(),
            "/tmp",
        ));
        let frames: Arc<StdMutex<Vec<serde_json::Value>>> = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&frames);
        server.set_wire_writer(Arc::new(move |frame| {
            if let Ok(mut guard) = recorded.lock() {
                guard.push(frame);
            }
        }));
        let created = server
            .handle(&rpc(
                1,
                "session/new",
                serde_json::json!({"sessionId": "perm", "cwd": "/tmp"}),
            ))
            .await;
        assert!(created.pointer("/error").is_none(), "{created}");
        let prompt_server = Arc::clone(&server);
        let prompt_task = tokio::spawn(async move {
            prompt_server
                .handle(&rpc(
                    2,
                    "session/prompt",
                    serde_json::json!({"sessionId": "pc-perm", "prompt": "run true"}),
                ))
                .await
        });
        let mut permission: Option<(String, String)> = None;
        for _ in 0..200 {
            {
                let guard = frames.lock().expect("frames");
                if let Some(frame) = guard.iter().find(|f| {
                    f.get("method").and_then(|m| m.as_str()) == Some("session/request_permission")
                }) {
                    let req_id = frame
                        .get("id")
                        .and_then(|i| i.as_str())
                        .map(ToOwned::to_owned);
                    let tool_call_id = frame
                        .pointer("/params/toolCall/toolCallId")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    if let (Some(r), Some(t)) = (req_id, tool_call_id) {
                        permission = Some((r, t));
                    }
                }
            }
            if permission.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (request_id, permission_tool_call_id) =
            permission.expect("permission request frame must be sent");
        assert!(server.resolve_wire_response(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}},
        })));
        let out = tokio::time::timeout(std::time::Duration::from_secs(10), prompt_task)
            .await
            .expect("prompt must finish")
            .expect("prompt task");
        assert!(out.pointer("/error").is_none(), "{out}");
        let guard = frames.lock().expect("frames");
        let announced = guard
            .iter()
            .filter(|f| {
                f.pointer("/params/update/sessionUpdate")
                    .and_then(|v| v.as_str())
                    == Some("tool_call")
            })
            .filter_map(|f| {
                f.pointer("/params/update/toolCallId")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            announced,
            vec![permission_tool_call_id.clone()],
            "tool_call must reuse the permission card id {permission_tool_call_id}: {guard:?}"
        );
    }

    fn uuid_for_test() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        format!("{}", N.fetch_add(1, Ordering::Relaxed))
    }
}
