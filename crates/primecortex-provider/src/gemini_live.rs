//! Native Pure-Rust Gemini Live API client (`BidiGenerateContent` over WebSocket).
//!
//! Supports both backends with zero Python/Node sidecars:
//! 1. **Google Vertex AI (`LlmBidiService`)**:
//!    `wss://{host}/ws/google.cloud.aiplatform.v1beta1.LlmBidiService/BidiGenerateContent`
//!    (`eu` -> `aiplatform.eu.rep.googleapis.com`, `us` -> `aiplatform.us.rep.googleapis.com`,
//!    `global` -> `aiplatform.googleapis.com`, regional -> `{reg}-aiplatform.googleapis.com`),
//!    authenticated via the RS256/ADC OAuth2 token cache in [`crate::vertex`].
//! 2. **Google Gemini API (AI Studio, optional)**:
//!    `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent`
//!
//! Includes the asynchronous **Agent Lane** (`live.run_task`, `live.task_status`,
//! `live.task_update`) so real agent tool execution runs non-blocking while the full-duplex
//! voice/video conversation stays responsive, plus the [`LiveCallAudioBridge`] trait reused
//! by external gateways (e.g. Nextcloud Talk call bridges).

use crate::ToolCallRequest;
use crate::retry::RetryConfig;
use crate::vertex::{
    DEFAULT_VERTEX_API_VERSION, VertexAuth, VertexConfig, VertexProvider, VertexWire,
    vertex_host_for_location,
};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// Built-in Gemini Live voices supported across Vertex AI and Gemini API.
pub const GEMINI_LIVE_VOICES: &[&str] = &[
    "Puck", "Charon", "Kore", "Fenrir", "Aoede", "Zephyr", "Leda", "Orus",
];

/// Minimal offline fallback model for Vertex AI Live (override via `PRIMECORTEX_LIVE_VERTEX_MODEL`,
/// `media-models.json` settings, or dynamic `models.dev` / live discovery).
pub const DEFAULT_VERTEX_LIVE_MODEL: &str = "gemini-3.8-live";

/// Minimal offline fallback model for Gemini API Live (override via `PRIMECORTEX_LIVE_GEMINI_MODEL`,
/// `media-models.json` settings, or dynamic `models.dev` / live discovery).
pub const DEFAULT_GEMINI_API_LIVE_MODEL: &str = "gemini-live-1";

/// Minimal offline fallback slice for Vertex AI Live (dynamic discovery populates the full list).
pub const VERTEX_LIVE_MODELS: &[&str] = &[DEFAULT_VERTEX_LIVE_MODEL];

/// Current Live models of the Gemini API. Always offered: the saved list
/// of an account can be older than they are.
pub const GEMINI_API_LIVE_MODELS: &[&str] = &[
    DEFAULT_GEMINI_API_LIVE_MODEL,
    "gemini-live-duplex-1",
    "gemini-4-live",
];

/// True when a dynamically discovered model ID looks like a Gemini Live / native-audio model.
#[must_use]
pub fn is_live_capable_model(id: &str) -> bool {
    let low = id.trim().to_ascii_lowercase();
    low.contains("gemini")
        && (low.contains("-live") || low.contains("live-") || low.contains("native-audio"))
}

/// True for Live models that hold a conversation. Google also lists ones
/// that only transcribe or translate; they refuse a call at once.
#[must_use]
pub fn is_live_conversation_model(id: &str) -> bool {
    let low = id.to_ascii_lowercase();
    is_live_capable_model(id)
        && !["transcri", "translat", "robotics"]
            .iter()
            .any(|w| low.contains(w))
}

/// Put conversation models in the order automatic mode should try them:
/// finished before preview or special versions, then the newest.
pub fn sort_live_models(models: &mut [String]) {
    models.sort_by_key(|id| {
        let low = id.to_ascii_lowercase();
        let special = ["preview", "extended", "exp", "duplex"]
            .iter()
            .any(|w| low.contains(w));
        // `gemini-live-1` is a series of its own that followed `gemini-4-live`.
        let live_series = low.contains("gemini-live-");
        let mut version = low
            .split_once("gemini-")
            .map_or("", |(_, rest)| rest)
            .split('-')
            .next()
            .unwrap_or("")
            .split('.')
            .map(|n| n.parse::<u32>().unwrap_or(0));
        let major = version.next().unwrap_or(0);
        let minor = version.next().unwrap_or(0);
        (special, std::cmp::Reverse((live_series, major, minor)))
    });
}

/// Resolve the active Live model ID dynamically:
/// explicit arg -> env var -> settings override -> first dynamically discovered live model -> offline fallback.
#[must_use]
pub fn resolve_live_model(
    is_vertex: bool,
    explicit: Option<&str>,
    settings_override: Option<&str>,
    dynamic_models: &[String],
) -> String {
    if let Some(m) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_owned();
    }
    let env_key = if is_vertex {
        "PRIMECORTEX_LIVE_VERTEX_MODEL"
    } else {
        "PRIMECORTEX_LIVE_GEMINI_MODEL"
    };
    if let Ok(m) = std::env::var(env_key) {
        let t = m.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    if let Some(m) = settings_override.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_owned();
    }
    if let Some(found) = dynamic_models
        .iter()
        .find(|id| is_live_conversation_model(id))
    {
        return found.clone();
    }
    if is_vertex {
        DEFAULT_VERTEX_LIVE_MODEL.to_owned()
    } else {
        DEFAULT_GEMINI_API_LIVE_MODEL.to_owned()
    }
}

/// Target backend for a Gemini Live session.
#[derive(Clone)]
pub enum GeminiLiveBackend {
    /// Google Cloud Vertex AI (`LlmBidiService/BidiGenerateContent`).
    VertexAi {
        project_id: String,
        location: String,
        auth: VertexAuth,
    },
    /// Google Gemini Developer API / AI Studio (`GenerativeService.BidiGenerateContent`).
    GeminiApi { api_key: String },
}

/// VAD sensitivity levels accepted by `automaticActivityDetection`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VadSensitivity {
    #[default]
    High,
    Low,
}

impl VadSensitivity {
    #[must_use]
    pub fn start_wire_value(self) -> &'static str {
        match self {
            Self::High => "START_SENSITIVITY_HIGH",
            Self::Low => "START_SENSITIVITY_LOW",
        }
    }

    #[must_use]
    pub fn end_wire_value(self) -> &'static str {
        match self {
            Self::High => "END_SENSITIVITY_HIGH",
            Self::Low => "END_SENSITIVITY_LOW",
        }
    }

    #[must_use]
    pub fn from_str_lossy(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("low") {
            Self::Low
        } else {
            Self::High
        }
    }
}

/// Configuration for one Gemini Live full-duplex audio/video session.
#[derive(Clone)]
pub struct GeminiLiveConfig {
    pub backend: GeminiLiveBackend,
    pub model: String,
    pub voice: String,
    pub system_instruction: String,
    pub vad_start_sensitivity: VadSensitivity,
    pub vad_end_sensitivity: VadSensitivity,
    pub vad_silence_duration_ms: u32,
    pub enable_input_transcription: bool,
    pub enable_output_transcription: bool,
    pub tools: Vec<ToolDefinition>,
    /// Optional WebSocket URL override for loopback mock tests or private proxies.
    pub ws_url_override: Option<String>,
}

impl std::fmt::Debug for GeminiLiveBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VertexAi {
                project_id,
                location,
                auth,
            } => f
                .debug_struct("VertexAi")
                .field("project_id", project_id)
                .field("location", location)
                .field("auth", auth)
                .finish(),
            Self::GeminiApi { api_key } => f
                .debug_struct("GeminiApi")
                .field("api_key", &crate::redacted_debug(api_key))
                .finish(),
        }
    }
}

impl std::fmt::Debug for GeminiLiveConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiLiveConfig")
            .field("backend", &self.backend)
            .field("model", &self.model)
            .field("voice", &self.voice)
            .field("system_instruction", &self.system_instruction)
            .field("vad_start_sensitivity", &self.vad_start_sensitivity)
            .field("vad_silence_duration_ms", &self.vad_silence_duration_ms)
            .field(
                "enable_input_transcription",
                &self.enable_input_transcription,
            )
            .field(
                "enable_output_transcription",
                &self.enable_output_transcription,
            )
            .field("tools", &self.tools)
            .field("ws_url_override", &self.ws_url_override)
            .finish()
    }
}

impl GeminiLiveConfig {
    /// Compute the WebSocket endpoint URL for the configured backend.
    #[must_use]
    pub fn ws_url(&self) -> String {
        if let Some(ref ov) = self.ws_url_override
            && !ov.trim().is_empty()
        {
            return ov.trim().to_owned();
        }
        match &self.backend {
            GeminiLiveBackend::VertexAi { location, .. } => {
                let host = vertex_host_for_location(location);
                format!(
                    "wss://{host}/ws/google.cloud.aiplatform.v1beta1.LlmBidiService/BidiGenerateContent"
                )
            }
            GeminiLiveBackend::GeminiApi { api_key } => {
                format!(
                    "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={}",
                    api_key.trim()
                )
            }
        }
    }

    /// Compute the fully qualified `setup.model` identifier expected by the backend.
    #[must_use]
    pub fn setup_model_resource(&self) -> String {
        let model = self.model.trim();
        match &self.backend {
            GeminiLiveBackend::VertexAi {
                project_id,
                location,
                ..
            } => {
                if model.starts_with("projects/") {
                    model.to_owned()
                } else {
                    let short = model
                        .strip_prefix("publishers/google/models/")
                        .or_else(|| model.strip_prefix("google/"))
                        .or_else(|| model.strip_prefix("models/"))
                        .unwrap_or(model);
                    format!(
                        "projects/{}/locations/{}/publishers/google/models/{short}",
                        project_id.trim(),
                        location.trim()
                    )
                }
            }
            GeminiLiveBackend::GeminiApi { .. } => {
                if model.starts_with("models/") {
                    model.to_owned()
                } else {
                    let short = model
                        .strip_prefix("publishers/google/models/")
                        .or_else(|| model.strip_prefix("google/"))
                        .unwrap_or(model);
                    format!("models/{short}")
                }
            }
        }
    }
}

/// Build the initial `BidiGenerateContent` `setup` JSON frame.
#[must_use]
pub fn build_setup_frame(cfg: &GeminiLiveConfig) -> serde_json::Value {
    let voice = if cfg.voice.trim().is_empty() {
        "Puck"
    } else {
        cfg.voice.trim()
    };
    let mut setup = serde_json::json!({
        "model": cfg.setup_model_resource(),
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": voice
                    }
                }
            }
        },
        "realtimeInputConfig": {
            "automaticActivityDetection": {
                "disabled": false,
                "startOfSpeechSensitivity": cfg.vad_start_sensitivity.start_wire_value(),
                "endOfSpeechSensitivity": cfg.vad_end_sensitivity.end_wire_value(),
                "silenceDurationMs": cfg.vad_silence_duration_ms.clamp(100, 3000)
            }
        },
        // Without compression a session with video ends after about two
        // minutes, when its context window is full.
        "contextWindowCompression": { "slidingWindow": {} },
        // Asks for handles, so a dropped connection can be continued.
        "sessionResumption": {}
    });
    if !cfg.system_instruction.trim().is_empty() {
        setup["systemInstruction"] = serde_json::json!({
            "parts": [{ "text": cfg.system_instruction }]
        });
    }
    if cfg.enable_input_transcription {
        setup["inputAudioTranscription"] = serde_json::json!({});
    }
    if cfg.enable_output_transcription {
        setup["outputAudioTranscription"] = serde_json::json!({});
    }
    if !cfg.tools.is_empty() {
        let decls = crate::gemini_schema::function_declarations(&cfg.tools);
        setup["tools"] = serde_json::json!([{ "functionDeclarations": decls }]);
    }
    serde_json::json!({ "setup": setup })
}

/// Build a PCM16 16 kHz mono realtime audio input frame.
#[must_use]
pub fn build_audio_chunk_frame(pcm16_16khz_b64: &str) -> serde_json::Value {
    serde_json::json!({
        "realtimeInput": {
            "audio": {
                "mimeType": "audio/pcm;rate=16000",
                "data": pcm16_16khz_b64
            }
        }
    })
}

/// Build a JPEG camera or screen-share realtime video input frame.
#[must_use]
pub fn build_video_frame(jpeg_b64: &str) -> serde_json::Value {
    serde_json::json!({
        "realtimeInput": {
            "video": {
                "mimeType": "image/jpeg",
                "data": jpeg_b64
            }
        }
    })
}

/// Build a `clientContent` text turn (used for user text nudges and async Agent-Lane result updates).
#[must_use]
pub fn build_client_text_frame(text: &str, turn_complete: bool) -> serde_json::Value {
    serde_json::json!({
        "clientContent": {
            "turns": [{
                "role": "user",
                "parts": [{ "text": text }]
            }],
            "turnComplete": turn_complete
        }
    })
}

/// One tool response entry sent back to `BidiGenerateContent`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveToolResponseItem {
    pub id: String,
    pub name: String,
    pub response: serde_json::Value,
}

/// Build a `toolResponse` frame answering one or more `toolCall.functionCalls`.
#[must_use]
pub fn build_tool_response_frame(items: &[LiveToolResponseItem]) -> serde_json::Value {
    let list: Vec<serde_json::Value> = items
        .iter()
        .map(|it| {
            serde_json::json!({
                "id": it.id,
                "name": it.name,
                "response": it.response,
            })
        })
        .collect();
    serde_json::json!({
        "toolResponse": {
            "functionResponses": list
        }
    })
}

/// Events emitted by the Gemini Live WebSocket server.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveServerEvent {
    SetupComplete,
    /// Model audio output chunk (typically `audio/pcm;rate=24000`, base64-encoded PCM16).
    AudioChunk {
        mime_type: String,
        data_base64: String,
    },
    /// Optional model text delta.
    TextDelta(String),
    /// Real-time transcription of the user's speech (`inputTranscription`).
    InputTranscript(String),
    /// Real-time transcription of the model's spoken reply (`outputTranscription`).
    OutputTranscript(String),
    /// Barge-in signal: user interrupted the model — immediately flush browser playback buffers.
    Interrupted,
    TurnComplete,
    ToolCall(Vec<ToolCallRequest>),
    ToolCallCancellation(Vec<String>),
    GoAway {
        time_left: Option<String>,
    },
    /// Something the user should know; the session goes on.
    Notice(String),
    /// Handle that continues this session on a new connection.
    ResumptionHandle(String),
    /// Billed usage reported in `usageMetadata` (PROV-24): Live
    /// sessions are metered per token/minute, so consumers must
    /// debit budget/ledger from these counts instead of running
    /// unaccounted. `completion_tokens` includes thought tokens
    /// when reported (same rule as the Gemini chat wire, D10);
    /// absent fields stay `None`, never fabricated zeros.
    Usage {
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        total_tokens: Option<u64>,
    },
}

/// Running totals folded from [`LiveServerEvent::Usage`] events
/// (PROV-24): feed every event through
/// [`LiveUsageAccounting::observe`] and debit budgets/ledgers
/// from [`LiveUsageTotals`]. Saturating sums; absent fields in
/// an event contribute nothing (unknown ≠ zero spend).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LiveUsageTotals {
    /// Summed prompt tokens.
    pub prompt_tokens: u64,
    /// Summed completion (incl. thought) tokens.
    pub completion_tokens: u64,
    /// Summed cached-input tokens.
    pub cached_tokens: u64,
    /// Summed provider-reported total tokens, when reported.
    pub total_tokens: u64,
    /// Usage events folded so far.
    pub usage_events: u64,
}

/// Accumulates [`LiveServerEvent::Usage`] counts for one session.
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveUsageAccounting {
    totals: LiveUsageTotals,
}

impl LiveUsageAccounting {
    /// New empty accounting.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            totals: LiveUsageTotals {
                prompt_tokens: 0,
                completion_tokens: 0,
                cached_tokens: 0,
                total_tokens: 0,
                usage_events: 0,
            },
        }
    }

    /// Fold one event (non-Usage events are ignored).
    pub fn observe(&mut self, event: &LiveServerEvent) {
        if let LiveServerEvent::Usage {
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            total_tokens,
        } = event
        {
            self.totals.usage_events = self.totals.usage_events.saturating_add(1);
            self.totals.prompt_tokens = self
                .totals
                .prompt_tokens
                .saturating_add(prompt_tokens.unwrap_or(0));
            self.totals.completion_tokens = self
                .totals
                .completion_tokens
                .saturating_add(completion_tokens.unwrap_or(0));
            self.totals.cached_tokens = self
                .totals
                .cached_tokens
                .saturating_add(cached_tokens.unwrap_or(0));
            self.totals.total_tokens = self
                .totals
                .total_tokens
                .saturating_add(total_tokens.unwrap_or(0));
        }
    }

    /// Accumulated totals so far.
    #[must_use]
    pub const fn totals(&self) -> LiveUsageTotals {
        self.totals
    }
}

/// Parse one JSON frame received from the Gemini Live WebSocket server.
#[must_use]
pub fn parse_server_frame(v: &serde_json::Value) -> Vec<LiveServerEvent> {
    let mut out = Vec::new();
    if v.get("setupComplete").is_some() {
        out.push(LiveServerEvent::SetupComplete);
    }
    if let Some(sc) = v.get("serverContent") {
        if sc.get("interrupted").and_then(|x| x.as_bool()) == Some(true) {
            out.push(LiveServerEvent::Interrupted);
        }
        if let Some(txt) = sc
            .pointer("/inputTranscription/text")
            .and_then(|x| x.as_str())
            && !txt.is_empty()
        {
            out.push(LiveServerEvent::InputTranscript(txt.to_owned()));
        }
        if let Some(txt) = sc
            .pointer("/outputTranscription/text")
            .and_then(|x| x.as_str())
            && !txt.is_empty()
        {
            out.push(LiveServerEvent::OutputTranscript(txt.to_owned()));
        }
        if let Some(parts) = sc.pointer("/modelTurn/parts").and_then(|x| x.as_array()) {
            for p in parts {
                if let Some(inline) = p.get("inlineData")
                    && let Some(data) = inline.get("data").and_then(|x| x.as_str())
                    && !data.is_empty()
                {
                    let mime = inline
                        .get("mimeType")
                        .and_then(|x| x.as_str())
                        .unwrap_or("audio/pcm;rate=24000")
                        .to_owned();
                    out.push(LiveServerEvent::AudioChunk {
                        mime_type: mime,
                        data_base64: data.to_owned(),
                    });
                }
                if let Some(text) = p.get("text").and_then(|x| x.as_str())
                    && !text.is_empty()
                    && p.get("thought").and_then(|x| x.as_bool()) != Some(true)
                {
                    out.push(LiveServerEvent::TextDelta(text.to_owned()));
                }
            }
        }
        if sc.get("turnComplete").and_then(|x| x.as_bool()) == Some(true) {
            out.push(LiveServerEvent::TurnComplete);
        }
    }
    if let Some(fcs) = v
        .pointer("/toolCall/functionCalls")
        .and_then(|x| x.as_array())
    {
        let mut calls = Vec::new();
        for (i, fc) in fcs.iter().enumerate() {
            let name = fc
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_owned();
            if name.is_empty() {
                continue;
            }
            let id = fc
                .get("id")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("live_fc_{i}"));
            let arguments = fc
                .get("args")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            calls.push(ToolCallRequest {
                id,
                name,
                arguments,
            });
        }
        if !calls.is_empty() {
            out.push(LiveServerEvent::ToolCall(calls));
        }
    }
    if let Some(ids) = v
        .pointer("/toolCallCancellation/ids")
        .and_then(|x| x.as_array())
    {
        let list: Vec<String> = ids
            .iter()
            .filter_map(|x| x.as_str().map(ToOwned::to_owned))
            .collect();
        if !list.is_empty() {
            out.push(LiveServerEvent::ToolCallCancellation(list));
        }
    }
    if let Some(ga) = v.get("goAway") {
        let time_left = ga
            .get("timeLeft")
            .and_then(|x| x.as_str())
            .map(ToOwned::to_owned);
        out.push(LiveServerEvent::GoAway { time_left });
    }
    if let Some(update) = v.get("sessionResumptionUpdate")
        && update.get("resumable").and_then(|x| x.as_bool()) == Some(true)
        && let Some(handle) = update.get("newHandle").and_then(|x| x.as_str())
        && !handle.is_empty()
    {
        out.push(LiveServerEvent::ResumptionHandle(handle.to_owned()));
    }
    // PROV-24: billed usage — Live frames carry usageMetadata
    // alongside serverContent/toolCall frames; emit it whenever
    // any field is present so sessions are never unaccounted.
    if let Some(u) = v.get("usageMetadata") {
        let tok = |key: &str| u.get(key).and_then(|x| x.as_u64());
        let completion_tokens = match (tok("candidatesTokenCount"), tok("thoughtsTokenCount")) {
            (Some(c), Some(t)) => Some(c.saturating_add(t)),
            (Some(c), None) => Some(c),
            (None, Some(t)) => Some(t),
            (None, None) => None,
        };
        let usage = LiveServerEvent::Usage {
            prompt_tokens: tok("promptTokenCount"),
            completion_tokens,
            cached_tokens: tok("cachedContentTokenCount"),
            total_tokens: tok("totalTokenCount"),
        };
        let any = matches!(
            &usage,
            LiveServerEvent::Usage {
                prompt_tokens: Some(_),
                ..
            } | LiveServerEvent::Usage {
                completion_tokens: Some(_),
                ..
            } | LiveServerEvent::Usage {
                cached_tokens: Some(_),
                ..
            } | LiveServerEvent::Usage {
                total_tokens: Some(_),
                ..
            }
        );
        if any {
            out.push(usage);
        }
    }
    out
}

/// Outbound command channel into an active [`GeminiLiveSession`].
#[derive(Clone)]
pub struct GeminiLiveSender {
    tx: mpsc::Sender<serde_json::Value>,
}

impl GeminiLiveSender {
    /// Send a PCM16 16 kHz mono audio chunk (base64).
    pub async fn send_audio_pcm16(&self, b64: &str) -> Result<()> {
        self.send_raw(build_audio_chunk_frame(b64)).await
    }

    /// Send a JPEG camera or screen-share frame (base64).
    pub async fn send_video_jpeg(&self, b64: &str) -> Result<()> {
        self.send_raw(build_video_frame(b64)).await
    }

    /// Send a text turn or async Agent-Lane completion update.
    pub async fn send_text(&self, text: &str, turn_complete: bool) -> Result<()> {
        self.send_raw(build_client_text_frame(text, turn_complete))
            .await
    }

    /// Answer tool calls emitted by Gemini Live.
    pub async fn send_tool_responses(&self, items: &[LiveToolResponseItem]) -> Result<()> {
        self.send_raw(build_tool_response_frame(items)).await
    }

    /// Send an arbitrary JSON protocol frame.
    pub async fn send_raw(&self, frame: serde_json::Value) -> Result<()> {
        self.tx
            .send(frame)
            .await
            .map_err(|_| PrimeCortexError::Provider("Gemini Live session closed".into()))
    }
}

/// Connected full-duplex Gemini Live session handle.
pub struct GeminiLiveSession {
    pub sender: GeminiLiveSender,
    pub events: mpsc::Receiver<Result<LiveServerEvent>>,
}

type LiveSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Reconnects in a row without a working session before giving up.
const MAX_RESUME_ATTEMPTS: u32 = 3;
const LIVE_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Connect and send `setup`. `resume` continues an earlier session.
async fn open_live_socket(cfg: &GeminiLiveConfig, resume: Option<&str>) -> Result<LiveSocket> {
    crate::tls::choose_tls();
    let mut req = cfg
        .ws_url()
        .into_client_request()
        .map_err(|e| PrimeCortexError::InvalidInput(format!("invalid Gemini Live WS URL: {e}")))?;
    if let GeminiLiveBackend::VertexAi {
        ref project_id,
        ref location,
        ref auth,
    } = cfg.backend
    {
        let vp = VertexProvider::new(VertexConfig {
            project_id: project_id.clone(),
            location: location.clone(),
            model: cfg.model.clone(),
            wire: VertexWire::Gemini,
            auth: auth.clone(),
            api_version: DEFAULT_VERTEX_API_VERSION.to_owned(),
            endpoint_override: None,
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        let token = vp.bearer_token().await?;
        let hv =
            tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|e| PrimeCortexError::Provider(format!("invalid bearer header: {e}")))?;
        req.headers_mut().insert("Authorization", hv);
    }

    // PROV-24/D5: WS connect + setup are time-bounded so a
    // silent endpoint cannot hang session setup forever.
    let (mut ws, _) = tokio::time::timeout(LIVE_IO_TIMEOUT, tokio_tungstenite::connect_async(req))
        .await
        .map_err(|_| PrimeCortexError::Provider("Gemini Live WS connect timed out".into()))?
        .map_err(|e| PrimeCortexError::Provider(format!("Gemini Live WS connect: {e}")))?;

    let mut setup = build_setup_frame(cfg);
    if let Some(handle) = resume {
        setup["setup"]["sessionResumption"]["handle"] = serde_json::json!(handle);
    }
    tokio::time::timeout(
        LIVE_IO_TIMEOUT,
        ws.send(WsMessage::Text(setup.to_string().into())),
    )
    .await
    .map_err(|_| PrimeCortexError::Provider("Gemini Live setup send timed out".into()))?
    .map_err(|e| PrimeCortexError::Provider(format!("Gemini Live setup send: {e}")))?;
    Ok(ws)
}

/// Continue a session and wait until the server accepts input again.
async fn resume_live_socket(cfg: &GeminiLiveConfig, handle: &str) -> Result<LiveSocket> {
    let mut ws = open_live_socket(cfg, Some(handle)).await?;
    let ready = async {
        while let Some(Ok(msg)) = ws.next().await {
            if live_frame(&msg).is_some_and(|v| v.get("setupComplete").is_some()) {
                return true;
            }
        }
        false
    };
    match tokio::time::timeout(LIVE_IO_TIMEOUT, ready).await {
        Ok(true) => Ok(ws),
        _ => Err(PrimeCortexError::Provider(
            "Gemini Live session could not be resumed".into(),
        )),
    }
}

/// JSON frames arrive as text or binary messages.
fn live_frame(msg: &WsMessage) -> Option<serde_json::Value> {
    match msg {
        WsMessage::Text(txt) => serde_json::from_str(txt).ok(),
        WsMessage::Binary(bin) => serde_json::from_slice(bin).ok(),
        _ => None,
    }
}

/// Pump one session over as many connections as it needs. The server
/// closes connections after about ten minutes; callers never notice.
async fn run_live_session(
    cfg: GeminiLiveConfig,
    mut ws: LiveSocket,
    mut outgoing: mpsc::Receiver<serde_json::Value>,
    events: mpsc::Sender<Result<LiveServerEvent>>,
) {
    let mut handle: Option<String> = None;
    let mut leaving = false;
    let mut attempts = 0;
    loop {
        // `Some(error)` when the connection is gone.
        let lost: Option<Option<String>> = tokio::select! {
            () = events.closed() => break,
            frame = outgoing.recv() => match frame {
                None => break,
                Some(frame) => ws
                    .send(WsMessage::Text(frame.to_string().into()))
                    .await
                    .err()
                    .map(|e| Some(format!("Gemini Live WS send: {e}"))),
            },
            msg = ws.next() => match msg {
                Some(Ok(WsMessage::Close(frame))) => Some(frame.and_then(|f| {
                    let reason = f.reason.to_string();
                    (!reason.is_empty()).then(|| format!("Gemini Live closed: {reason}"))
                })),
                None => Some(None),
                Some(Err(e)) => Some(Some(format!("Gemini Live WS read: {e}"))),
                Some(Ok(msg)) => {
                    let mut turn_done = false;
                    for ev in live_frame(&msg).iter().flat_map(parse_server_frame) {
                        attempts = 0;
                        match &ev {
                            LiveServerEvent::ResumptionHandle(h) => handle = Some(h.clone()),
                            LiveServerEvent::GoAway { .. } => leaving = true,
                            LiveServerEvent::TurnComplete => turn_done = true,
                            _ => {}
                        }
                        if events.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    // Move over between two turns, not in mid-sentence.
                    (leaving && turn_done && handle.is_some()).then_some(None)
                }
            },
        };
        let Some(error) = lost else { continue };
        let mut error = error;
        let mut resumed = None;
        while let Some(h) = handle.as_deref()
            && attempts < MAX_RESUME_ATTEMPTS
        {
            attempts += 1;
            match resume_live_socket(&cfg, h).await {
                Ok(next) => {
                    resumed = Some(next);
                    break;
                }
                Err(e) => error = Some(e.to_string()),
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        match resumed {
            Some(next) => {
                let _ = ws.close(None).await;
                ws = next;
                leaving = false;
            }
            None => {
                if let Some(e) = error {
                    let _ = events.send(Err(PrimeCortexError::Provider(e))).await;
                }
                return;
            }
        }
    }
    let _ = ws.close(None).await;
}

impl GeminiLiveSession {
    /// Open a full-duplex session on Vertex AI or the Gemini API. It
    /// reconnects by itself when the server ends a connection.
    pub async fn connect(cfg: GeminiLiveConfig) -> Result<Self> {
        let ws = open_live_socket(&cfg, None).await?;
        let (out_tx, out_rx) = mpsc::channel::<serde_json::Value>(64);
        let (ev_tx, ev_rx) = mpsc::channel::<Result<LiveServerEvent>>(128);
        tokio::spawn(run_live_session(cfg, ws, out_rx, ev_tx));
        Ok(Self {
            sender: GeminiLiveSender { tx: out_tx },
            events: ev_rx,
        })
    }
}

/// Lightweight bridge tool definitions exposed to Gemini Live so real multi-step work
/// (shell, files, browser, MCPs, vault, subagents) executes asynchronously on the full
/// PrimeCortex agent without blocking the live voice call.
#[must_use]
pub fn live_bridge_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "live.run_task".to_owned(),
            description: "Delegate a real action (files, shell, browser, plugins, MCPs, research) \
                asynchronously to the background PrimeCortex agent while the voice call keeps talking. \
                Returns a task_id immediately; completion updates arrive automatically."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "goal": {
                        "type": "string",
                        "description": "Clear description of the task to run in the background."
                    }
                },
                "required": ["goal"]
            }),
            requires_approval: false,
            mutates: false,
        },
        ToolDefinition {
            name: "live.task_status".to_owned(),
            description: "Check the current status, progress, or result of a background live task."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "Task ID returned by live.run_task."
                    }
                },
                "required": ["task_id"]
            }),
            requires_approval: false,
            mutates: false,
        },
        ToolDefinition {
            name: "live.task_update".to_owned(),
            description: "Send a steering update or cancel a running background live task."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "task_id": {
                        "type": "string",
                        "description": "Task ID returned by live.run_task."
                    },
                    "instruction": {
                        "type": "string",
                        "description": "Course-correction note or updated instruction."
                    },
                    "cancel": {
                        "type": "boolean",
                        "description": "Set true to cancel the background task."
                    }
                },
                "required": ["task_id"]
            }),
            requires_approval: false,
            mutates: false,
        },
    ]
}

/// Status of an asynchronous Agent-Lane background task launched during a Live Call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LiveTaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Tracked metadata for one asynchronous Agent-Lane task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTaskRecord {
    pub task_id: String,
    pub goal: String,
    pub status: LiveTaskStatus,
    pub summary: String,
    pub steering_notes: Vec<String>,
}

/// Thread-safe registry for non-blocking Agent-Lane tasks inside a Live Call.
#[derive(Debug, Default, Clone)]
pub struct LiveTaskRegistry {
    inner: Arc<Mutex<HashMap<String, LiveTaskRecord>>>,
    seq: Arc<Mutex<u64>>,
}

impl LiveTaskRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create and register a new task in `Queued` state, returning its `task_id`.
    #[must_use]
    pub fn create(&self, goal: impl Into<String>) -> LiveTaskRecord {
        let id = {
            let mut s = self.seq.lock().unwrap_or_else(|e| e.into_inner());
            *s += 1;
            format!("ltask-{}", *s)
        };
        let rec = LiveTaskRecord {
            task_id: id.clone(),
            goal: goal.into(),
            status: LiveTaskStatus::Queued,
            summary: String::new(),
            steering_notes: Vec::new(),
        };
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, rec.clone());
        rec
    }

    /// Update task state and summary.
    pub fn set_status(
        &self,
        task_id: &str,
        status: LiveTaskStatus,
        summary: impl Into<String>,
    ) -> Option<LiveTaskRecord> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rec = map.get_mut(task_id)?;
        rec.status = status;
        rec.summary = summary.into();
        Some(rec.clone())
    }

    /// Append a steering instruction or mark the task cancelled.
    pub fn update(
        &self,
        task_id: &str,
        instruction: Option<String>,
        cancel: bool,
    ) -> Option<LiveTaskRecord> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rec = map.get_mut(task_id)?;
        if let Some(note) = instruction
            && !note.trim().is_empty()
        {
            rec.steering_notes.push(note);
        }
        if cancel {
            rec.status = LiveTaskStatus::Cancelled;
            if rec.summary.is_empty() {
                rec.summary = "Cancelled by live caller".to_owned();
            }
        }
        Some(rec.clone())
    }

    /// Look up one task by ID.
    #[must_use]
    pub fn get(&self, task_id: &str) -> Option<LiveTaskRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task_id)
            .cloned()
    }
}

/// Reusable call-audio bridge trait so external gateways (such as Nextcloud Talk
/// WebRTC/signaling bridges) can stream PCM16 16 kHz / 24 kHz audio directly into
/// a [`GeminiLiveSession`].
#[async_trait]
pub trait LiveCallAudioBridge: Send + Sync {
    /// Push one base64-encoded PCM16 16 kHz mono input frame from the remote caller.
    async fn push_caller_pcm16(&self, b64_pcm16_16khz: &str) -> Result<()>;
    /// Notify the remote caller to immediately flush playback audio (barge-in).
    async fn notify_barge_in(&self) -> Result<()>;
    /// Deliver one base64-encoded PCM16 24 kHz mono output frame from Gemini Live to the caller.
    async fn deliver_agent_pcm16(&self, b64_pcm16_24khz: &str) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn live_urls_and_setup_frames_support_vertex_and_gemini_api() {
        let vertex_cfg = GeminiLiveConfig {
            backend: GeminiLiveBackend::VertexAi {
                project_id: "demo-proj".into(),
                location: "eu".into(),
                auth: VertexAuth::StaticBearer("tok".into()),
            },
            model: "gemini-3.8-live".into(),
            voice: "Aoede".into(),
            system_instruction: "Speak German concisely.".into(),
            vad_start_sensitivity: VadSensitivity::High,
            vad_end_sensitivity: VadSensitivity::Low,
            vad_silence_duration_ms: 450,
            enable_input_transcription: true,
            enable_output_transcription: true,
            tools: live_bridge_tool_definitions(),
            ws_url_override: None,
        };
        assert_eq!(
            vertex_cfg.ws_url(),
            "wss://aiplatform.eu.rep.googleapis.com/ws/google.cloud.aiplatform.v1beta1.LlmBidiService/BidiGenerateContent"
        );
        let setup = build_setup_frame(&vertex_cfg);
        assert_eq!(
            setup["setup"]["model"],
            "projects/demo-proj/locations/eu/publishers/google/models/gemini-3.8-live"
        );
        assert_eq!(
            setup["setup"]["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
                ["voiceName"],
            "Aoede"
        );
        assert_eq!(
            setup["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["startOfSpeechSensitivity"],
            "START_SENSITIVITY_HIGH"
        );
        assert_eq!(
            setup["setup"]["realtimeInputConfig"]["automaticActivityDetection"]["endOfSpeechSensitivity"],
            "END_SENSITIVITY_LOW"
        );
        assert_eq!(
            setup["setup"]["tools"][0]["functionDeclarations"]
                .as_array()
                .map(Vec::len),
            Some(3)
        );

        let api_cfg = GeminiLiveConfig {
            backend: GeminiLiveBackend::GeminiApi {
                api_key: "test-key".into(),
            },
            model: "gemini-4-live".into(),
            voice: "Puck".into(),
            system_instruction: String::new(),
            vad_start_sensitivity: VadSensitivity::High,
            vad_end_sensitivity: VadSensitivity::High,
            vad_silence_duration_ms: 500,
            enable_input_transcription: true,
            enable_output_transcription: true,
            tools: Vec::new(),
            ws_url_override: None,
        };
        assert!(
            api_cfg
                .ws_url()
                .starts_with("wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=")
        );
        assert_eq!(api_cfg.setup_model_resource(), "models/gemini-4-live");
    }

    #[test]
    fn parse_server_frame_emits_usage_metadata_and_accounting_folds_it() {
        // PROV-24 regression.
        let v: serde_json::Value = serde_json::from_str(
            r#"{"serverContent":{"turnComplete":true},"usageMetadata":{"promptTokenCount":900,"candidatesTokenCount":40,"thoughtsTokenCount":5,"cachedContentTokenCount":700,"totalTokenCount":945}}"#,
        )
        .expect("json");
        let events = parse_server_frame(&v);
        assert!(
            events.iter().any(|e| matches!(
                e,
                LiveServerEvent::Usage {
                    prompt_tokens: Some(900),
                    completion_tokens: Some(45),
                    cached_tokens: Some(700),
                    total_tokens: Some(945),
                }
            )),
            "usageMetadata must surface: {events:?}"
        );
        let mut acct = LiveUsageAccounting::new();
        for e in &events {
            acct.observe(e);
        }
        acct.observe(&LiveServerEvent::Usage {
            prompt_tokens: Some(100),
            completion_tokens: None,
            cached_tokens: None,
            total_tokens: None,
        });
        let t = acct.totals();
        assert_eq!(t.usage_events, 2);
        assert_eq!(t.prompt_tokens, 1000);
        assert_eq!(t.completion_tokens, 45);
        assert_eq!(t.cached_tokens, 700);
        assert_eq!(t.total_tokens, 945);
        // No usageMetadata -> no Usage event (never fabricated).
        let plain: serde_json::Value =
            serde_json::from_str(r#"{"setupComplete":{}}"#).expect("json");
        assert!(
            parse_server_frame(&plain)
                .iter()
                .all(|e| !matches!(e, LiveServerEvent::Usage { .. }))
        );
    }

    #[test]
    fn parse_server_frame_handles_audio_barge_in_transcriptions_and_tool_calls() {
        let evs = parse_server_frame(&serde_json::json!({
            "serverContent": {
                "interrupted": true,
                "inputTranscription": { "text": "Stopp kurz" },
                "outputTranscription": { "text": "Alles klar" },
                "modelTurn": {
                    "parts": [
                        { "inlineData": { "mimeType": "audio/pcm;rate=24000", "data": "AAAA" } }
                    ]
                },
                "turnComplete": true
            },
            "toolCall": {
                "functionCalls": [
                    { "id": "fc_1", "name": "live.run_task", "args": { "goal": "check CI" } }
                ]
            }
        }));
        assert!(evs.contains(&LiveServerEvent::Interrupted));
        assert!(evs.contains(&LiveServerEvent::InputTranscript("Stopp kurz".into())));
        assert!(evs.contains(&LiveServerEvent::OutputTranscript("Alles klar".into())));
        assert!(evs.contains(&LiveServerEvent::TurnComplete));
        assert!(evs.iter().any(|e| matches!(
            e,
            LiveServerEvent::AudioChunk { data_base64, .. } if data_base64 == "AAAA"
        )));
        assert!(evs.iter().any(|e| matches!(
            e,
            LiveServerEvent::ToolCall(calls) if calls.len() == 1 && calls[0].name == "live.run_task"
        )));
    }

    #[tokio::test]
    async fn live_session_full_duplex_roundtrip_and_async_agent_lane_over_local_ws() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("ws");
            // 1. Expect setup frame
            let setup_msg = ws.next().await.expect("setup").expect("ok");
            let setup_val: serde_json::Value =
                serde_json::from_str(&setup_msg.into_text().expect("txt")).expect("json");
            assert!(setup_val.get("setup").is_some());
            ws.send(WsMessage::Text(r#"{"setupComplete":{}}"#.into()))
                .await
                .expect("send setupComplete");
            // 2. Expect audio frame -> emit toolCall + audio + transcript
            let audio_msg = ws.next().await.expect("audio").expect("ok");
            let audio_val: serde_json::Value =
                serde_json::from_str(&audio_msg.into_text().expect("txt")).expect("json");
            assert_eq!(
                audio_val["realtimeInput"]["audio"]["mimeType"],
                "audio/pcm;rate=16000"
            );
            ws.send(WsMessage::Text(
                serde_json::json!({
                    "toolCall": {
                        "functionCalls": [{
                            "id": "call_live_1",
                            "name": "live.run_task",
                            "args": { "goal": "summarize status" }
                        }]
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send toolCall");
            // 3. Expect toolResponse -> reply with audio + turnComplete
            let tr_msg = ws.next().await.expect("tr").expect("ok");
            let tr_val: serde_json::Value =
                serde_json::from_str(&tr_msg.into_text().expect("txt")).expect("json");
            assert_eq!(
                tr_val["toolResponse"]["functionResponses"][0]["name"],
                "live.run_task"
            );
            ws.send(WsMessage::Text(
                serde_json::json!({
                    "serverContent": {
                        "outputTranscription": { "text": "Task läuft im Hintergrund." },
                        "modelTurn": {
                            "parts": [{ "inlineData": { "mimeType": "audio/pcm;rate=24000", "data": "AQID" } }]
                        },
                        "turnComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .expect("send reply");
        });

        let cfg = GeminiLiveConfig {
            backend: GeminiLiveBackend::VertexAi {
                project_id: "test-proj".into(),
                location: "global".into(),
                auth: VertexAuth::StaticBearer("ya29.test".into()),
            },
            model: "gemini-3.8-live".into(),
            voice: "Puck".into(),
            system_instruction: "Test".into(),
            vad_start_sensitivity: VadSensitivity::High,
            vad_end_sensitivity: VadSensitivity::High,
            vad_silence_duration_ms: 400,
            enable_input_transcription: true,
            enable_output_transcription: true,
            tools: live_bridge_tool_definitions(),
            ws_url_override: Some(format!("ws://{addr}")),
        };
        let mut session = GeminiLiveSession::connect(cfg).await.expect("connect");
        assert_eq!(
            session.events.recv().await.expect("ev").expect("ok"),
            LiveServerEvent::SetupComplete
        );

        session.sender.send_audio_pcm16("AAAA").await.expect("send");
        let reg = LiveTaskRegistry::new();
        let ev = session.events.recv().await.expect("tc").expect("ok");
        let calls = match ev {
            LiveServerEvent::ToolCall(c) => c,
            other => panic!("expected ToolCall, got {other:?}"),
        };
        let task = reg.create(calls[0].arguments["goal"].as_str().unwrap_or(""));
        assert_eq!(task.status, LiveTaskStatus::Queued);
        session
            .sender
            .send_tool_responses(&[LiveToolResponseItem {
                id: calls[0].id.clone(),
                name: calls[0].name.clone(),
                response: serde_json::json!({ "task_id": task.task_id, "status": "running" }),
            }])
            .await
            .expect("send tr");

        let mut saw_audio = false;
        let mut saw_done = false;
        while let Some(Ok(e)) = session.events.recv().await {
            if matches!(e, LiveServerEvent::AudioChunk { .. }) {
                saw_audio = true;
            }
            if matches!(e, LiveServerEvent::TurnComplete) {
                saw_done = true;
                break;
            }
        }
        assert!(saw_audio && saw_done);
        let done_rec = reg
            .set_status(&task.task_id, LiveTaskStatus::Completed, "All green")
            .expect("rec");
        assert_eq!(done_rec.status, LiveTaskStatus::Completed);
        server.await.expect("server");
    }

    #[test]
    fn resolve_live_model_prefers_explicit_then_override_then_dynamic_then_fallback() {
        let dyn_models = vec![
            "gemini-4-neon".to_owned(),
            "gemini-5-live-preview".to_owned(),
        ];
        assert_eq!(
            resolve_live_model(true, Some("custom-live-9"), Some("cfg-live"), &dyn_models),
            "custom-live-9"
        );
        assert_eq!(
            resolve_live_model(true, None, Some("cfg-live"), &dyn_models),
            "cfg-live"
        );
        assert_eq!(
            resolve_live_model(false, None, None, &dyn_models),
            "gemini-5-live-preview"
        );
        assert_eq!(
            resolve_live_model(true, None, None, &["gemini-4-neon".to_owned()]),
            DEFAULT_VERTEX_LIVE_MODEL
        );
    }

    #[test]
    fn automatic_mode_never_picks_a_transcription_model() {
        // The order in which Google returns them.
        let mut ids: Vec<String> = [
            "gemini-3.5-transcribe-live",
            "gemini-2.5-flash-native-audio-latest",
            "gemini-3.1-flash-live-preview",
            "gemini-3.8-live",
            "gemini-3.8-live-extended-thinking",
            "gemini-4-live",
            "gemini-robotics-er-2-streaming-preview",
            "gemini-4-live-translate",
            "gemini-transcribe-live-1",
            "gemini-live-duplex-1",
            "gemini-live-1",
        ]
        .map(ToOwned::to_owned)
        .to_vec();
        ids.retain(|m| is_live_conversation_model(m));
        sort_live_models(&mut ids);
        assert_eq!(
            ids,
            [
                "gemini-live-1",
                "gemini-4-live",
                "gemini-3.8-live",
                "gemini-2.5-flash-native-audio-latest",
                "gemini-live-duplex-1",
                "gemini-3.8-live-extended-thinking",
                "gemini-3.1-flash-live-preview",
            ]
        );
    }

    /// The server drops the connection after handing out a handle: the
    /// session continues on a second one and callers see no gap.
    #[tokio::test]
    async fn dropped_connection_is_resumed_with_the_last_handle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let mut setups = Vec::new();
            for round in 0..2 {
                let (tcp, _) = listener.accept().await.expect("accept");
                let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("ws");
                let setup = ws.next().await.expect("setup").expect("frame");
                setups.push(live_frame(&setup).expect("json"));
                let mut frames = vec![serde_json::json!({ "setupComplete": {} })];
                if round == 0 {
                    frames.push(serde_json::json!({
                        "sessionResumptionUpdate": { "newHandle": "h-1", "resumable": true }
                    }));
                }
                for f in frames {
                    ws.send(WsMessage::Text(f.to_string().into()))
                        .await
                        .expect("send");
                }
                if round == 1 {
                    let got = ws.next().await.expect("text").expect("frame");
                    setups.push(live_frame(&got).expect("json"));
                }
            }
            setups
        });
        let mut session = GeminiLiveSession::connect(GeminiLiveConfig {
            backend: GeminiLiveBackend::GeminiApi {
                api_key: "test".into(),
            },
            model: DEFAULT_GEMINI_API_LIVE_MODEL.into(),
            voice: "Puck".into(),
            system_instruction: String::new(),
            vad_start_sensitivity: VadSensitivity::High,
            vad_end_sensitivity: VadSensitivity::High,
            vad_silence_duration_ms: 450,
            enable_input_transcription: true,
            enable_output_transcription: true,
            tools: vec![],
            ws_url_override: Some(format!("ws://{addr}")),
        })
        .await
        .expect("connect");
        for want in [
            LiveServerEvent::SetupComplete,
            LiveServerEvent::ResumptionHandle("h-1".into()),
        ] {
            assert_eq!(
                session.events.recv().await.expect("event").expect("ok"),
                want
            );
        }
        session
            .sender
            .send_text("still here", true)
            .await
            .expect("send");
        // A frame written into the dying connection may be lost.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = session.sender.send_text("still here", true).await;
        let setups = server.await.expect("server");
        assert!(setups[0]["setup"]["contextWindowCompression"]["slidingWindow"].is_object());
        assert!(setups[0]["setup"]["sessionResumption"]["handle"].is_null());
        assert_eq!(setups[1]["setup"]["sessionResumption"]["handle"], "h-1");
        assert_eq!(
            setups[2]["clientContent"]["turns"][0]["parts"][0]["text"],
            "still here"
        );
    }
}
