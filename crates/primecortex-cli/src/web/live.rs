//! Full-duplex live call WebSocket relay (`/api/live/ws`) with
//! one-time ticket auth, strict Same-Origin validation, and a non-blocking
//! asynchronous Agent Lane (`live.run_task`, `live.task_status`, `live.task_update`).

use super::app_gate as gate_mod;
use super::live_backend::{CallRequest, Kind, live_models, open_call, standard_model};
use super::skydive::{self, Skydive};
use super::{TurnUiEvent, WebState, validate_ws_origin};
use axum::Json;
use axum::extract::ws::{Message as AxumWsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use futures::{SinkExt, StreamExt};
use primecortex_provider::gemini_live::{
    GEMINI_LIVE_VOICES, GeminiLiveBackend, LiveServerEvent, LiveTaskRegistry, LiveTaskStatus,
    LiveToolResponseItem, live_bridge_tool_definitions,
};
use primecortex_provider::live_session::{LiveCommand, LiveSender};
use primecortex_provider::openai_realtime::OPENAI_REALTIME_VOICES;
use primecortex_provider::vertex::VertexAuth;
use primecortex_types::{Message, SessionId};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const LIVE_TICKET_TTL: Duration = Duration::from_secs(60);

/// `POST /api/live/ticket` — issue a short-lived (60s), single-use WebSocket
/// ticket behind `token_gate` (stored in the shared scoped ticket
/// store; consumed by the gate for `/api/live/ws` only).
pub(super) async fn issue_live_ticket_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let ticket = uuid::Uuid::new_v4().to_string();
    let exp = Instant::now() + LIVE_TICKET_TTL;
    {
        let mut guard = state.ws_tickets.lock().await;
        let now = Instant::now();
        guard.retain(|_, t| t.expires_at > now);
        guard.insert(
            ticket.clone(),
            super::ratelimit::WsTicket {
                scope: "live".to_owned(),
                expires_at: exp,
            },
        );
    }
    Json(serde_json::json!({
        "ticket": ticket,
        "expires_in_secs": LIVE_TICKET_TTL.as_secs(),
    }))
}

/// `GET /api/live/config` — connected call backends and their models from `models.dev`,
/// live account discovery, and user `media-models.json` / env overrides (minimal fallback only when offline).
pub(super) async fn get_live_config_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "vertex_ready": Kind::Vertex.connected(&state),
        "gemini_api_ready": Kind::GeminiApi.connected(&state),
        "openai_ready": Kind::OpenAi.connected(&state),
        "standard_ready": Kind::Standard.connected(&state),
        "default_backend": "auto",
        "vertex_models": live_models(&state, Kind::Vertex),
        "gemini_api_models": live_models(&state, Kind::GeminiApi),
        "openai_models": live_models(&state, Kind::OpenAi),
        "standard_model": standard_model(&state),
        "voices": GEMINI_LIVE_VOICES,
        "openai_voices": OPENAI_REALTIME_VOICES,
        "allow_custom_model_id": true,
    }))
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct LiveWsQuery {
    #[serde(default)]
    pub session_id: Option<String>,
}

/// `GET /api/live/ws` — full-duplex browser audio/video relay with strict Same-Origin protection.
pub(super) async fn ws_live_handler(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(query): Query<LiveWsQuery>,
    ws: WebSocketUpgrade,
) -> std::result::Result<Response, (StatusCode, Json<serde_json::Value>)> {
    validate_ws_origin(&state, &headers).await?;
    Ok(ws.on_upgrade(move |socket| handle_live_ws(state, socket, query.session_id)))
}

#[derive(Debug, Deserialize, Default)]
struct BrowserLiveStart {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    voice: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    system_instruction: Option<String>,
    #[serde(default)]
    vad_start: Option<String>,
    #[serde(default)]
    vad_end: Option<String>,
    #[serde(default)]
    silence_ms: Option<u32>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    ws_url_override: Option<String>,
    /// Let the model see this computer's screen and control it.
    #[serde(default)]
    skydive: bool,
    /// Text in the floating bar while the pointer rests there.
    #[serde(default)]
    skydive_bar_text: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BrowserLiveCommand {
    Start(Box<BrowserLiveStart>),
    Audio {
        data: String,
    },
    Video {
        data: String,
    },
    Text {
        text: String,
    },
    /// `stop` or `resume` desktop control; the call goes on.
    Control {
        action: String,
    },
    /// Answer a gate question shown in the floating bar.
    GateAnswer {
        /// Question id from the `control_question` frame.
        id: String,
        /// Whether the user approved (or did not cancel the review).
        approved: bool,
        /// With `approved: true` on an app question: remember it.
        always: bool,
    },
    Stop,
}

/// Return `raw` only when it is a loopback-only WebSocket URL with
/// no userinfo (WEB-2): the authority is parsed and its host must
/// be exactly `127.0.0.1`, `localhost`, or `[::1]` (with an
/// optional numeric port). A prefix check is not enough —
/// `ws://127.0.0.1:9@attacker.example/` *starts* like loopback but
/// its host is the attacker's, and the connector would send the
/// server's Authorization header there.
fn safe_loopback_ws_override(raw: &str) -> Option<String> {
    let url = raw.trim();
    let authority = url.strip_prefix("ws://")?.split('/').next()?;
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        // SAFETY-UTF8: `end + 1` crosses the ASCII `]` found by `find`.
        #[allow(clippy::string_slice)]
        let after = &rest[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return None,
        };
        // SAFETY-UTF8: `end` is a boundary in `rest` per `find`.
        #[allow(clippy::string_slice)]
        let host_part = &rest[..end];
        (host_part, port)
    } else {
        if authority.matches(':').count() > 1 {
            return None;
        }
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if let Some(port) = port
        && port.parse::<u16>().is_err()
    {
        return None;
    }
    if ["127.0.0.1", "localhost", "::1"]
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        Some(url.to_owned())
    } else {
        None
    }
}

async fn handle_live_ws(
    state: Arc<WebState>,
    socket: WebSocket,
    initial_session_id: Option<String>,
) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::channel::<serde_json::Value>(128);

    let writer_task = tokio::spawn(async move {
        while let Some(payload) = ui_rx.recv().await {
            if ws_tx
                .send(AxumWsMsg::Text(payload.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });

    // Wait for initial `start` command from the browser.
    let start_cmd = loop {
        match ws_rx.next().await {
            Some(Ok(AxumWsMsg::Text(txt))) => {
                match serde_json::from_str::<BrowserLiveCommand>(&txt) {
                    Ok(cmd @ BrowserLiveCommand::Start(_)) => break Some(cmd),
                    Ok(BrowserLiveCommand::Stop) => break None,
                    _ => {}
                }
            }
            Some(Ok(AxumWsMsg::Close(_))) | None => break None,
            _ => {}
        }
    };

    let Some(BrowserLiveCommand::Start(start_box)) = start_cmd else {
        drop(ui_tx);
        let _ = writer_task.await;
        return;
    };
    let BrowserLiveStart {
        backend,
        model,
        voice,
        location,
        project_id,
        system_instruction,
        vad_start,
        vad_end,
        silence_ms,
        session_id,
        ws_url_override,
        skydive: want_control,
        skydive_bar_text: _bar_text,
    } = *start_box;

    let active_session_id = session_id.or(initial_session_id);
    let sys = system_instruction
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(
            "You are PrimeCortex in a real-time voice call. Reply concisely and naturally. \
             For real actions (files, shell, browser, plugins, research), call `live.run_task` \
             so work runs asynchronously while you keep talking.",
        )
        .to_owned();

    // Direct control exists only in the desktop app: the backend must run
    // on the computer the user sits at, not on some server.
    let (control_tx, mut control_rx) = tokio::sync::mpsc::channel::<skydive::Output>(32);
    let mut control = None;
    let settings = state
        .data_dir
        .as_deref()
        .map(super::settings_api::AppSettings::load)
        .unwrap_or_default();
    if want_control {
        // One gate per server: the live loop and `computer.use`
        // share it, so an answer in the bar reaches both. Its
        // questions go to the browser, which shows them in the
        // floating bar even while the main window is minimized.
        let gate = Arc::clone(&state.app_gate);
        let ui_for_gate = ui_tx.clone();
        gate.set_sink(std::sync::Arc::new(move |ask| {
            let ui = ui_for_gate.clone();
            Box::pin(async move {
                let _ = ui.send(gate_mod::ask_json(&ask)).await;
            })
        }))
        .await;
        let full_access = state.approvals.mode() == super::gate::ApprovalMode::FullAuto;
        let started = if primecortex_tools::desktop_app_available() {
            // The frame rate depends on the chosen backend, which
            // `open_call` resolves; start at the configured rate and
            // never above the provider cap (see `frame_interval`).
            let interval = skydive::frame_interval("gemini", &settings.skydive_model_speed);
            Skydive::start(
                settings.skydive_pointer_ms,
                control_tx,
                gate,
                full_access,
                interval,
            )
        } else {
            Err("desktop control needs the PrimeCortex desktop app".to_owned())
        };
        match started {
            Ok(engine) => control = Some(engine),
            Err(e) => {
                super::skydive_tool::failed_to_start(&e);
                let _ = ui_tx
                    .send(serde_json::json!({ "type": "error", "message": e }))
                    .await;
                drop(ui_tx);
                let _ = writer_task.await;
                return;
            }
        }
    }
    let mut tools = live_bridge_tool_definitions();
    let mut sys = sys;
    if control.is_some() {
        tools.extend(skydive::tool_definitions());
        sys = format!("{sys}\n\n{}", skydive::INSTRUCTIONS);
        let own = settings.skydive_instructions.trim();
        if !own.is_empty() {
            sys = format!("{sys}\n\nThe user's own rules:\n{own}");
        }
        let memory = settings.skydive_memory.trim();
        if !memory.is_empty() {
            sys = format!("{sys}\n\nWhat you remember from the last call:\n{memory}");
        }
    }

    // Only allow a parsed loopback ws_url_override in debug/tests
    // (never let untrusted clients redirect auth headers — the
    // authority must parse to a loopback host with no userinfo).
    let safe_override = ws_url_override
        .or_else(|| std::env::var("PRIMECORTEX_LIVE_WS_OVERRIDE").ok())
        .and_then(|u| safe_loopback_ws_override(&u));

    let request = CallRequest {
        backend,
        model,
        voice,
        location,
        project_id,
        vad_start,
        vad_end,
        silence_ms: silence_ms.unwrap_or(450),
        system: sys,
        tools,
        needs_vision: control.is_some(),
        ws_url_override: safe_override,
    };
    let call = match open_call(&state, request).await {
        Ok(c) => c,
        Err(e) => {
            if want_control {
                super::skydive_tool::failed_to_start(&e);
            }
            let _ = ui_tx
                .send(serde_json::json!({ "type": "error", "message": e }))
                .await;
            drop(ui_tx);
            let _ = writer_task.await;
            return;
        }
    };
    let _running = control
        .as_ref()
        .map(|_| super::skydive_tool::Running::begin());
    let _ = ui_tx
        .send(serde_json::json!({
            "type": "ready",
            "backend": call.kind.id(),
            "model": call.model,
            "voice": call.voice,
            // Chat models answer with text; the browser reads it aloud.
            "speak": call.kind == Kind::Standard,
        }))
        .await;
    for notice in call.notices {
        let _ = ui_tx
            .send(serde_json::json!({ "type": "notice", "message": notice }))
            .await;
    }

    let live_sender = call.session.sender.clone();
    let mut live_events = call.session.events;
    let task_registry = LiveTaskRegistry::new();
    let task_cancels: Arc<Mutex<HashMap<String, CancellationToken>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Spawn upstream-to-browser + async Agent-Lane pump
    let ui_tx_ev = ui_tx.clone();
    let sender_ev = live_sender.clone();
    let state_ev = Arc::clone(&state);
    let reg_ev = task_registry.clone();
    let cancels_ev = Arc::clone(&task_cancels);
    let sess_ev = active_session_id.clone();

    // Deliver what the control engine produces. Its pictures come from
    // here, so the browser does not have to share the screen.
    let (sender_ctl, ui_tx_ctl) = (live_sender.clone(), ui_tx.clone());
    let control_task = tokio::spawn(async move {
        while let Some(out) = control_rx.recv().await {
            match out {
                skydive::Output::Frame(b64) => {
                    let _ = sender_ctl.send(LiveCommand::Frame(b64)).await;
                }
                skydive::Output::Response(r) => {
                    let _ = sender_ctl.send(LiveCommand::ToolResponses(vec![r])).await;
                }
                skydive::Output::Ui(v) => {
                    let _ = ui_tx_ctl.send(v).await;
                }
                skydive::Output::Overlay(mut v) => {
                    v["op"] = serde_json::json!("overlay");
                    if let Err(e) = primecortex_tools::desktop_app_request(v).await {
                        tracing::warn!("overlay: {e}");
                    }
                }
            }
        }
    });

    // Tail of the transcript, kept as memory for the next call
    // (only when control runs; typeless text never leaves here).
    let memory_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let memory_ev = Arc::clone(&memory_lines);
    let control_ev = control.clone();
    let ev_task = tokio::spawn(async move {
        while let Some(item) = live_events.recv().await {
            let ev = match item {
                Ok(e) => e,
                Err(e) => {
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "error", "message": e.to_string() }))
                        .await;
                    break;
                }
            };
            match ev {
                LiveServerEvent::SetupComplete => {}
                LiveServerEvent::Notice(message) => {
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "notice", "message": message }))
                        .await;
                }
                LiveServerEvent::AudioChunk {
                    mime_type,
                    data_base64,
                } => {
                    let _ = ui_tx_ev
                        .send(serde_json::json!({
                            "type": "audio",
                            "mime_type": mime_type,
                            "data": data_base64,
                        }))
                        .await;
                }
                LiveServerEvent::TextDelta(text) => {
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "text", "text": text }))
                        .await;
                }
                LiveServerEvent::InputTranscript(text) => {
                    {
                        let mut lines = memory_ev.lock().await;
                        lines.push(format!("User: {text}"));
                        let excess = lines.len().saturating_sub(48);
                        if excess > 0 {
                            lines.drain(..excess);
                        }
                    }
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "input_transcript", "text": text }))
                        .await;
                }
                LiveServerEvent::OutputTranscript(text) => {
                    {
                        let mut lines = memory_ev.lock().await;
                        lines.push(format!("Assistant: {text}"));
                        let excess = lines.len().saturating_sub(48);
                        if excess > 0 {
                            lines.drain(..excess);
                        }
                    }
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "output_transcript", "text": text }))
                        .await;
                }
                LiveServerEvent::Interrupted => {
                    if let Some(c) = &control_ev {
                        c.interrupt();
                    }
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "interrupted" }))
                        .await;
                }
                LiveServerEvent::TurnComplete => {
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "turn_complete" }))
                        .await;
                }
                LiveServerEvent::ResumptionHandle(_) => {}
                LiveServerEvent::GoAway { time_left } => {
                    let _ = ui_tx_ev
                        .send(serde_json::json!({ "type": "go_away", "time_left": time_left }))
                        .await;
                }
                LiveServerEvent::ToolCallCancellation(ids) => {
                    let guard = cancels_ev.lock().await;
                    for id in ids {
                        if let Some(tok) = guard.get(&id) {
                            tok.cancel();
                        }
                    }
                }
                LiveServerEvent::Usage {
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                    total_tokens,
                } => {
                    // PROV-24 (smallest cross-scope change): surface
                    // billed Live usage to the UI instead of dropping
                    // it; budget debiting stays with the WEB area.
                    let _ = ui_tx_ev
                        .send(serde_json::json!({
                            "type": "usage",
                            "prompt_tokens": prompt_tokens,
                            "completion_tokens": completion_tokens,
                            "cached_tokens": cached_tokens,
                            "total_tokens": total_tokens,
                        }))
                        .await;
                }
                LiveServerEvent::ToolCall(calls) => {
                    let mut responses = Vec::with_capacity(calls.len());
                    for call in calls {
                        // Queued: the engine answers when the steps are done.
                        if let Some(c) = &control_ev
                            && Skydive::handles(&call.name)
                        {
                            c.submit(call).await;
                            continue;
                        }
                        let resp_val = handle_live_bridge_tool(
                            &call.name,
                            &call.arguments,
                            &state_ev,
                            &reg_ev,
                            &cancels_ev,
                            &sender_ev,
                            &ui_tx_ev,
                            sess_ev.as_deref(),
                        )
                        .await;
                        responses.push(LiveToolResponseItem {
                            id: call.id,
                            name: call.name,
                            response: resp_val,
                        });
                    }
                    if !responses.is_empty() {
                        let _ = sender_ev.send(LiveCommand::ToolResponses(responses)).await;
                    }
                }
            }
        }
    });

    // Forward browser commands into the session until hangup.
    while let Some(msg) = ws_rx.next().await {
        match msg {
            Ok(AxumWsMsg::Text(txt)) => {
                if let Ok(cmd) = serde_json::from_str::<BrowserLiveCommand>(&txt) {
                    match cmd {
                        BrowserLiveCommand::Audio { data } => {
                            if live_sender.send(LiveCommand::Audio(data)).await.is_err() {
                                break;
                            }
                        }
                        BrowserLiveCommand::Video { data } => {
                            if live_sender.send(LiveCommand::Frame(data)).await.is_err() {
                                break;
                            }
                        }
                        BrowserLiveCommand::Text { text } => {
                            if live_sender.send(LiveCommand::Text(text)).await.is_err() {
                                break;
                            }
                        }
                        BrowserLiveCommand::Control { action } => {
                            let Some(c) = &control else { continue };
                            let state = if action == "resume" {
                                c.resume();
                                "watching"
                            } else {
                                c.stop();
                                "stopped"
                            };
                            let _ = ui_tx
                                .send(serde_json::json!({ "type": "control", "state": state }))
                                .await;
                        }
                        BrowserLiveCommand::GateAnswer {
                            id,
                            approved,
                            always,
                        } => {
                            if let Some(c) = &control {
                                let gate = c.gate();
                                if approved && always {
                                    // The app id rides in the pending
                                    // question; the bar sends it back
                                    // as part of the answer frame, and
                                    // the gate remembers it here.
                                    if let Some(app_id) = gate.pending_app(&id).await {
                                        gate.allow_always(&app_id);
                                    }
                                }
                                let _ = gate.answer(&id, approved).await;
                            }
                        }
                        BrowserLiveCommand::Stop => break,
                        BrowserLiveCommand::Start(_) => {}
                    }
                }
            }
            Ok(AxumWsMsg::Close(_)) | Err(_) => break,
            _ => {}
        }
    }

    // Cancel any background tasks when the call ends.
    {
        let guard = task_cancels.lock().await;
        for tok in guard.values() {
            tok.cancel();
        }
    }
    if control.is_some()
        && let Some(dir) = state.data_dir.as_deref()
    {
        // Remember the tail of this call for the next one; the user
        // can wipe it in Settings (reset memory).
        let mut kept = super::settings_api::AppSettings::load(dir);
        let tail: Vec<String> = memory_lines
            .lock()
            .await
            .iter()
            .rev()
            .take(24)
            .rev()
            .cloned()
            .collect();
        if !tail.is_empty() {
            kept.skydive_memory = tail.join("\n");
            let _ = kept.save(dir);
        }
    }
    if let Some(c) = &control {
        c.stop();
        let clear = serde_json::json!({ "op": "overlay", "items": [], "seconds": 1 });
        let _ = primecortex_tools::desktop_app_request(clear).await;
    }
    drop(control);
    ev_task.abort();
    control_task.abort();
    drop(live_sender);
    drop(ui_tx);
    let _ = writer_task.await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_live_bridge_tool(
    name: &str,
    args: &serde_json::Value,
    state: &Arc<WebState>,
    registry: &LiveTaskRegistry,
    cancels: &Arc<Mutex<HashMap<String, CancellationToken>>>,
    live_sender: &LiveSender,
    ui_tx: &tokio::sync::mpsc::Sender<serde_json::Value>,
    session_id: Option<&str>,
) -> serde_json::Value {
    match name {
        "live.run_task" => {
            let goal = args
                .get("goal")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_owned();
            if goal.is_empty() {
                return serde_json::json!({ "error": "goal is required" });
            }
            let rec = registry.create(&goal);
            let task_id = rec.task_id.clone();
            let cancel = CancellationToken::new();
            cancels.lock().await.insert(task_id.clone(), cancel.clone());
            let _ = registry.set_status(&task_id, LiveTaskStatus::Running, "Running…");
            let _ = ui_tx
                .send(serde_json::json!({
                    "type": "task_status",
                    "task_id": task_id,
                    "goal": goal,
                    "status": "running",
                    "summary": "Läuft im Hintergrund…",
                }))
                .await;

            // Spawn real PrimeCortex agent turn asynchronously so voice never blocks!
            let state_bg = Arc::clone(state);
            let reg_bg = registry.clone();
            let cancels_bg = Arc::clone(cancels);
            let sender_bg = live_sender.clone();
            let ui_bg = ui_tx.clone();
            let tid_bg = task_id.clone();
            let goal_bg = goal.clone();
            let sid_bg = session_id.map(ToOwned::to_owned);

            tokio::spawn(async move {
                let (sid, mut history, persist) = match sid_bg
                    .as_deref()
                    .and_then(|raw| SessionId::parse_str(raw).ok())
                    .and_then(|id| state_bg.store.load(id).ok())
                {
                    Some((s, h)) => (s.id, h, true),
                    None => (SessionId::new_v4(), Vec::<Message>::new(), false),
                };
                // Drain the turn's events: a full channel would block the
                // turn, and approvals must reach the user in the call.
                let (sink_tx, mut sink_rx) = tokio::sync::mpsc::channel::<TurnUiEvent>(64);
                let ui_approvals = ui_bg.clone();
                let task_for_approval = tid_bg.clone();
                tokio::spawn(async move {
                    while let Some(ev) = sink_rx.recv().await {
                        if let TurnUiEvent::ApprovalRequested {
                            approval_id,
                            tool,
                            arguments,
                        } = ev
                        {
                            let _ = ui_approvals
                                .send(serde_json::json!({
                                    "type": "approval",
                                    "task_id": task_for_approval,
                                    "session_id": sid.to_string(),
                                    "approval_id": approval_id,
                                    "tool": tool,
                                    "arguments": arguments,
                                }))
                                .await;
                        }
                    }
                });
                let turn_fut = state_bg.runner.run_turn(
                    sid,
                    &mut history,
                    goal_bg.clone(),
                    sink_tx,
                    Arc::clone(&state_bg.approvals),
                    &state_bg.cwd,
                    persist,
                );
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    res = turn_fut => Some(res),
                };
                cancels_bg.lock().await.remove(&tid_bg);

                let (final_status, summary) = match result {
                    None => (
                        LiveTaskStatus::Cancelled,
                        "Aufgabe wurde abgebrochen.".to_owned(),
                    ),
                    Some(Ok(out)) if out.cancelled => (
                        LiveTaskStatus::Cancelled,
                        "Aufgabe wurde abgebrochen.".to_owned(),
                    ),
                    Some(Ok(out)) => {
                        let txt = out.text.trim();
                        let short: String = if txt.is_empty() {
                            "Fertig (ohne Textausgabe).".to_owned()
                        } else {
                            txt.chars().take(1200).collect()
                        };
                        (LiveTaskStatus::Completed, short)
                    }
                    Some(Err(e)) => (LiveTaskStatus::Failed, format!("Fehler: {e}")),
                };
                let _ = reg_bg.set_status(&tid_bg, final_status.clone(), &summary);
                let status_str = match final_status {
                    LiveTaskStatus::Completed => "completed",
                    LiveTaskStatus::Failed => "failed",
                    LiveTaskStatus::Cancelled => "cancelled",
                    LiveTaskStatus::Running => "running",
                    LiveTaskStatus::Queued => "queued",
                };
                let _ = ui_bg
                    .send(serde_json::json!({
                        "type": "task_status",
                        "task_id": tid_bg,
                        "goal": goal_bg,
                        "status": status_str,
                        "summary": summary,
                    }))
                    .await;
                let update_msg = format!(
                    "[Async Agent-Lane Update — task {tid_bg} ({status_str}) for goal {:?}]: {summary}\n\
                     Summarize this result naturally and briefly for the user in the ongoing voice call.",
                    goal_bg
                );
                let _ = sender_bg.send(LiveCommand::Note(update_msg)).await;
            });

            serde_json::json!({
                "task_id": task_id,
                "status": "running",
                "message": "Background PrimeCortex agent task started; you can keep talking and will receive an automatic update when finished."
            })
        }
        "live.task_status" => {
            let tid = args
                .get("task_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            match registry.get(tid) {
                Some(rec) => serde_json::to_value(rec).unwrap_or_default(),
                None => serde_json::json!({ "error": format!("unknown task_id {tid:?}") }),
            }
        }
        "live.task_update" => {
            let tid = args
                .get("task_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let instruction = args
                .get("instruction")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);
            let cancel_flag = args
                .get("cancel")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if cancel_flag && let Some(tok) = cancels.lock().await.get(tid) {
                tok.cancel();
            }
            match registry.update(tid, instruction, cancel_flag) {
                Some(rec) => serde_json::to_value(rec).unwrap_or_default(),
                None => serde_json::json!({ "error": format!("unknown task_id {tid:?}") }),
            }
        }
        other => serde_json::json!({ "error": format!("unknown live bridge tool {other:?}") }),
    }
}

pub(super) fn resolve_vertex_live_backend(
    state: &WebState,
    project_override: Option<&str>,
    location_override: Option<&str>,
) -> std::result::Result<GeminiLiveBackend, String> {
    let mut saved_cred: Option<String> = None;
    let mut saved_region: Option<String> = None;
    if let Some(ref dir) = state.data_dir {
        let pfile = dir.join("providers.json");
        if let Ok(raw) = std::fs::read_to_string(&pfile)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(entry) = v
                .pointer("/providers/google-vertex")
                .or_else(|| v.pointer("/providers/vertex"))
        {
            saved_cred = entry
                .get("api_key")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            saved_region = entry
                .get("region")
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    }

    let (auth, inferred_proj) = if let Some(ref raw) = saved_cred {
        if raw.starts_with('{') {
            VertexAuth::from_json_str(raw).map_err(|e| e.to_string())?
        } else if std::path::Path::new(raw).is_file() {
            VertexAuth::from_file(raw).map_err(|e| e.to_string())?
        } else {
            (
                VertexAuth::StaticBearer(
                    raw.strip_prefix("Bearer ").unwrap_or(raw).trim().to_owned(),
                ),
                None,
            )
        }
    } else if let Ok(pair) = VertexAuth::from_adc() {
        pair
    } else if let Ok(tok) = std::env::var("GOOGLE_VERTEX_API_KEY")
        && !tok.trim().is_empty()
    {
        (VertexAuth::StaticBearer(tok.trim().to_owned()), None)
    } else {
        return Err(
            "Vertex AI credentials not configured (set GOOGLE_APPLICATION_CREDENTIALS or configure Google Vertex AI in Providers)"
                .to_owned(),
        );
    };

    let project_id = project_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var("GOOGLE_CLOUD_PROJECT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            std::env::var("VERTEX_PROJECT_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or(inferred_proj)
        .ok_or_else(|| {
            "Vertex project_id missing (set GOOGLE_CLOUD_PROJECT or include project_id in SA JSON)"
                .to_owned()
        })?;

    let location = location_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or(saved_region)
        .or_else(|| {
            std::env::var("GOOGLE_CLOUD_LOCATION")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "eu".to_owned());

    Ok(GeminiLiveBackend::VertexAi {
        project_id,
        location,
        auth,
    })
}

pub(super) fn resolve_gemini_api_live_backend(
    state: &WebState,
) -> std::result::Result<GeminiLiveBackend, String> {
    if let Some(ref dir) = state.data_dir {
        let pfile = dir.join("providers.json");
        if let Ok(raw) = std::fs::read_to_string(&pfile)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(key) = v
                .pointer("/providers/google/api_key")
                .or_else(|| v.pointer("/providers/gemini/api_key"))
                .and_then(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            return Ok(GeminiLiveBackend::GeminiApi {
                api_key: key.to_owned(),
            });
        }
    }
    for var in [
        "GEMINI_API_KEY",
        "GOOGLE_GENERATIVE_AI_API_KEY",
        "PRIMECORTEX_GEMINI_API_KEY",
    ] {
        if let Ok(val) = std::env::var(var)
            && !val.trim().is_empty()
        {
            return Ok(GeminiLiveBackend::GeminiApi {
                api_key: val.trim().to_owned(),
            });
        }
    }
    Err(
        "Gemini API key missing (set GEMINI_API_KEY or configure Google Gemini in Providers)"
            .to_owned(),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::web::{ApprovalHub, TurnRunner, WebState, router};
    use primecortex_core::{SessionStore, TurnOutcome};
    use primecortex_provider::Usage;
    use std::pin::Pin;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    pub(in crate::web) struct DummyRunner;
    impl TurnRunner for DummyRunner {
        fn run_turn<'a>(
            &'a self,
            _session_id: SessionId,
            _history: &'a mut Vec<Message>,
            text: String,
            _events: tokio::sync::mpsc::Sender<TurnUiEvent>,
            _approvals: Arc<ApprovalHub>,
            _cwd: &'a str,
            _persist: bool,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<TurnOutcome, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                Ok(TurnOutcome {
                    text: format!("done: {text}"),
                    tools_run: vec![],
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
                    runaway: primecortex_core::RunawayTelemetry::default(),
                    ..Default::default()
                })
            })
        }
    }

    #[tokio::test]
    async fn live_ws_enforces_token_ticket_and_same_origin() {
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let state = Arc::new(WebState::new(
            store,
            Arc::new(DummyRunner),
            "fake",
            "fake",
            Some("secret-tok".into()),
            ".",
        ));
        let app = router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        // 1. Unauthenticated ticket request -> 401
        let unauth = client
            .post(format!("http://{addr}/api/live/ticket"))
            .send()
            .await
            .expect("send");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Authenticated ticket issuance -> 200 with single-use ticket
        let issued: serde_json::Value = client
            .post(format!("http://{addr}/api/live/ticket"))
            .bearer_auth("secret-tok")
            .send()
            .await
            .expect("send")
            .json()
            .await
            .expect("json");
        let ticket = issued["ticket"].as_str().expect("ticket");

        // 3. Cross-origin WS upgrade with valid ticket -> 403 Forbidden (CSWSH blocked)
        let cross = client
            .get(format!("http://{addr}/api/live/ws?ticket={ticket}"))
            .header("Origin", "https://evil.example")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .send()
            .await
            .expect("send");
        assert_eq!(cross.status(), StatusCode::FORBIDDEN);

        // 4. Ticket was consumed (single-use) -> second attempt returns 401 Unauthorized
        let replay = client
            .get(format!("http://{addr}/api/live/ws?ticket={ticket}"))
            .send()
            .await
            .expect("send");
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);

        // 5. /api/live/config returns models & voices behind auth
        let cfg: serde_json::Value = client
            .get(format!("http://{addr}/api/live/config"))
            .bearer_auth("secret-tok")
            .send()
            .await
            .expect("send")
            .json()
            .await
            .expect("json");
        assert!(
            cfg["vertex_models"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        );
        assert!(cfg["voices"].as_array().is_some_and(|a| !a.is_empty()));

        srv.abort();
    }

    /// WEB-2: the loopback `ws_url_override` guard must parse the
    /// authority, not prefix-match: userinfo smuggling
    /// (`ws://127.0.0.1:9@evil.example/`) must be refused.
    #[test]
    fn loopback_ws_override_rejects_userinfo_smuggling() {
        for bad in [
            "ws://127.0.0.1:9000@evil.example/x",
            "ws://localhost:9000@evil.example/x",
            "ws://127.0.0.1.evil.example/x",
            "wss://127.0.0.1:9000/x",
            "ws://evil.example:9000/x",
            "ws://[::1]@evil.example/x",
        ] {
            assert_eq!(safe_loopback_ws_override(bad), None, "{bad}");
        }
        for good in [
            "ws://127.0.0.1:9000/x",
            "ws://localhost:9000/x",
            "ws://[::1]:9000/x",
        ] {
            assert_eq!(
                safe_loopback_ws_override(good),
                Some(good.to_owned()),
                "{good}"
            );
        }
    }

    /// Runner that floods its event channel, then needs an approval.
    struct GatedRunner;
    impl TurnRunner for GatedRunner {
        fn run_turn<'a>(
            &'a self,
            session_id: SessionId,
            _history: &'a mut Vec<Message>,
            _text: String,
            events: tokio::sync::mpsc::Sender<TurnUiEvent>,
            approvals: Arc<ApprovalHub>,
            _cwd: &'a str,
            _persist: bool,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<TurnOutcome, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                use primecortex_core::AsyncApprover as _;
                for _ in 0..200 {
                    let _ = events.send(TurnUiEvent::TextDelta("x".into())).await;
                }
                let approver = crate::web::gate::HubApprover {
                    hub: approvals,
                    events,
                };
                let ok = approver
                    .approve(
                        &session_id.to_string(),
                        "shell.run",
                        &serde_json::json!({ "command": "dir" }),
                    )
                    .await;
                Ok(TurnOutcome {
                    text: format!("approved={ok}"),
                    finished_cleanly: true,
                    ..Default::default()
                })
            })
        }
    }

    /// A task started from a call used to hang forever in "ask" mode:
    /// its approval was never shown.
    #[tokio::test]
    async fn approvals_of_call_tasks_reach_the_user() {
        use tokio_tungstenite::tungstenite::Message as Ws;
        let gemini = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let gemini_addr = gemini.local_addr().expect("addr");
        tokio::spawn(async move {
            let (tcp, _) = gemini.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("ws");
            let _setup = ws.next().await;
            for frame in [
                serde_json::json!({ "setupComplete": {} }),
                serde_json::json!({ "toolCall": { "functionCalls": [
                    { "id": "c1", "name": "live.run_task", "args": { "goal": "list files" } }
                ]}}),
            ] {
                let _ = ws.send(Ws::Text(frame.to_string().into())).await;
            }
            while let Some(Ok(_)) = ws.next().await {}
        });

        let dir = std::env::temp_dir().join(format!("pc-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("providers.json"),
            r#"{"providers":{"google":{"api_key":"test"}}}"#,
        )
        .expect("providers");
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let mut state = WebState::new(store, Arc::new(GatedRunner), "fake", "fake", None, ".");
        state.data_dir = Some(dir.clone());
        let app = router(Arc::new(state));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api/live/ws"))
            .await
            .expect("connect");
        let start = serde_json::json!({
            "type": "start", "backend": "gemini_api",
            "ws_url_override": format!("ws://{gemini_addr}"),
        });
        ws.send(Ws::Text(start.to_string().into()))
            .await
            .expect("start");
        let client = reqwest::Client::new();
        let run = async {
            while let Some(Ok(msg)) = ws.next().await {
                let Ok(text) = msg.into_text() else { continue };
                let Ok(ev) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                if ev["type"] == "approval" {
                    assert_eq!(ev["tool"], "shell.run");
                    let sid = ev["session_id"].as_str().expect("session");
                    let res = client
                        .post(format!("http://{addr}/api/sessions/{sid}/approve"))
                        .json(&serde_json::json!({
                            "approval_id": ev["approval_id"], "approved": true
                        }))
                        .send()
                        .await
                        .expect("approve");
                    assert_eq!(res.status(), 200);
                }
                if ev["type"] == "task_status" && ev["status"] == "completed" {
                    return ev["summary"].as_str().unwrap_or_default().to_owned();
                }
            }
            String::new()
        };
        let summary = tokio::time::timeout(Duration::from_secs(10), run)
            .await
            .expect("task must not hang");
        assert_eq!(summary, "approved=true");
        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
