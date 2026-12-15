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
    admin::*, attachments::*, browser::*, chat::*, delegations::*, inbox::*, mcp::*, memory::*,
    openai::*, plugins::*, provider_connect::*, providers::*, remote::*, schedules::*,
    sessions::*, skills::*, teams::*, terminal::*, vault::*, workspace::*,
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
