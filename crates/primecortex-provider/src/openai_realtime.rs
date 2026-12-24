//! OpenAI Realtime sessions (GA protocol) as a [`LiveSession`].
//!
//! Differences to Gemini that are handled here:
//! - Audio input is 24 kHz.
//! - There is no video input. Pictures are conversation items, so only
//!   the newest one is kept, and it is added when the model is about to
//!   answer: the user starts to speak, writes, or a tool has finished.
//! - The client asks for responses, one at a time.
//! - Tool names may not contain dots.

use crate::airgap::AirGapPolicy;
use crate::gemini_live::{LiveServerEvent, LiveToolResponseItem};
use crate::live_session::{LiveCommand, LiveSender, LiveSession, decode_pcm16, encode_pcm16};
use crate::wire_names::{WireNames, wire_name};
use crate::{ToolCallRequest, parse_tool_arguments};
use futures::{SinkExt as _, StreamExt as _};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

/// Default OpenAI Realtime WebSocket base endpoint.
pub const DEFAULT_OPENAI_REALTIME_BASE: &str = "wss://api.openai.com/v1/realtime";
/// Used when neither the user nor the catalog names a model.
pub const DEFAULT_OPENAI_REALTIME_MODEL: &str = "gpt-realtime-2.1";
pub const OPENAI_REALTIME_VOICES: &[&str] = &[
    "marin", "cedar", "alloy", "ash", "ballad", "coral", "echo", "sage", "shimmer", "verse",
];
const TRANSCRIPTION_EVENT: &str = "pc_transcription";
const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Lines carried over when a session has to be replaced.
const RECAP_LINES: usize = 24;
const MAX_RECONNECTS: u32 = 3;

/// Whether `id` is a speech-to-speech model of the Realtime API.
#[must_use]
pub fn is_openai_realtime_model(id: &str) -> bool {
    let id = id.trim().to_ascii_lowercase();
    id.contains("gpt-realtime") && !id.contains("translate") && !id.contains("whisper")
}

/// `wanted` when this API has it, else the default voice.
#[must_use]
pub fn realtime_voice(wanted: &str) -> &'static str {
    OPENAI_REALTIME_VOICES
        .iter()
        .find(|v| v.eq_ignore_ascii_case(wanted.trim()))
        .unwrap_or(&OPENAI_REALTIME_VOICES[0])
}

#[derive(Clone)]
pub struct OpenAiRealtimeConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub voice: String,
    pub system_instruction: String,
    pub silence_ms: u32,
    pub tools: Vec<ToolDefinition>,
    pub airgap: AirGapPolicy,
}

impl std::fmt::Debug for OpenAiRealtimeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiRealtimeConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// Build a validated OpenAI Realtime WebSocket URL (`wss://...?model=...`).
pub fn build_realtime_ws_url(base: &str, model: &str, airgap: AirGapPolicy) -> Result<String> {
    let trimmed = base.trim().trim_end_matches('/');
    let m = model.trim();
    if m.is_empty() {
        return Err(PrimeCortexError::Provider(
            "realtime model must not be empty".into(),
        ));
    }
    let url = reqwest::Url::parse(trimmed)
        .map_err(|e| PrimeCortexError::Provider(format!("invalid realtime base URL: {e}")))?;
    if !matches!(url.scheme(), "wss" | "ws") {
        return Err(PrimeCortexError::Provider(
            "realtime URL must use ws:// or wss://".into(),
        ));
    }
    // Enforce AirGapPolicy on the equivalent http(s) origin.
    airgap.check_outbound_url(&trimmed.replacen("ws", "http", 1))?;
    let mut out = url;
    out.query_pairs_mut().append_pair("model", m);
    Ok(out.to_string())
}

/// The main settings, then transcription on its own: an account without
/// the transcription model must not lose the whole session.
fn setup_events(cfg: &OpenAiRealtimeConfig) -> [Value; 2] {
    let tools: Vec<Value> = cfg
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function", "name": wire_name(&t.name),
                "description": t.description, "parameters": t.parameters,
            })
        })
        .collect();
    let voice = realtime_voice(&cfg.voice);
    let format = json!({ "type": "audio/pcm", "rate": 24_000 });
    [
        json!({ "type": "session.update", "session": {
            "type": "realtime",
            "output_modalities": ["audio"],
            "instructions": cfg.system_instruction,
            "tools": tools,
            "tool_choice": "auto",
            "audio": {
                "input": {
                    "format": format,
                    "turn_detection": {
                        "type": "server_vad",
                        "silence_duration_ms": cfg.silence_ms.clamp(200, 3_000),
                        "create_response": true,
                        "interrupt_response": true,
                    },
                },
                "output": { "format": format, "voice": voice },
            },
        }}),
        json!({ "type": "session.update", "event_id": TRANSCRIPTION_EVENT, "session": {
            "type": "realtime",
            "audio": { "input": { "transcription": { "model": "gpt-live-transcribe" } } },
        }}),
    ]
}

/// 16 kHz to 24 kHz by linear interpolation across chunk borders.
#[derive(Default)]
struct Upsampler {
    last: i16,
}

impl Upsampler {
    fn run(&mut self, input: &[i16]) -> Vec<i16> {
        // Three output samples for two input samples.
        let mut out = Vec::with_capacity(input.len() * 3 / 2 + 1);
        for pair in input.chunks(2) {
            let (p, a) = (i32::from(self.last), i32::from(pair[0]));
            let b = pair.get(1).map_or(a, |b| i32::from(*b));
            for v in [p + (a - p) * 2 / 3, a + (b - a) / 3, b] {
                out.push(v as i16);
            }
            self.last = b as i16;
        }
        out
    }
}

/// Audio of the reply that is being played.
struct Playing {
    item_id: String,
    since: Instant,
    sent_ms: u64,
}

/// Protocol state; no I/O, so every rule can be tested.
struct Realtime {
    names: WireNames,
    ready: bool,
    /// Newest picture not yet shown to the model.
    frame: Option<String>,
    shown_frame: Option<String>,
    frame_count: u64,
    /// The server is producing a response.
    active: bool,
    /// Ask for a response as soon as that is allowed.
    wanted: bool,
    open_calls: HashSet<String>,
    playing: Option<Playing>,
    upsampler: Upsampler,
    said: String,
    recap: VecDeque<String>,
}

impl Realtime {
    fn new(cfg: &OpenAiRealtimeConfig) -> Self {
        Self {
            names: WireNames::new(cfg.tools.iter().map(|t| t.name.as_str())),
            ready: false,
            frame: None,
            shown_frame: None,
            frame_count: 0,
            active: false,
            wanted: false,
            open_calls: HashSet::new(),
            playing: None,
            upsampler: Upsampler::default(),
            said: String::new(),
            recap: VecDeque::new(),
        }
    }

    /// Forget what belonged to the lost connection.
    fn reconnected(&mut self) {
        self.ready = false;
        self.shown_frame = None;
        self.active = false;
        self.wanted = false;
        self.open_calls.clear();
        self.playing = None;
    }

    fn remember(&mut self, who: &str, text: &str) {
        let text = text.trim();
        if !text.is_empty() {
            self.recap.push_back(format!("{who}: {text}"));
            if self.recap.len() > RECAP_LINES {
                self.recap.pop_front();
            }
        }
    }

    /// Earlier conversation for a replacement session.
    fn recap_event(&self) -> Option<Value> {
        if self.recap.is_empty() {
            return None;
        }
        let lines: Vec<&str> = self.recap.iter().map(String::as_str).collect();
        Some(user_item(json!({
            "type": "input_text",
            "text": format!(
                "[The connection was renewed. The conversation so far, for context only:]\n{}",
                lines.join("\n")
            ),
        })))
    }

    fn show_frame(&mut self, out: &mut Vec<Value>) {
        let Some(jpeg) = self.frame.take() else {
            return;
        };
        if let Some(old) = self.shown_frame.take() {
            out.push(json!({ "type": "conversation.item.delete", "item_id": old }));
        }
        self.frame_count += 1;
        let id = format!("pcframe{}", self.frame_count);
        let mut item = user_item(json!({
            "type": "input_image", "image_url": format!("data:image/jpeg;base64,{jpeg}"),
        }));
        item["item"]["id"] = json!(id);
        out.push(item);
        self.shown_frame = Some(id);
    }

    fn request_response(&mut self, out: &mut Vec<Value>) {
        if self.active || !self.open_calls.is_empty() {
            self.wanted = true;
        } else {
            self.wanted = false;
            self.active = true;
            out.push(json!({ "type": "response.create" }));
        }
    }

    /// Cut the reply where the user stopped listening.
    fn truncate(&mut self, out: &mut Vec<Value>) {
        if let Some(p) = self.playing.take() {
            let heard = (p.since.elapsed().as_millis() as u64).min(p.sent_ms);
            if heard < p.sent_ms {
                out.push(json!({
                    "type": "conversation.item.truncate", "item_id": p.item_id,
                    "content_index": 0, "audio_end_ms": heard,
                }));
            }
        }
    }

    fn command(&mut self, command: LiveCommand) -> (Vec<Value>, Vec<LiveServerEvent>) {
        let (mut out, mut events) = (Vec::new(), Vec::new());
        match command {
            LiveCommand::Audio(b64) => {
                if let Some(samples) = decode_pcm16(&b64) {
                    out.push(json!({
                        "type": "input_audio_buffer.append",
                        "audio": encode_pcm16(&self.upsampler.run(&samples)),
                    }));
                }
            }
            LiveCommand::Frame(b64) => self.frame = Some(b64),
            LiveCommand::Text(text) => {
                self.remember("User", &text);
                if self.active {
                    out.push(json!({ "type": "response.cancel" }));
                }
                if self.active || self.playing.is_some() || !self.open_calls.is_empty() {
                    events.push(LiveServerEvent::Interrupted);
                }
                self.truncate(&mut out);
                self.show_frame(&mut out);
                out.push(user_item(json!({ "type": "input_text", "text": text })));
                self.request_response(&mut out);
            }
            LiveCommand::Note(text) => {
                out.push(user_item(json!({ "type": "input_text", "text": text })));
                self.request_response(&mut out);
            }
            LiveCommand::ToolResponses(items) => {
                for LiveToolResponseItem { id, response, .. } in items {
                    // Calls of a lost connection have nobody waiting.
                    if self.open_calls.remove(&id) {
                        out.push(json!({ "type": "conversation.item.create", "item": {
                            "type": "function_call_output", "call_id": id,
                            "output": response.to_string(),
                        }}));
                    }
                }
                if !out.is_empty() {
                    if self.open_calls.is_empty() {
                        self.show_frame(&mut out);
                    }
                    self.request_response(&mut out);
                }
            }
        }
        (out, events)
    }

    fn server(&mut self, v: &Value) -> (Vec<Value>, Vec<Result<LiveServerEvent>>) {
        let (mut out, mut events) = (Vec::new(), Vec::new());
        let text = |key: &str| v[key].as_str().unwrap_or_default().to_owned();
        match v["type"].as_str().unwrap_or_default() {
            "session.updated" if !self.ready => {
                self.ready = true;
                events.push(Ok(LiveServerEvent::SetupComplete));
            }
            "input_audio_buffer.speech_started" => {
                if self.active || self.playing.is_some() || !self.open_calls.is_empty() {
                    events.push(Ok(LiveServerEvent::Interrupted));
                }
                self.truncate(&mut out);
                self.show_frame(&mut out);
            }
            "response.created" => self.active = true,
            "response.output_audio.delta" => {
                let data = text("delta");
                // Base64 of PCM16 at 24 kHz: 48 bytes per millisecond.
                let ms = data.len() as u64 * 3 / 4 / 48;
                let item_id = text("item_id");
                match &mut self.playing {
                    Some(p) if p.item_id == item_id => p.sent_ms += ms,
                    other => {
                        *other = Some(Playing {
                            item_id,
                            since: Instant::now(),
                            sent_ms: ms,
                        });
                    }
                }
                events.push(Ok(LiveServerEvent::AudioChunk {
                    mime_type: "audio/pcm;rate=24000".into(),
                    data_base64: data,
                }));
            }
            "response.output_audio_transcript.delta" => {
                self.said.push_str(&text("delta"));
                events.push(Ok(LiveServerEvent::OutputTranscript(text("delta"))));
            }
            "response.output_text.delta" => {
                events.push(Ok(LiveServerEvent::TextDelta(text("delta"))));
            }
            "conversation.item.input_audio_transcription.completed" => {
                let said = text("transcript");
                self.remember("User", &said);
                if !said.trim().is_empty() {
                    events.push(Ok(LiveServerEvent::InputTranscript(said)));
                }
            }
            "response.done" => self.response_done(&v["response"], &mut out, &mut events),
            "error" => self.error(v, &mut out, &mut events),
            _ => {}
        }
        (out, events)
    }

    fn response_done(
        &mut self,
        response: &Value,
        out: &mut Vec<Value>,
        events: &mut Vec<Result<LiveServerEvent>>,
    ) {
        self.active = false;
        let said = std::mem::take(&mut self.said);
        self.remember("Assistant", &said);
        let usage = &response["usage"];
        if usage.is_object() {
            events.push(Ok(LiveServerEvent::Usage {
                prompt_tokens: usage["input_tokens"].as_u64(),
                completion_tokens: usage["output_tokens"].as_u64(),
                cached_tokens: usage["input_token_details"]["cached_tokens"].as_u64(),
                total_tokens: usage["total_tokens"].as_u64(),
            }));
        }
        let status = response["status"].as_str().unwrap_or("completed");
        if status == "failed" {
            let why = response["status_details"]["error"]["message"]
                .as_str()
                .unwrap_or("the model could not answer");
            events.push(Ok(LiveServerEvent::Notice(why.to_owned())));
        }
        let calls: Vec<ToolCallRequest> = response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["type"] == "function_call" && status == "completed")
            .filter_map(|i| {
                let wire = i["name"].as_str()?;
                Some(ToolCallRequest {
                    id: i["call_id"].as_str()?.to_owned(),
                    name: self.names.original(wire),
                    arguments: parse_tool_arguments(i["arguments"].as_str().unwrap_or("")),
                })
            })
            .collect();
        if calls.is_empty() {
            if self.wanted {
                self.request_response(out);
            } else {
                events.push(Ok(LiveServerEvent::TurnComplete));
            }
        } else {
            self.open_calls.extend(calls.iter().map(|c| c.id.clone()));
            events.push(Ok(LiveServerEvent::ToolCall(calls)));
        }
    }

    fn error(
        &mut self,
        v: &Value,
        out: &mut Vec<Value>,
        events: &mut Vec<Result<LiveServerEvent>>,
    ) {
        let error = &v["error"];
        let code = error["code"].as_str().unwrap_or_default();
        let message = error["message"].as_str().unwrap_or("unknown error");
        if error["event_id"] == TRANSCRIPTION_EVENT {
            // Costs only the transcript of the user's own words.
            events.push(Ok(LiveServerEvent::Notice(format!(
                "no transcript of your speech: {message}"
            ))));
        } else if !self.ready {
            events.push(Err(PrimeCortexError::Provider(format!(
                "OpenAI Realtime: {message}"
            ))));
        } else if code == "conversation_already_has_active_response" {
            // Speech detection was faster; ask again when it is done.
            self.active = true;
            self.wanted = true;
        } else if code == "response_cancel_not_active" {
            self.active = false;
            if self.wanted {
                self.request_response(out);
            }
        } else if !code.starts_with("item_") {
            events.push(Ok(LiveServerEvent::Notice(message.to_owned())));
        }
    }
}

fn user_item(content: Value) -> Value {
    json!({ "type": "conversation.item.create", "item": {
        "type": "message", "role": "user", "content": [content],
    }})
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn open(cfg: &OpenAiRealtimeConfig) -> Result<Socket> {
    crate::tls::choose_tls();
    let failed = |e: String| PrimeCortexError::Provider(format!("OpenAI Realtime: {e}"));
    let url = build_realtime_ws_url(&cfg.base_url, &cfg.model, cfg.airgap)?;
    let mut req = url
        .into_client_request()
        .map_err(|e| failed(e.to_string()))?;
    let auth = format!("Bearer {}", cfg.api_key.trim())
        .parse()
        .map_err(|_| failed("the API key contains invalid characters".into()))?;
    req.headers_mut().insert("authorization", auth);
    let (mut ws, _) = tokio::time::timeout(IO_TIMEOUT, tokio_tungstenite::connect_async(req))
        .await
        .map_err(|_| failed("no answer within 30 seconds".into()))?
        .map_err(|e| failed(e.to_string()))?;
    for event in setup_events(cfg) {
        ws.send(WsMessage::Text(event.to_string().into()))
            .await
            .map_err(|e| failed(e.to_string()))?;
    }
    Ok(ws)
}

/// Open a session. It is replaced by a new one, with a summary of the
/// conversation, when the server ends it (at the latest after an hour).
pub async fn connect_openai_realtime(cfg: OpenAiRealtimeConfig) -> Result<LiveSession> {
    let ws = open(&cfg).await?;
    let (tx, rx) = mpsc::channel(64);
    let (ev_tx, ev_rx) = mpsc::channel(128);
    tokio::spawn(run(cfg, ws, rx, ev_tx));
    Ok(LiveSession {
        sender: LiveSender::Commands(tx),
        events: ev_rx,
    })
}

async fn run(
    cfg: OpenAiRealtimeConfig,
    mut ws: Socket,
    mut commands: mpsc::Receiver<LiveCommand>,
    events: mpsc::Sender<Result<LiveServerEvent>>,
) {
    let mut state = Realtime::new(&cfg);
    let mut reconnects = 0;
    let mut announced = false;
    loop {
        let mut lost: Option<String> = None;
        let (out, new_events) = tokio::select! {
            () = events.closed() => break,
            // Nothing is sent before the session has its settings.
            command = commands.recv(), if state.ready => match command {
                None => break,
                Some(c) => {
                    let (out, ev) = state.command(c);
                    (out, ev.into_iter().map(Ok).collect())
                }
            },
            message = ws.next() => match message {
                Some(Ok(WsMessage::Text(text))) => match serde_json::from_str(&text) {
                    Ok(v) => state.server(&v),
                    Err(_) => continue,
                },
                Some(Ok(WsMessage::Close(frame))) => {
                    lost = Some(frame.map_or_else(
                        || "the server closed the connection".to_owned(),
                        |f| f.reason.to_string(),
                    ));
                    (Vec::new(), Vec::new())
                }
                None => {
                    lost = Some("the connection was lost".to_owned());
                    (Vec::new(), Vec::new())
                }
                Some(Err(e)) => {
                    lost = Some(e.to_string());
                    (Vec::new(), Vec::new())
                }
                Some(Ok(_)) => continue,
            },
        };
        for ev in new_events {
            let fatal = ev.is_err();
            if matches!(ev, Ok(LiveServerEvent::SetupComplete)) {
                reconnects = 0;
                if std::mem::replace(&mut announced, true) {
                    // A replacement: the caller must not notice.
                    if let Some(recap) = state.recap_event() {
                        let _ = ws.send(WsMessage::Text(recap.to_string().into())).await;
                    }
                    continue;
                }
            }
            if events.send(ev).await.is_err() || fatal {
                let _ = ws.close(None).await;
                return;
            }
        }
        for event in out {
            if let Err(e) = ws.send(WsMessage::Text(event.to_string().into())).await {
                lost = Some(e.to_string());
                break;
            }
        }
        let Some(why) = lost else { continue };
        let was_ready = announced;
        if !state.open_calls.is_empty() {
            let _ = events.send(Ok(LiveServerEvent::Interrupted)).await;
        }
        state.reconnected();
        let mut next = Err(PrimeCortexError::Provider(format!(
            "OpenAI Realtime: {why}"
        )));
        while was_ready && next.is_err() && reconnects < MAX_RECONNECTS {
            reconnects += 1;
            next = open(&cfg).await;
            if next.is_err() {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        match next {
            Ok(fresh) => ws = fresh,
            Err(e) => {
                let _ = events.send(Err(e)).await;
                return;
            }
        }
    }
    let _ = ws.close(None).await;
}

#[cfg(test)]
#[path = "openai_realtime_tests.rs"]
mod tests;
