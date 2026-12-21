//! Native Nextcloud Talk Gateway + Hot-Reloadable Multi-User Router + Call-Audio-Bridge (Pure Rust).
//!
//! Supports two transport modes over Nextcloud Talk OCS Spreed API (`v1`/`v4`):
//! 1. **Long-Polling** (`GET /ocs/v2.php/apps/spreed/api/v1/chat/{token}?lookIntoFuture=1`)
//! 2. **Webhook Bot Mode** (`POST /nextcloud-talk/webhook`) with constant-time HMAC-SHA256
//!    verification (`X-Nextcloud-Talk-Random` + raw body signed with `bot_secret`).
//!
//! Additional capabilities:
//! - `${ENV_VAR}` credential expansion (no plaintext secrets required in config files)
//! - Explicit room & user allowlists
//! - Voice messages (Audio -> `transcribe_cloud_stt` -> Agent -> optional `synthesize_cloud_tts`)
//!   and file attachment context extraction
//! - Automatic user-status reset (`online`) against Nextcloud's stuck "In a call" status bug
//! - **Solo Direct Mode** (local [`GatewayDriver`]) & **Team Multi-User Weiche**
//!   ([`MultiUserRouter`]: hot-reloaded JSON routing table mapping `nextcloud_uid` ->
//!   personal PrimeCortex container HTTP URL + `${TOKEN_ENV}`)
//! - **Call-Audio-Bridge Trait** ([`TalkCallAudioBridge`] + [`GeminiLiveCallBridge`]) so any
//!   WebRTC/Signaling bridge can stream PCM16 audio directly into Block 1's `gemini_live` engine.

use super::{
    Allowlist, CALL_BRIDGE_TICKET_TTL_SECS, GatewayDriver, GatewayLimits, chunk_text,
    constant_time_eq_str, verify_hmac_sha256_hex,
};
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::ws::{Message as WsMsg, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use primecortex_provider::expand_env_templates_lossy;
use primecortex_provider::gemini_live::{GeminiLiveConfig, GeminiLiveSession, LiveServerEvent};
use primecortex_tools::builtins::media_suite::{
    media_b64_decode, media_b64_encode, synthesize_cloud_tts, transcribe_cloud_stt,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

/// Nextcloud Talk single-message chunk safety limit (Talk supports 32k; keep chunks readable).
pub const TALK_MAX_CHARS: usize = 4000;

/// Configuration for the native Nextcloud Talk gateway (all credential fields support `${ENV_VAR}`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NextcloudTalkConfig {
    /// Nextcloud base URL, e.g. `"https://cloud.example.com"`.
    pub base_url: String,
    /// OCS Spreed API version (`"v1"` or `"v4"`, default `"v1"` for chat endpoints).
    #[serde(default = "default_ocs_version")]
    pub ocs_api_version: String,
    /// Basic-Auth username (supports `${ENV_VAR}`).
    #[serde(default)]
    pub username: String,
    /// Basic-Auth app password (supports `${ENV_VAR}`).
    #[serde(default)]
    pub app_password: String,
    /// Webhook Bot HMAC secret (supports `${ENV_VAR}`).
    #[serde(default)]
    pub bot_secret: String,
    /// Bot's own Nextcloud user ID so self-messages are ignored.
    #[serde(default)]
    pub bot_user_id: String,
    /// Allowed room tokens (empty = fail-closed in production unless `"*"` is explicitly set).
    #[serde(default)]
    pub allowed_rooms: Vec<String>,
    /// Allowed Nextcloud user IDs (empty = all users in allowed rooms).
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Optional path to hot-reloadable Multi-User routing table JSON (`nextcloud_uid` -> target URL).
    #[serde(default)]
    pub routing_table_path: Option<PathBuf>,
    /// Automatically synthesize TTS audio reply when the incoming message was a voice note.
    #[serde(default)]
    pub enable_tts_replies: bool,
    /// Periodically reset user status to `online` to prevent stuck "In a call" status.
    #[serde(default = "default_true")]
    pub auto_reset_call_status: bool,
}

fn default_ocs_version() -> String {
    "v1".to_owned()
}

fn default_true() -> bool {
    true
}

impl NextcloudTalkConfig {
    /// Expand `${ENV_VAR}` placeholders on credentials at runtime.
    #[must_use]
    pub fn resolved_username(&self) -> String {
        expand_env_templates_lossy(&self.username)
    }

    #[must_use]
    pub fn resolved_app_password(&self) -> String {
        expand_env_templates_lossy(&self.app_password)
    }

    #[must_use]
    pub fn resolved_bot_secret(&self) -> String {
        expand_env_templates_lossy(&self.bot_secret)
    }

    #[must_use]
    pub fn normalized_base_url(&self) -> String {
        self.base_url.trim().trim_end_matches('/').to_owned()
    }
}

/// One user routing target in the Team Multi-User Weiche table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MultiUserTarget {
    /// Base HTTP URL of the user's personal PrimeCortex container (e.g. `"http://192.0.2.50:8765"`).
    pub target_url: String,
    /// Environment variable name OR `${ENV_VAR}` template holding that container's bearer token.
    #[serde(default)]
    pub token_env: Option<String>,
    /// Optional explicit session ID to reuse per room/user.
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Persisted JSON routing table (`nextcloud_uid` -> [`MultiUserTarget`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MultiUserRoutingTable {
    #[serde(default)]
    pub routes: HashMap<String, MultiUserTarget>,
}

/// Hot-reloading Multi-User Router: reloads the JSON file automatically whenever `mtime` changes.
#[derive(Clone)]
pub struct MultiUserRouter {
    path: Option<PathBuf>,
    cache: Arc<Mutex<(Option<SystemTime>, MultiUserRoutingTable)>>,
    http: reqwest::Client,
}

impl MultiUserRouter {
    #[must_use]
    pub fn new(path: Option<PathBuf>, http: reqwest::Client) -> Self {
        let initial = path
            .as_deref()
            .and_then(|p| Self::load_from_disk(p).ok())
            .unwrap_or_default();
        let mtime = path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
        Self {
            path,
            cache: Arc::new(Mutex::new((mtime, initial))),
            http,
        }
    }

    fn load_from_disk(path: &Path) -> std::result::Result<MultiUserRoutingTable, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| format!("read routing table: {e}"))?;
        serde_json::from_str(&raw).map_err(|e| format!("parse routing table: {e}"))
    }

    /// Look up `nextcloud_uid`, transparently hot-reloading the JSON file if its mtime changed.
    #[must_use]
    pub fn resolve(&self, nextcloud_uid: &str) -> Option<MultiUserTarget> {
        let path = self.path.as_deref()?;
        let cur_mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cur_mtime != g.0
            && let Ok(fresh) = Self::load_from_disk(path)
        {
            g.0 = cur_mtime;
            g.1 = fresh;
        }
        g.1.routes.get(nextcloud_uid).cloned()
    }

    /// Forward a user prompt to their personal PrimeCortex container over HTTP.
    pub async fn forward_turn(
        &self,
        target: &MultiUserTarget,
        room_token: &str,
        nextcloud_uid: &str,
        prompt: &str,
    ) -> std::result::Result<String, String> {
        let base = target.target_url.trim().trim_end_matches('/');
        let sid = target
            .session_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("talk-{room_token}-{nextcloud_uid}"));
        let url = format!("{base}/api/sessions/{sid}/chat");
        let token = target
            .token_env
            .as_deref()
            .map(|raw| {
                let t = raw.trim();
                if t.contains("${") {
                    expand_env_templates_lossy(t)
                } else {
                    std::env::var(t).unwrap_or_default()
                }
            })
            .unwrap_or_default();

        let mut req = self.http.post(&url).json(&json!({
            "prompt": prompt,
            "source": "nextcloud_talk",
            "room_token": room_token,
            "user_id": nextcloud_uid,
        }));
        if !token.trim().is_empty() {
            req = req.bearer_auth(token.trim());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("multi-user forward to {base}: {e}"))?;
        let status = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "multi-user target HTTP {}: {}",
                status.as_u16(),
                txt.chars().take(300).collect::<String>()
            ));
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt)
            && let Some(reply) = v
                .get("reply")
                .or_else(|| v.get("text"))
                .or_else(|| v.get("message"))
                .and_then(|x| x.as_str())
        {
            return Ok(reply.to_owned());
        }
        // Fallback: parse SSE `data:` chunks if target returned a streaming SSE response.
        let mut sse_out = String::new();
        for line in txt.lines() {
            if let Some(rest) = line.strip_prefix("data:")
                && let Ok(ev) = serde_json::from_str::<serde_json::Value>(rest.trim())
                && let Some(delta) = ev
                    .get("text")
                    .or_else(|| ev.get("delta"))
                    .and_then(|x| x.as_str())
            {
                sse_out.push_str(delta);
            }
        }
        if !sse_out.is_empty() {
            return Ok(sse_out);
        }
        Ok(txt)
    }
}

/// Incoming Nextcloud Talk message (normalized from both OCS Long-Polling and Webhook Bot JSON).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TalkMessage {
    pub id: i64,
    pub room_token: String,
    pub actor_id: String,
    pub actor_display_name: String,
    pub message: String,
    #[serde(default)]
    pub attachment_path: Option<String>,
    #[serde(default)]
    pub attachment_mime: Option<String>,
}

/// Verify Nextcloud Talk Bot HMAC-SHA256 webhook signature:
/// `HMAC_SHA256(bot_secret, X-Nextcloud-Talk-Random || raw_body) == X-Nextcloud-Talk-Signature`.
#[must_use]
pub fn verify_talk_webhook_signature(
    secret: &str,
    random_header: &str,
    body: &[u8],
    signature_hex: &str,
) -> bool {
    if secret.is_empty() || random_header.is_empty() || signature_hex.is_empty() {
        return false;
    }
    let mut payload = Vec::with_capacity(random_header.len() + body.len());
    payload.extend_from_slice(random_header.as_bytes());
    payload.extend_from_slice(body);
    verify_hmac_sha256_hex(secret, &payload, signature_hex.trim())
}

/// Call-Audio-Bridge Trait: decouples Nextcloud Talk WebRTC/Signaling clients from the
/// underlying real-time voice engine (Block 1 `gemini_live.rs`).
#[async_trait]
pub trait TalkCallAudioBridge: Send + Sync {
    /// Start or attach a real-time audio call session for `room_token`.
    async fn start_call(&self, room_token: &str) -> std::result::Result<(), String>;
    /// Feed raw PCM16 mono 16 kHz audio frame from the Nextcloud Talk call participant.
    async fn push_pcm16_in(
        &self,
        room_token: &str,
        pcm16_16khz: &[u8],
    ) -> std::result::Result<(), String>;
    /// Pull the next synthesized PCM16 mono 24 kHz audio frame for playback in the Talk call.
    async fn poll_pcm16_out(
        &self,
        room_token: &str,
    ) -> std::result::Result<Option<Vec<u8>>, String>;
    /// Tear down the call audio bridge for `room_token`.
    async fn stop_call(&self, room_token: &str) -> std::result::Result<(), String>;
}

/// Factory producing a [`GeminiLiveConfig`] for a given Nextcloud Talk room token.
pub type LiveConfigFactory =
    Box<dyn Fn(&str) -> std::result::Result<GeminiLiveConfig, String> + Send + Sync>;

/// Production [`TalkCallAudioBridge`] backed by Block 1's [`GeminiLiveSession`].
pub struct GeminiLiveCallBridge {
    config_factory: LiveConfigFactory,
    sessions: tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<GeminiLiveSession>>>>,
}

impl GeminiLiveCallBridge {
    #[must_use]
    pub fn new(
        config_factory: impl Fn(&str) -> std::result::Result<GeminiLiveConfig, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self {
            config_factory: Box::new(config_factory),
            sessions: tokio::sync::Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl TalkCallAudioBridge for GeminiLiveCallBridge {
    async fn start_call(&self, room_token: &str) -> std::result::Result<(), String> {
        let cfg = (self.config_factory)(room_token)?;
        let session = GeminiLiveSession::connect(cfg)
            .await
            .map_err(|e| format!("gemini live connect: {e}"))?;
        let mut g = self.sessions.lock().await;
        g.insert(
            room_token.to_owned(),
            Arc::new(tokio::sync::Mutex::new(session)),
        );
        Ok(())
    }

    async fn push_pcm16_in(
        &self,
        room_token: &str,
        pcm16_16khz: &[u8],
    ) -> std::result::Result<(), String> {
        let sess = {
            let g = self.sessions.lock().await;
            g.get(room_token).cloned()
        }
        .ok_or_else(|| format!("no active live call for room {room_token}"))?;
        let c = sess.lock().await;
        c.sender
            .send_audio_pcm16(&media_b64_encode(pcm16_16khz))
            .await
            .map_err(|e| format!("gemini live send audio: {e}"))
    }

    async fn poll_pcm16_out(
        &self,
        room_token: &str,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        let sess = {
            let g = self.sessions.lock().await;
            g.get(room_token).cloned()
        }
        .ok_or_else(|| format!("no active live call for room {room_token}"))?;
        let mut c = sess.lock().await;
        match tokio::time::timeout(Duration::from_millis(25), c.events.recv()).await {
            Ok(Some(Ok(LiveServerEvent::AudioChunk { data_base64, .. }))) => {
                let bytes = media_b64_decode(&data_base64)
                    .map_err(|e| format!("gemini live audio b64: {e}"))?;
                Ok(Some(bytes))
            }
            Ok(Some(Ok(_))) | Ok(None) | Err(_) => Ok(None),
            Ok(Some(Err(e))) => Err(format!("gemini live recv: {e}")),
        }
    }

    async fn stop_call(&self, room_token: &str) -> std::result::Result<(), String> {
        let mut g = self.sessions.lock().await;
        let _ = g.remove(room_token);
        Ok(())
    }
}

fn build_allowlist(items: &[String]) -> Allowlist {
    if items.iter().any(|s| s.trim() == "*") {
        Allowlist::Wildcard
    } else {
        Allowlist::Exact(
            items
                .iter()
                .map(|s| s.trim().to_owned())
                .collect::<HashSet<_>>(),
        )
    }
}

/// Shared runtime state for Nextcloud Talk gateway (polling + webhook + call-audio-bridge).
#[derive(Clone)]
pub struct NextcloudTalkState {
    pub config: NextcloudTalkConfig,
    pub room_allowlist: Allowlist,
    pub user_allowlist: Option<Allowlist>,
    pub http: reqwest::Client,
    pub driver: Arc<dyn GatewayDriver>,
    pub router: MultiUserRouter,
    pub call_bridge: Option<Arc<dyn TalkCallAudioBridge>>,
    /// Per-sender rate + global concurrency limits.
    pub limits: GatewayLimits,
    /// Single-use call-bridge tickets: ticket -> (room_token, expiry).
    /// Issued by `POST /nextcloud-talk/call-bridge/ticket` and consumed
    /// exactly once by the WS upgrade.
    pub call_bridge_tickets: Arc<Mutex<HashMap<String, (String, std::time::Instant)>>>,
}

impl NextcloudTalkState {
    #[must_use]
    pub fn new(
        config: NextcloudTalkConfig,
        driver: Arc<dyn GatewayDriver>,
        call_bridge: Option<Arc<dyn TalkCallAudioBridge>>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(45))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let room_allowlist = build_allowlist(&config.allowed_rooms);
        let user_allowlist = if config.allowed_users.is_empty() {
            None
        } else {
            Some(build_allowlist(&config.allowed_users))
        };
        let router = MultiUserRouter::new(config.routing_table_path.clone(), http.clone());
        Self {
            config,
            room_allowlist,
            user_allowlist,
            http,
            driver,
            router,
            call_bridge,
            limits: GatewayLimits::new(),
            call_bridge_tickets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Check both room and (optional) user allowlists.
    #[must_use]
    pub fn is_authorized(&self, room_token: &str, actor_id: &str) -> bool {
        if !self.room_allowlist.contains(room_token) {
            return false;
        }
        if let Some(ref ua) = self.user_allowlist
            && !ua.contains(actor_id)
        {
            return false;
        }
        true
    }

    /// Reset the bot's Nextcloud user status to `"online"` to clear stuck "In a call" indicators.
    pub async fn reset_stuck_call_status(&self) -> std::result::Result<(), String> {
        let url = format!(
            "{}/ocs/v2.php/apps/user_status/api/v1/user_status/status",
            self.config.normalized_base_url()
        );
        let resp = self
            .http
            .put(&url)
            .basic_auth(
                self.config.resolved_username(),
                Some(self.config.resolved_app_password()),
            )
            .header("OCS-APIRequest", "true")
            .header("Accept", "application/json")
            .json(&json!({ "statusType": "online" }))
            .send()
            .await
            .map_err(|e| format!("reset user status: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("reset user status HTTP {}", resp.status().as_u16()));
        }
        Ok(())
    }

    /// Poll a Nextcloud Talk room once via OCS Spreed API (`lookIntoFuture=1`).
    pub async fn poll_room_once(
        &self,
        room_token: &str,
        last_known_id: i64,
        timeout_secs: u64,
    ) -> std::result::Result<(Vec<TalkMessage>, i64), String> {
        let ver = if self.config.ocs_api_version.trim().is_empty() {
            "v1"
        } else {
            self.config.ocs_api_version.trim()
        };
        let url = format!(
            "{}/ocs/v2.php/apps/spreed/api/{ver}/chat/{room_token}?lookIntoFuture=1&limit=50&timeout={timeout_secs}&lastKnownMessageId={last_known_id}",
            self.config.normalized_base_url()
        );
        let resp = self
            .http
            .get(&url)
            .basic_auth(
                self.config.resolved_username(),
                Some(self.config.resolved_app_password()),
            )
            .header("OCS-APIRequest", "true")
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("talk poll: {e}"))?;

        if resp.status() == StatusCode::NOT_MODIFIED {
            return Ok((Vec::new(), last_known_id));
        }
        let next_last = resp
            .headers()
            .get("x-chat-last-given")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(last_known_id);
        let status = resp.status();
        let txt = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("talk poll HTTP {}: {txt}", status.as_u16()));
        }
        let v: serde_json::Value =
            serde_json::from_str(&txt).map_err(|e| format!("talk poll JSON: {e}"))?;
        let arr = v
            .pointer("/ocs/data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();

        let mut msgs = Vec::new();
        let mut max_id = next_last;
        for item in arr {
            let id = item.get("id").and_then(|x| x.as_i64()).unwrap_or(0);
            if id > max_id {
                max_id = id;
            }
            let actor_id = item
                .get("actorId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_owned();
            if !self.config.bot_user_id.is_empty() && actor_id == self.config.bot_user_id {
                continue;
            }
            let message = item
                .get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_owned();
            let attachment_path = item
                .pointer("/messageParameters/file/path")
                .and_then(|x| x.as_str())
                .map(ToOwned::to_owned);
            let attachment_mime = item
                .pointer("/messageParameters/file/mimetype")
                .and_then(|x| x.as_str())
                .map(ToOwned::to_owned);
            msgs.push(TalkMessage {
                id,
                room_token: room_token.to_owned(),
                actor_id,
                actor_display_name: item
                    .get("actorDisplayName")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned(),
                message,
                attachment_path,
                attachment_mime,
            });
        }
        Ok((msgs, max_id))
    }

    /// Post a chat reply to a Nextcloud Talk room via OCS Spreed API (chunked for long replies).
    pub async fn send_chat_message(
        &self,
        room_token: &str,
        text: &str,
    ) -> std::result::Result<(), String> {
        let ver = if self.config.ocs_api_version.trim().is_empty() {
            "v1"
        } else {
            self.config.ocs_api_version.trim()
        };
        let url = format!(
            "{}/ocs/v2.php/apps/spreed/api/{ver}/chat/{room_token}",
            self.config.normalized_base_url()
        );
        for chunk in chunk_text(text, TALK_MAX_CHARS) {
            let resp = self
                .http
                .post(&url)
                .basic_auth(
                    self.config.resolved_username(),
                    Some(self.config.resolved_app_password()),
                )
                .header("OCS-APIRequest", "true")
                .header("Accept", "application/json")
                .json(&json!({ "message": chunk }))
                .send()
                .await
                .map_err(|e| format!("talk send: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("talk send HTTP {}", resp.status().as_u16()));
            }
        }
        Ok(())
    }

    /// Process one incoming [`TalkMessage`]:
    /// - Enforces room + user allowlists
    /// - Handles `/new` or `/reset`
    /// - Transcribes voice-note attachments via Block 2 `transcribe_cloud_stt`
    /// - Routes either via Team Multi-User Weiche (`MultiUserRouter`) or Solo `GatewayDriver`
    /// - Optionally synthesizes TTS reply when `enable_tts_replies` is true
    pub async fn handle_message(
        &self,
        msg: &TalkMessage,
    ) -> std::result::Result<Option<String>, String> {
        if !self.is_authorized(&msg.room_token, &msg.actor_id) {
            return Ok(None);
        }
        let mut prompt = msg.message.trim().to_owned();
        let mut was_voice = false;

        // Voice-note / file attachment handling
        if let Some(ref path) = msg.attachment_path {
            let mime = msg
                .attachment_mime
                .as_deref()
                .unwrap_or("application/octet-stream");
            if mime.starts_with("audio/") {
                was_voice = true;
                let dav_url = format!(
                    "{}/remote.php/dav/files/{}/{}",
                    self.config.normalized_base_url(),
                    self.config.resolved_username(),
                    path.trim_start_matches('/')
                );
                if let Ok(r) = self
                    .http
                    .get(&dav_url)
                    .basic_auth(
                        self.config.resolved_username(),
                        Some(self.config.resolved_app_password()),
                    )
                    .send()
                    .await
                    && r.status().is_success()
                    && let Ok(bytes) = r.bytes().await
                    && let Ok((transcript, _, _)) =
                        transcribe_cloud_stt(&bytes, mime, None, None).await
                {
                    prompt = if prompt.is_empty() {
                        transcript
                    } else {
                        format!("{prompt}\n[Sprachnachricht]: {transcript}")
                    };
                }
            } else {
                prompt = format!("{prompt}\n[Dateianhang: {path} ({mime})]")
                    .trim()
                    .to_owned();
            }
        }

        if prompt.is_empty() {
            return Ok(None);
        }

        let channel_key = format!("talk:{}:{}", msg.room_token, msg.actor_id);
        if prompt == "/new" || prompt == "/reset" {
            self.driver.reset_session(&channel_key).await;
            let ack = "Session zurückgesetzt.".to_owned();
            self.send_chat_message(&msg.room_token, &ack).await?;
            return Ok(Some(ack));
        }

        // Team Multi-User Weiche vs. Solo Direct Mode. Per-sender
        // rate + global concurrency limit (C9): over-limit turns are
        // dropped before any agent work starts.
        let Some(_permit) = self.limits.try_admit(&msg.actor_id).await else {
            return Ok(None);
        };
        let reply = if let Some(target) = self.router.resolve(&msg.actor_id) {
            self.router
                .forward_turn(&target, &msg.room_token, &msg.actor_id, &prompt)
                .await?
        } else {
            self.driver.run_turn(&channel_key, &prompt).await?
        };

        // Optional TTS synthesis when voice message arrived and TTS replies are enabled
        let mut outbound = reply.clone();
        if was_voice
            && self.config.enable_tts_replies
            && let Ok((mime, audio_bytes, _, _)) =
                synthesize_cloud_tts(&reply, None, None, None).await
        {
            match super::nextcloud_talk_tts::upload_and_share_voice(
                self,
                &msg.room_token,
                &audio_bytes,
                &mime,
            )
            .await
            {
                Ok(_) => {
                    outbound = format!("{reply}\n_(🔊 Sprachantwort als Audio gesendet)_");
                }
                Err(e) => {
                    tracing::warn!("nextcloud talk TTS voice upload failed: {e}");
                }
            }
        }

        self.send_chat_message(&msg.room_token, &outbound).await?;
        Ok(Some(outbound))
    }
}

/// Build the Axum router serving:
/// - `POST /nextcloud-talk/webhook` (Nextcloud Talk Bot Webhook with HMAC-SHA256 verification)
/// - `POST /nextcloud-talk/call-bridge/ticket` (issue a single-use 60 s WS ticket for a room)
/// - `GET  /nextcloud-talk/call-bridge/{room_token}?ticket=…` (PCM16 Call-Audio-Bridge WebSocket -> `gemini_live`)
pub fn nextcloud_talk_router(state: NextcloudTalkState) -> Router {
    Router::new()
        .route("/nextcloud-talk/webhook", post(handle_talk_webhook))
        .route(
            "/nextcloud-talk/call-bridge/ticket",
            post(handle_call_bridge_ticket),
        )
        .route(
            "/nextcloud-talk/call-bridge/{room_token}",
            get(handle_call_bridge_ws),
        )
        .with_state(Arc::new(state))
}

/// Run the Nextcloud Talk webhook & call-audio-bridge HTTP server.
pub async fn run_nextcloud_talk_gateway(
    bind: &str,
    state: NextcloudTalkState,
) -> anyhow::Result<()> {
    if state.config.auto_reset_call_status {
        let _ = state.reset_stuck_call_status().await;
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!("primecortex nextcloud-talk listening on http://{bind}/nextcloud-talk/webhook");
    axum::serve(listener, nextcloud_talk_router(state)).await?;
    Ok(())
}

async fn handle_talk_webhook(
    State(state): State<Arc<NextcloudTalkState>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    let random = headers
        .get("x-nextcloud-talk-random")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let sig = headers
        .get("x-nextcloud-talk-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let secret = state.config.resolved_bot_secret();
    if !verify_talk_webhook_signature(&secret, random, &body, sig) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid X-Nextcloud-Talk-Signature" })),
        );
    }

    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid JSON payload" })),
        );
    };

    let room_token = payload
        .pointer("/target/id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let actor_id = payload
        .pointer("/actor/id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim_start_matches("users/")
        .to_owned();
    let actor_name = payload
        .pointer("/actor/name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let msg_text = payload
        .pointer("/object/content")
        .and_then(|v| v.as_str())
        .and_then(|raw| {
            serde_json::from_str::<serde_json::Value>(raw)
                .ok()
                .and_then(|v| {
                    v.get("message")
                        .and_then(|m| m.as_str())
                        .map(ToOwned::to_owned)
                })
                .or_else(|| Some(raw.to_owned()))
        })
        .unwrap_or_default();

    let talk_msg = TalkMessage {
        id: payload
            .pointer("/object/id")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        room_token,
        actor_id,
        actor_display_name: actor_name,
        message: msg_text,
        attachment_path: None,
        attachment_mime: None,
    };

    match state.handle_message(&talk_msg).await {
        Ok(reply) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "replied": reply.is_some() })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e })),
        ),
    }
}

/// Issue a single-use 60 s call-bridge ticket for an allowlisted room.
/// The caller authenticates with the bot HMAC headers (same signature
/// scheme as the webhook) or, when no bot secret is configured, the
/// request is refused — tickets are never issued anonymously.
async fn handle_call_bridge_ticket(
    State(state): State<Arc<NextcloudTalkState>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<serde_json::Value>) {
    let secret = state.config.resolved_bot_secret();
    let random = headers
        .get("x-nextcloud-talk-random")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let sig = headers
        .get("x-nextcloud-talk-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !verify_talk_webhook_signature(&secret, random, &body, sig) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid X-Nextcloud-Talk-Signature" })),
        );
    }
    let room_token = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| {
            v.get("room_token")
                .or_else(|| v.get("roomToken"))
                .or_else(|| v.get("room"))
                .and_then(|x| x.as_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_default();
    if room_token.is_empty() || !state.room_allowlist.contains(&room_token) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "room not allowlisted" })),
        );
    }
    let ticket = uuid::Uuid::new_v4().to_string();
    let expiry = std::time::Instant::now() + Duration::from_secs(CALL_BRIDGE_TICKET_TTL_SECS);
    {
        let mut guard = state
            .call_bridge_tickets
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let now = std::time::Instant::now();
        guard.retain(|_, (_, exp)| *exp > now);
        guard.insert(ticket.clone(), (room_token, expiry));
    }
    (
        StatusCode::OK,
        Json(json!({
            "ticket": ticket,
            "expires_in_secs": CALL_BRIDGE_TICKET_TTL_SECS,
        })),
    )
}

#[derive(Deserialize, Default)]
struct CallBridgeQuery {
    #[serde(default)]
    ticket: Option<String>,
}

/// Whether the WS upgrade's Origin is acceptable: present and its
/// host matches the Host header (same-origin), or — for non-browser
/// clients — the `x-primecortex-call-bridge: native` marker header
/// accompanies a valid ticket. Missing Origin from a browser-shaped
/// upgrade is refused when cookie auth could apply; here tickets are
/// the credential, so a *cross-origin* Origin is the refusal case.
fn call_bridge_origin_ok(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        // Non-browser client (no Origin): the single-use ticket is the
        // credential; admission is decided by ticket consumption.
        return true;
    };
    let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let origin_host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .or_else(|| origin.strip_prefix("ws://"))
        .or_else(|| origin.strip_prefix("wss://"))
        .unwrap_or(origin);
    let origin_host = origin_host.trim_end_matches('/');
    constant_time_eq_str(origin_host, host.trim())
}

/// Consume a single-use call-bridge ticket for `room_token`.
/// Returns `true` exactly once per issued, unexpired ticket.
fn consume_call_bridge_ticket(state: &NextcloudTalkState, room_token: &str, ticket: &str) -> bool {
    if ticket.trim().is_empty() {
        return false;
    }
    let mut guard = state
        .call_bridge_tickets
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    guard.retain(|_, (_, exp)| *exp > now);
    match guard.remove(ticket.trim()) {
        Some((bound_room, _)) => bound_room == room_token,
        None => false,
    }
}

async fn handle_call_bridge_ws(
    State(state): State<Arc<NextcloudTalkState>>,
    AxPath(room_token): AxPath<String>,
    Query(query): Query<CallBridgeQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    if !state.room_allowlist.contains(&room_token) {
        return (StatusCode::FORBIDDEN, "room not allowlisted").into_response();
    }
    if !call_bridge_origin_ok(&headers) {
        return (
            StatusCode::FORBIDDEN,
            "cross-origin call-bridge upgrade refused",
        )
            .into_response();
    }
    let ticket = query.ticket.as_deref().unwrap_or("");
    if !consume_call_bridge_ticket(&state, &room_token, ticket) {
        return (StatusCode::UNAUTHORIZED, "invalid call-bridge ticket").into_response();
    }
    let Some(bridge) = state.call_bridge.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "call audio bridge not configured",
        )
            .into_response();
    };
    ws.on_upgrade(move |socket| drive_call_bridge_ws(socket, bridge, room_token))
}

async fn drive_call_bridge_ws(
    mut socket: WebSocket,
    bridge: Arc<dyn TalkCallAudioBridge>,
    room_token: String,
) {
    if bridge.start_call(&room_token).await.is_err() {
        let _ = socket.send(WsMsg::Close(None)).await;
        return;
    }
    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(WsMsg::Binary(pcm))) => {
                        if bridge.push_pcm16_in(&room_token, &pcm).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(WsMsg::Close(_))) | None => break,
                    _ => {}
                }
            }
            out = bridge.poll_pcm16_out(&room_token) => {
                if let Ok(Some(pcm_out)) = out
                    && socket.send(WsMsg::Binary(pcm_out.into())).await.is_err()
                {
                    break;
                }
            }
        }
    }
    let _ = bridge.stop_call(&room_token).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post, put};
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use tokio::net::TcpListener;

    struct FakeDriver;

    #[async_trait]
    impl GatewayDriver for FakeDriver {
        async fn run_turn(&self, _channel_key: &str, prompt: &str) -> Result<String, String> {
            Ok(format!("local-echo:{prompt}"))
        }
        async fn reset_session(&self, _channel_key: &str) {}
    }

    struct FakeAudioBridge {
        frames: Mutex<Vec<Vec<u8>>>,
    }

    #[async_trait]
    impl TalkCallAudioBridge for FakeAudioBridge {
        async fn start_call(&self, _room_token: &str) -> std::result::Result<(), String> {
            Ok(())
        }
        async fn push_pcm16_in(
            &self,
            _room_token: &str,
            pcm16_16khz: &[u8],
        ) -> std::result::Result<(), String> {
            self.frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(pcm16_16khz.to_vec());
            Ok(())
        }
        async fn poll_pcm16_out(
            &self,
            _room_token: &str,
        ) -> std::result::Result<Option<Vec<u8>>, String> {
            let mut g = self.frames.lock().unwrap_or_else(|e| e.into_inner());
            Ok(if g.is_empty() {
                None
            } else {
                Some(g.remove(0))
            })
        }
        async fn stop_call(&self, _room_token: &str) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    fn sign_talk(secret: &str, random: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
        mac.update(random.as_bytes());
        mac.update(body);
        let bytes = mac.finalize().into_bytes();
        let mut hex = String::with_capacity(64);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    fn test_state(secret: &str) -> NextcloudTalkState {
        let cfg = NextcloudTalkConfig {
            base_url: "http://192.0.2.1".into(),
            ocs_api_version: "v1".into(),
            username: "bot".into(),
            app_password: "pw".into(),
            bot_secret: secret.into(),
            bot_user_id: "bot".into(),
            allowed_rooms: vec!["room1".into()],
            allowed_users: vec![],
            routing_table_path: None,
            enable_tts_replies: false,
            auto_reset_call_status: false,
        };
        NextcloudTalkState::new(cfg, Arc::new(FakeDriver), None)
    }

    #[test]
    fn call_bridge_tickets_are_single_use_room_bound_and_expiring() {
        let state = test_state("secret");
        let expiry = std::time::Instant::now() + Duration::from_secs(60);
        {
            let mut g = state
                .call_bridge_tickets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.insert("ticket-1".into(), ("room1".into(), expiry));
            g.insert(
                "ticket-old".into(),
                (
                    "room1".into(),
                    std::time::Instant::now() - Duration::from_secs(1),
                ),
            );
        }
        assert!(!consume_call_bridge_ticket(&state, "room1", ""));
        assert!(!consume_call_bridge_ticket(&state, "room1", "ticket-old"));
        assert!(!consume_call_bridge_ticket(
            &state,
            "other-room",
            "ticket-1"
        ));
        // Wrong-room consume removed it (single-use either way); a
        // fresh ticket for the right room works exactly once.
        {
            let mut g = state
                .call_bridge_tickets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.insert("ticket-2".into(), ("room1".into(), expiry));
        }
        assert!(consume_call_bridge_ticket(&state, "room1", "ticket-2"));
        assert!(!consume_call_bridge_ticket(&state, "room1", "ticket-2"));
    }

    #[test]
    fn call_bridge_origin_requires_same_host_when_present() {
        use axum::http::HeaderMap as Hm;
        let mut h = Hm::new();
        h.insert("host", "talk.example.test:8768".parse().expect("host"));
        // No Origin (native client): ticket decides.
        assert!(call_bridge_origin_ok(&h));
        h.insert(
            "origin",
            "https://talk.example.test:8768".parse().expect("origin"),
        );
        assert!(call_bridge_origin_ok(&h), "same-origin allowed");
        h.insert(
            "origin",
            "https://evil.example.test".parse().expect("origin"),
        );
        assert!(!call_bridge_origin_ok(&h), "cross-origin refused");
    }

    #[tokio::test]
    async fn call_bridge_ticket_endpoint_requires_bot_hmac() {
        let state = test_state("secret");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, nextcloud_talk_router(state)).await;
        });
        let body = r#"{"room_token":"room1"}"#;
        let client = reqwest::Client::new();
        let url = format!("http://{addr}/nextcloud-talk/call-bridge/ticket");
        let unauth = client.post(&url).body(body).send().await.expect("post");
        assert_eq!(unauth.status(), 401, "unsigned ticket request refused");
        let sig = sign_talk("secret", "rnd1", body.as_bytes());
        let ok = client
            .post(&url)
            .header("x-nextcloud-talk-random", "rnd1")
            .header("x-nextcloud-talk-signature", sig)
            .body(body)
            .send()
            .await
            .expect("signed post");
        assert_eq!(ok.status(), 200, "signed ticket request issued");
        let v: serde_json::Value = ok.json().await.expect("json");
        assert!(v["ticket"].as_str().is_some_and(|t| !t.is_empty()));
        // WS upgrade without a ticket is refused before upgrade.
        // (A real WS handshake gets our 401; a plain GET without
        // upgrade headers is rejected by axum's extractor with 400 —
        // either way no upgrade happens without a ticket.)
        let ws = client
            .get(format!("http://{addr}/nextcloud-talk/call-bridge/room1"))
            .send()
            .await
            .expect("ws get");
        assert!(
            ws.status() == 401 || ws.status() == 400,
            "ticketless call-bridge refused (got {})",
            ws.status()
        );
    }

    #[test]
    fn talk_webhook_hmac_verification() {
        let body = br#"{"type":"Create","target":{"id":"room1"}}"#;
        let sig = sign_talk("top-secret", "rnd123", body);
        assert!(verify_talk_webhook_signature(
            "top-secret",
            "rnd123",
            body,
            &sig
        ));
        assert!(!verify_talk_webhook_signature(
            "wrong", "rnd123", body, &sig
        ));
        assert!(!verify_talk_webhook_signature(
            "top-secret",
            "other",
            body,
            &sig
        ));
    }

    #[tokio::test]
    async fn ocs_polling_send_status_reset_and_multi_user_hot_reload_routing() {
        let sent_messages: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let status_reset: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
        let sent_c = Arc::clone(&sent_messages);
        let status_c = Arc::clone(&status_reset);

        // 1. Mock Nextcloud OCS server
        let nc_app = Router::new()
            .route(
                "/ocs/v2.php/apps/spreed/api/v1/chat/room1",
                get(|| async {
                    Json(json!({
                        "ocs": {
                            "data": [{
                                "id": 42,
                                "actorId": "alice",
                                "actorDisplayName": "Alice",
                                "message": "Hallo Container!"
                            }]
                        }
                    }))
                })
                .post(move |Json(body): Json<serde_json::Value>| {
                    let s = Arc::clone(&sent_c);
                    async move {
                        if let Some(m) = body.get("message").and_then(|x| x.as_str()) {
                            s.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(m.to_owned());
                        }
                        Json(json!({ "ocs": { "data": { "id": 43 } } }))
                    }
                }),
            )
            .route(
                "/ocs/v2.php/apps/user_status/api/v1/user_status/status",
                put(move || {
                    let st = Arc::clone(&status_c);
                    async move {
                        *st.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        Json(json!({ "ocs": { "data": { "status": "online" } } }))
                    }
                }),
            );
        let nc_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind nc");
        let nc_addr = nc_listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(nc_listener, nc_app).await;
        });

        // 2. Mock Alice's personal PrimeCortex container (Team Multi-User Weiche target)
        let alice_app = Router::new().route(
            "/api/sessions/{sid}/chat",
            post(|Json(body): Json<serde_json::Value>| async move {
                let p = body.get("prompt").and_then(|x| x.as_str()).unwrap_or("");
                Json(json!({ "reply": format!("alice-personal-container:{p}") }))
            }),
        );
        let alice_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind alice");
        let alice_addr = alice_listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(alice_listener, alice_app).await;
        });

        // 3. Write routing table file & test hot-reload
        let rt_path =
            std::env::temp_dir().join(format!("pc-talk-routes-{}.json", uuid::Uuid::new_v4()));
        let table = MultiUserRoutingTable {
            routes: HashMap::from([(
                "alice".to_owned(),
                MultiUserTarget {
                    target_url: format!("http://{alice_addr}"),
                    token_env: None,
                    session_id: Some("alice-talk".into()),
                },
            )]),
        };
        std::fs::write(&rt_path, serde_json::to_string(&table).expect("json")).expect("write");

        let cfg = NextcloudTalkConfig {
            base_url: format!("http://{nc_addr}"),
            ocs_api_version: "v1".into(),
            username: "bot".into(),
            app_password: "pw".into(),
            bot_secret: "secret".into(),
            bot_user_id: "bot".into(),
            allowed_rooms: vec!["room1".into()],
            allowed_users: vec![],
            routing_table_path: Some(rt_path.clone()),
            enable_tts_replies: false,
            auto_reset_call_status: true,
        };
        let bridge = Arc::new(FakeAudioBridge {
            frames: Mutex::new(Vec::new()),
        });
        let state = NextcloudTalkState::new(cfg, Arc::new(FakeDriver), Some(bridge.clone()));

        // Verify stuck-call status reset
        state.reset_stuck_call_status().await.expect("reset status");
        assert!(*status_reset.lock().unwrap_or_else(|e| e.into_inner()));

        // Verify OCS long-poll + Team Multi-User Weiche routing for Alice
        let (msgs, next_id) = state.poll_room_once("room1", 0, 5).await.expect("poll");
        assert_eq!(next_id, 42);
        assert_eq!(msgs.len(), 1);
        let reply = state.handle_message(&msgs[0]).await.expect("handle");
        assert_eq!(
            reply.as_deref(),
            Some("alice-personal-container:Hallo Container!")
        );

        // Verify Solo fallback for unrouted user Bob
        let bob_msg = TalkMessage {
            id: 44,
            room_token: "room1".into(),
            actor_id: "bob".into(),
            actor_display_name: "Bob".into(),
            message: "Hi Solo".into(),
            attachment_path: None,
            attachment_mime: None,
        };
        let bob_reply = state.handle_message(&bob_msg).await.expect("bob");
        assert_eq!(bob_reply.as_deref(), Some("local-echo:Hi Solo"));

        // Verify Call-Audio-Bridge PCM16 roundtrip
        bridge.start_call("room1").await.expect("start");
        bridge
            .push_pcm16_in("room1", &[1, 2, 3, 4])
            .await
            .expect("push");
        assert_eq!(
            bridge.poll_pcm16_out("room1").await.expect("poll"),
            Some(vec![1, 2, 3, 4])
        );
        bridge.stop_call("room1").await.expect("stop");

        let _ = std::fs::remove_file(&rt_path);
    }
}
