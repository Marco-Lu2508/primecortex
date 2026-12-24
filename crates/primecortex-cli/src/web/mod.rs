//! `primecortex web` — the real HTTP surface served by the same
//! binary: a small honest web UI plus an OpenAI-compatible API
//! (`/v1/chat/completions`, `/v1/models`) so Open WebUI / LibreChat /
//! LobeChat can talk to PrimeCortex.
//!
//! Security posture (stated, not hidden):
//! - The server binds loopback (`127.0.0.1`) by default; `--host`
//!   can widen it. **Non-loopback binds refuse to start** (exit 2)
//!   unless an auth method is configured (`PRIMECORTEX_WEB_TOKEN`,
//!   password users, or OIDC) or the operator passes the explicit
//!   `--insecure-no-auth` override (loud warning).
//! - When any auth method is configured, every `/api/*` and
//!   `/v1/*` request must carry it (Bearer/X-PrimeCortex-Token,
//!   session cookie, trusted-proxy identity, or a single-use
//!   scoped WebSocket ticket). A paired-device credential is NOT
//!   a general credential: it passes only on the remote
//!   stream/steer/device-list surfaces (WEB-1). The
//!   global token is never accepted as a `?token=` query value.
//! - A `Host` allowlist (loopback names, the bind address,
//!   `PRIMECORTEX_WEB_ALLOWED_HOSTS`) and same-origin enforcement on
//!   mutations run in front of every route; security headers (CSP,
//!   `nosniff`, `no-referrer`, frame denial) are set on all
//!   responses. Privileged changes (enabling `full_auto`, provider
//!   `base_url`, MCP stdio commands) require a fresh step-up
//!   re-authentication within 5 minutes and are written to the
//!   audit log (`<data_dir>/web-audit.jsonl`).
//! - `/health` stays open (probe) and the static HTML shell is
//!   served ungated so the browser can load — the API behind it is
//!   what is gated. Without any auth method the API is open to
//!   whoever can reach the bind address: loopback-only is the
//!   containment, and the startup banner says so.
//! - There is **no HTTPS in this binary**. Put a reverse proxy with
//!   TLS in front for anything beyond loopback.
//!
//! Turn execution is delegated to a [`TurnRunner`] seam: the CLI
//! wires the real provider/tool registry; tests wire the fake
//! provider. Approvals for gated tools arrive over the SSE event
//! `approval_requested` and are answered via
//! `POST /api/sessions/:id/approve` (the browser buttons).

mod app_gate;
pub mod auth;
mod computer_use;
mod computer_use_policy;
mod contacts_api;
mod control_plane;
mod control_plane_ui;
mod dlq_api;
pub mod gate;
pub mod learning;
pub mod live;
mod live_backend;
mod loops_api;
pub mod media_api;
mod metrics;
pub mod proactive_api;
mod proactive_events;
pub mod ratelimit;
pub mod router;
pub mod routes;
pub mod security;
pub mod settings_api;
pub mod shell_settings;
mod skydive;
mod skydive_tool;
pub mod state;
pub mod titles;
pub mod totp;
pub mod turn;
mod v2_api;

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
    RoutineStore, RoutineTrigger, TeamStore, probe_catalog, run_team, verify_webhook_hmac_at,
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

/// Embedded frontend shell (T6 split; markup partials under
/// `web/ui/html/`, assembled at compile time in order; CSS/JS modules
/// live beside them under `ui/` and are served by the
/// `routes::assets` handler).
pub(crate) const INDEX_HTML: &str = concat!(
    include_str!("ui/html/head.html"),
    include_str!("ui/html/sidebar.html"),
    include_str!("ui/html/topbar-chat.html"),
    include_str!("ui/html/view-files-general.html"),
    include_str!("ui/html/view-providers-mcp.html"),
    include_str!("ui/html/view-workspace.html"),
    include_str!("ui/html/view-settings-tail.html"),
    include_str!("ui/html/drawers.html"),
    include_str!("ui/html/inspector.html"),
);

/// Crisp SVG browser favicon served at `/favicon.svg` and `/favicon.ico`.
pub(crate) const FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><rect width="64" height="64" rx="16" fill="#0f0f11"/><rect x="3" y="3" width="58" height="58" rx="13" fill="none" stroke="#2a2a32" stroke-width="2"/><path d="M32 13L49 23v18L32 51 15 41V23l17-10z" fill="none" stroke="#f2f2f5" stroke-width="3.6" stroke-linejoin="round"/><path d="M25 27l6 5-6 5M34 37h7" fill="none" stroke="#f2f2f5" stroke-width="3.6" stroke-linecap="round" stroke-linejoin="round"/></svg>"##;

/// The desktop-control app gate (one per server).
pub use app_gate::Gate;
pub use gate::{ApprovalHub, ApprovalMode, web_token_from_env};
pub use router::{router, serve};
pub use routes::delegations::{Mention, parse_mentions};
pub use security::{ARTIFACT_CSP, global_csp, web_default_bind, web_validate_bind};
pub use settings_api::AppSettings;
pub(crate) use shell_settings::*;
pub use state::{
    LiveTurnStream, PendingPairingCode, RemoteDevice, RemoteHub, SteerMessage,
    WEB_DELEGATION_DEPTH_ENV, WebAttachmentInput, WebState, delegation_depth_from_env,
    web_turn_idle_secs, web_turn_timeout_secs,
};
pub use titles::derive_smart_title;
pub use turn::{
    AgentTurnRunner, TurnRunner, TurnStop, TurnUiEvent, TurnWatchdogError, run_turn_watched,
    turn_event_is_activity, turn_timeout,
};

pub(crate) use gate::{
    HubApprover, PeerAddr, constant_time_eq, current_user_id, ephemeral_approvals,
    step_up_required, step_up_satisfied, token_gate, token_matches, validate_ws_origin,
};
pub(crate) use routes::err_json;
pub(crate) use routes::providers::load_discovered_models;
pub(crate) use state::TURN_TIMEOUT_SECS;
pub(crate) use titles::{WebPersistSink, spawn_ai_session_title, truncate_title};
#[cfg(test)]
pub(crate) use turn::collect_text;

#[cfg(test)]
mod tests;
