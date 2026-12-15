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
pub mod gate;
pub mod live;
pub mod media_api;
pub mod proactive_api;
pub mod routes;
pub mod settings_api;
pub mod state;
pub mod titles;
pub mod turn;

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
pub(crate) const INDEX_HTML: &str = include_str!("index.html");

/// Crisp SVG browser favicon served at `/favicon.svg` and `/favicon.ico`.
pub(crate) const FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#0f0f11"/><rect x="3" y="3" width="58" height="58" rx="13" fill="none" stroke="#2a2a32" stroke-width="2"/><path d="M32 13L49 23v18L32 51 15 41V23l17-10z" fill="none" stroke="#f2f2f5" stroke-width="3.6" stroke-linejoin="round"/><path d="M25 27l6 5-6 5M34 37h7" fill="none" stroke="#f2f2f5" stroke-width="3.6" stroke-linecap="round" stroke-linejoin="round"/></svg>"##;

pub use gate::{ApprovalHub, ApprovalMode, web_token_from_env};
pub use state::{
    LiveTurnStream, RemoteDevice, RemoteHub, SteerMessage, WebAttachmentInput, WebState,
    WEB_DELEGATION_DEPTH_ENV, delegation_depth_from_env,
};
pub use routes::delegations::{Mention, parse_mentions};
pub use titles::derive_smart_title;
pub use turn::{AgentTurnRunner, TurnRunner, TurnUiEvent, turn_timeout};

#[cfg(test)]
pub(crate) use turn::collect_text;
pub(crate) use gate::{HubApprover, constant_time_eq, token_gate, token_matches, validate_ws_origin};
pub(crate) use routes::{err_json, parse_id, sse_frame, store_err, web_data_dir};
pub(crate) use routes::providers::load_discovered_models;
use routes::{
    admin::*, attachments::*, chat::*, delegations::*, inbox::*, mcp::*, openai::*,
    provider_connect::*, providers::*, remote::*, sessions::*, teams::*, vault::*,
};
pub(crate) use state::TURN_TIMEOUT_SECS;
pub(crate) use titles::{WebPersistSink, spawn_ai_session_title, truncate_title};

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
