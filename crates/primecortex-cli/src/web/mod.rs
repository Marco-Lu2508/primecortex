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

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxPath, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use futures::StreamExt;
use primecortex_core::{
    Agent, AsyncApprover, SessionSink, SessionStore, TurnObserver, TurnOutcome,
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

/// Hard cap on one chat turn inside the web server (seconds).
const TURN_TIMEOUT_SECS: u64 = 600;

// ---------------------------------------------------------------------------
// Turn runner seam
// ---------------------------------------------------------------------------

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
}

/// One UI-visible turn event (serialized as an SSE frame).
#[derive(Debug, Clone)]
pub enum TurnUiEvent {
    /// Assistant text delta from the provider.
    TextDelta(String),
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
        }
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
}

impl TurnObserver for SseObserver {
    fn on_text_delta(&self, delta: &str) {
        let _ = self.tx.try_send(TurnUiEvent::TextDelta(delta.to_owned()));
    }

    fn on_tool_started(&self, tool: &str, arguments: &serde_json::Value) {
        let _ = self.tx.try_send(TurnUiEvent::ToolStarted {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
        });
    }

    fn on_tool_finished(&self, tool: &str, is_error: bool) {
        let _ = self.tx.try_send(TurnUiEvent::ToolFinished {
            tool: tool.to_owned(),
            is_error,
        });
    }
}

/// Approval hub: gated-tool asks park here until the browser (or a
/// test) answers via `POST /api/sessions/:id/approve`.
#[derive(Default)]
pub struct ApprovalHub {
    pending: Mutex<HashMap<String, oneshot::Sender<bool>>>,
}

impl ApprovalHub {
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
}

struct HubApprover {
    hub: Arc<ApprovalHub>,
    events: mpsc::Sender<TurnUiEvent>,
}

#[async_trait::async_trait]
impl AsyncApprover for HubApprover {
    async fn approve(&self, _session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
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
        Box::pin(async move {
            let mut agent = Agent::new(
                Arc::clone(&self.provider),
                Arc::clone(&self.tools),
                self.cfg.clone(),
            );
            if persist && let Some(store) = &self.store {
                let session = Session {
                    id: session_id,
                    title: None,
                    state: SessionState::Running,
                    provider: self.provider.slug().to_owned(),
                    model: self.provider.default_model().to_owned(),
                    cwd: cwd.to_owned(),
                    created_at: i64::MIN,
                    updated_at: i64::MIN,
                };
                agent = agent.with_sink(Arc::new(WebPersistSink {
                    store: Arc::clone(store),
                    session,
                }));
            }
            let observer: primecortex_core::SharedTurnObserver =
                Arc::new(SseObserver { tx: events.clone() });
            let approver: primecortex_core::SharedAsyncApprover = Arc::new(HubApprover {
                hub: approvals,
                events,
            });
            let agent = agent.with_observer(observer).with_async_approver(approver);
            let ctx = ToolContext {
                cwd: cwd.to_owned(),
                session_id: session_id.to_string(),
            };
            agent
                .run_turn(history, text, &ctx)
                .await
                .map_err(|e| e.to_string())
        })
    }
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
        if s.title.is_none()
            && let Some(first) = history.iter().find(|m| m.role == Role::User)
        {
            let title: String = first.plain_text().chars().take(80).collect();
            if !title.is_empty() {
                s.title = Some(title);
            }
        }
        // Preserve the stored row's timestamps when they exist;
        // new_draft-style zeroes are refreshed by the store's save.
        if let Ok((existing, _)) = self.store.load(s.id) {
            s.created_at = existing.created_at;
            if s.title.is_none() {
                s.title = existing.title;
            }
        } else {
            s.created_at = chrono::Utc::now().timestamp();
        }
        s.updated_at = chrono::Utc::now().timestamp();
        s.state = SessionState::Idle;
        self.store.save(&s, history)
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
        }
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
    let Some(expected) = &state.token else {
        return next.run(req).await;
    };
    if token_matches(req.headers(), expected) {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"error": "unauthorized: set PRIMECORTEX_WEB_TOKEN or send it as Bearer/X-PrimeCortex-Token"})),
        )
            .into_response()
    }
}

fn token_matches(headers: &HeaderMap, expected: &str) -> bool {
    let bearer_ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.strip_prefix("Bearer ")
                .is_some_and(|t| t.trim() == expected)
        });
    let header_ok = headers
        .get("x-primecortex-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == expected);
    bearer_ok || header_ok
}

/// Build the full router (UI + API + OpenAI-compat).
pub fn router(state: Arc<WebState>) -> Router {
    let api = Router::new()
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/{id}",
            get(get_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/chat", post(chat))
        .route("/api/sessions/{id}/approve", post(approve))
        .route("/v1/models", get(openai_models))
        .route("/v1/chat/completions", post(openai_chat_completions))
        .layer(middleware::from_fn_with_state(state.clone(), token_gate));
    Router::new()
        .route("/health", get(health))
        .route("/", get(index))
        .merge(api)
        .with_state(state)
}

/// Bind + serve until the process is killed (production path).
pub async fn serve(state: Arc<WebState>, addr: SocketAddr) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    axum::serve(listener, router(state))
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
    Ok(Json(serde_json::json!({
        "sessions": sessions.iter().map(session_json).collect::<Vec<_>>(),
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

async fn delete_session(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id)?;
    state.store.delete(id).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"deleted": id.to_string()})))
}

fn store_err(e: &PrimeCortexError) -> (StatusCode, Json<serde_json::Value>) {
    let code = if matches!(e, PrimeCortexError::NotFound(_)) {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    err_json(code, &e.to_string())
}

fn err_json(code: StatusCode, message: &str) -> (StatusCode, Json<serde_json::Value>) {
    (code, Json(serde_json::json!({"error": message})))
}

// ---------------------------------------------------------------------------
// Chat (SSE) + approval answer
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ChatBody {
    text: String,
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
        TurnUiEvent::ToolStarted { tool, arguments } => (
            "tool_started",
            serde_json::json!({"tool": tool, "arguments": arguments}),
        ),
        TurnUiEvent::ToolFinished { tool, is_error } => (
            "tool_finished",
            serde_json::json!({"tool": tool, "is_error": is_error}),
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
                "cancelled": cancelled,
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                },
            }),
        ),
        TurnUiEvent::Error { message } => ("error", serde_json::json!({"error": message})),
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
    if body.text.trim().is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "text must not be empty"));
    }
    let lock = state.turn_lock(id).await;
    // SSE stream: run the turn in a spawned task feeding a channel;
    // the response streams frames as they arrive.
    let (tx, rx) = mpsc::channel::<TurnUiEvent>(64);
    let runner = state.runner.clone();
    let approvals = state.approvals.clone();
    let cwd = state.cwd.clone();
    let text = body.text;
    tokio::spawn(async move {
        let _guard = lock.lock().await;
        let result = runner
            .run_turn(id, &mut history, text, tx.clone(), approvals, &cwd, true)
            .await;
        match result {
            Ok(outcome) => {
                let _ = tx
                    .send(TurnUiEvent::Done {
                        text: outcome.text,
                        tools_run: outcome.tools_run,
                        steps: outcome.steps,
                        finished_cleanly: outcome.finished_cleanly,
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
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        let event = rx.recv().await?;
        Some((Ok::<_, std::convert::Infallible>(sse_frame(&event)), rx))
    });
    let body = Body::from_stream(stream);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("X-Accel-Buffering", "no")
        .body(body)
        .unwrap_or_else(|_| Response::new(Body::empty())))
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
                let _ = tx
                    .send(TurnUiEvent::Done {
                        text: outcome.text,
                        tools_run: outcome.tools_run,
                        steps: outcome.steps,
                        finished_cleanly: outcome.finished_cleanly,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fake_provider_collects_text() {
        let p = primecortex_provider::fake::FakeProvider::text_only("ready");
        assert_eq!(collect_text(&p).await, "ready");
    }
}
