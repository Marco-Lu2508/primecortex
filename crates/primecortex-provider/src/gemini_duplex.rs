//! Gemini Live Duplex over Google's Live Interactions API, as a
//! [`LiveSession`].
//!
//! Differences to `BidiGenerateContent` that are handled here:
//! - A session is created over HTTP first and then connected to; the same
//!   id continues it after the server closes a connection.
//! - The model only advances on an unbroken stream of audio. Silence is
//!   sent whenever the microphone gives nothing.
//! - Speech arrives faster than it is spoken and there is no signal for
//!   interruptions. Silence between words is dropped while the player is
//!   behind, so it does not fall further back.
//! - It accepts no text after the start. Results of background tasks go
//!   into the answer of the call that started them, or are asked for.

use crate::gemini_live::{LiveServerEvent, LiveToolResponseItem};
use crate::live_session::{LiveCommand, LiveSender, LiveSession, decode_pcm16, encode_pcm16};
use crate::wire_names::{WireNames, wire_name};
use crate::{ToolCallRequest, parse_tool_arguments};
use futures::{SinkExt as _, StreamExt as _};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

const GOOGLE: &str = "https://generativelanguage.googleapis.com";
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RECONNECTS: u32 = 3;
/// Length of one piece of silence, and how often it is checked for.
const TICK: Duration = Duration::from_millis(100);
const SILENT_TICK: [i16; 1600] = [0; 1600];
/// How far the player may be behind before silence is dropped.
const MAX_LEAD: Duration = Duration::from_millis(250);
/// Samples below this are silence (of 32768).
const QUIET: u16 = 160;
/// Google: a tool that takes longer than about 20 seconds makes the model
/// invent results.
const HOLD: Duration = Duration::from_secs(14);
const RULES: &str = "Background tasks: a result that is ready soon arrives as the answer of \
    `live__run_task`. Otherwise the answer says that the task is still running; then call \
    `live__task_status` before you say anything about the result, and never guess it.";

/// Whether `model` needs this protocol.
#[must_use]
pub fn is_duplex_model(model: &str) -> bool {
    let low = model.to_ascii_lowercase();
    low.contains("gemini") && low.contains("duplex")
}

#[derive(Clone)]
pub struct GeminiDuplexConfig {
    pub api_key: String,
    pub model: String,
    pub voice: String,
    pub system_instruction: String,
    pub tools: Vec<ToolDefinition>,
    /// Address of a test server (`http://127.0.0.1:port`).
    pub base_override: Option<String>,
}

impl GeminiDuplexConfig {
    fn base(&self) -> &str {
        self.base_override
            .as_deref()
            .unwrap_or(GOOGLE)
            .trim_end_matches('/')
    }

    /// Body of `POST /v1beta/interactions`.
    fn create_body(&self, with_voice: bool) -> Value {
        let model = self.model.trim();
        let mut declared = crate::gemini_schema::function_declarations(&self.tools);
        for tool in &mut declared {
            let name = wire_name(tool["name"].as_str().unwrap_or_default());
            tool["type"] = json!("function");
            tool["name"] = json!(name);
            // This API has the types of JSON Schema.
            lowercase_types(&mut tool["parameters"]);
            if tool["parameters"].is_null() {
                tool["parameters"] = json!({ "type": "object", "properties": {} });
            }
        }
        let mut generation = json!({
            // "minimal" is refused; tasks go to the agent anyway.
            "thinking_level": "low",
            "audio_config": { "input_stream": "audio/pcm;rate=16000" },
        });
        if with_voice && !self.voice.trim().is_empty() {
            generation["speech_config"] = json!([{ "voice": self.voice.trim() }]);
        }
        json!({
            "model": model.strip_prefix("models/").unwrap_or(model),
            "store": false,
            "system_instruction": format!("{}\n\n{RULES}", self.system_instruction),
            "tools": declared,
            "generation_config": generation,
        })
    }
}

fn lowercase_types(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            if let Some(Value::String(t)) = map.get_mut("type") {
                *t = t.to_ascii_lowercase();
            }
            map.values_mut().for_each(lowercase_types);
        }
        Value::Array(list) => list.iter_mut().for_each(lowercase_types),
        _ => {}
    }
}

fn failed(what: impl std::fmt::Display) -> PrimeCortexError {
    PrimeCortexError::Provider(format!("Gemini Live Duplex: {what}"))
}

/// Create the session and return its id.
async fn create(cfg: &GeminiDuplexConfig) -> Result<String> {
    let client = crate::http_client::http_client_with_request_timeout(Some(IO_TIMEOUT))?;
    let mut with_voice = true;
    loop {
        let resp = client
            .post(format!("{}/v1beta/interactions", cfg.base()))
            .header("x-goog-api-key", cfg.api_key.trim())
            .json(&cfg.create_body(with_voice))
            .send()
            .await
            .map_err(|e| failed(e.without_url()))?;
        let status = resp.status();
        let body = crate::http_client::read_body_prefix(resp, 64 * 1024).await;
        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
        if status.is_success() {
            return body["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(ToOwned::to_owned)
                .ok_or_else(|| failed("the answer has no session id"));
        }
        let error = body.get(0).unwrap_or(&body);
        let why = error["error"]["message"].as_str().unwrap_or("no reason");
        // The voices differ between Google's models: use its own then.
        if with_voice && status.as_u16() == 400 && why.to_ascii_lowercase().contains("voice") {
            with_voice = false;
            continue;
        }
        return Err(failed(format!("HTTP {}: {why}", status.as_u16())));
    }
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Connect to the session `id`, new or continued.
async fn open(cfg: &GeminiDuplexConfig, id: &str) -> Result<Socket> {
    crate::tls::choose_tls();
    let url = format!(
        "{}/v1beta/interactions/live",
        cfg.base().replacen("http", "ws", 1)
    );
    let mut req = url.into_client_request().map_err(failed)?;
    let key = cfg
        .api_key
        .trim()
        .parse()
        .map_err(|_| failed("the API key contains invalid characters"))?;
    req.headers_mut().insert("x-goog-api-key", key);
    let connect = async {
        let (mut ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(failed)?;
        send(
            &mut ws,
            &json!({ "event_type": "interaction.connect", "id": id }),
        )
        .await
        .map_err(failed)?;
        Ok(ws)
    };
    tokio::time::timeout(IO_TIMEOUT, connect)
        .await
        .map_err(|_| failed("no answer within 30 seconds"))?
}

async fn send(ws: &mut Socket, event: &Value) -> std::result::Result<(), String> {
    ws.send(WsMessage::Text(event.to_string().into()))
        .await
        .map_err(|e| e.to_string())
}

fn audio_event(samples_b64: &str) -> Value {
    json!({ "event_type": "input.audio.append", "data": samples_b64 })
}

fn samples_time(samples: usize, rate: u64) -> Duration {
    Duration::from_micros(samples as u64 * 1_000_000 / rate)
}

enum Server {
    Events(Vec<LiveServerEvent>),
    /// The connection ends soon; the session goes on.
    Reconnect,
    Ended,
    Failed(String),
}

/// What has to be remembered between two messages.
struct Duplex {
    names: WireNames,
    /// Until when the server has audio.
    fed: Instant,
    /// Until when the player has audio.
    played: Instant,
    /// Speaker by transcript.
    speakers: HashMap<String, bool>,
    /// Answers that wait for the result of their task.
    held: Vec<(Instant, LiveToolResponseItem)>,
    /// Usage reported so far; the server sends totals.
    counted: (u64, u64),
    connected: bool,
}

impl Duplex {
    fn new(cfg: &GeminiDuplexConfig) -> Self {
        let now = Instant::now();
        Self {
            names: WireNames::new(cfg.tools.iter().map(|t| t.name.as_str())),
            fed: now,
            played: now,
            speakers: HashMap::new(),
            held: Vec::new(),
            counted: (0, 0),
            connected: false,
        }
    }

    /// Silence that is due, and answers that cannot wait any longer.
    fn tick(&mut self, now: Instant) -> Vec<Value> {
        let mut out = Vec::new();
        // A long stall is not made up for.
        self.fed = self.fed.max(now.checked_sub(TICK * 2).unwrap_or(now));
        while self.fed + TICK / 2 <= now {
            out.push(audio_event(&encode_pcm16(&SILENT_TICK)));
            self.fed += TICK;
        }
        let (due, waiting) = std::mem::take(&mut self.held)
            .into_iter()
            .partition::<Vec<_>, _>(|(until, _)| *until <= now);
        self.held = waiting;
        out.extend(due.iter().map(|(_, item)| Self::answer(item)));
        out
    }

    fn answer(item: &LiveToolResponseItem) -> Value {
        json!({
            "event_type": "function_result",
            "call_id": item.id,
            "name": wire_name(&item.name),
            "is_error": item.response.get("error").is_some_and(|e| !e.is_null()),
            "result": item.response,
        })
    }

    fn command(
        &mut self,
        command: LiveCommand,
        now: Instant,
    ) -> (Vec<Value>, Vec<LiveServerEvent>) {
        match command {
            LiveCommand::Audio(b64) => {
                let Some(samples) = decode_pcm16(&b64).filter(|s| !s.is_empty()) else {
                    return Default::default();
                };
                self.fed = self.fed.max(now) + samples_time(samples.len(), 16_000);
                (vec![audio_event(&b64)], vec![])
            }
            LiveCommand::Frame(b64) => (
                vec![json!({
                    "event_type": "input.video.append",
                    "mime_type": "image/jpeg",
                    "data": b64,
                })],
                vec![],
            ),
            LiveCommand::Text(_) => (
                vec![],
                vec![LiveServerEvent::Notice(
                    "Gemini Live Duplex only understands speech. Say it, or choose another live \
                     model to type."
                        .to_owned(),
                )],
            ),
            LiveCommand::Note(text) => {
                let task = |item: &LiveToolResponseItem| {
                    let id = item.response["task_id"].as_str();
                    id.is_some_and(|id| !id.is_empty() && text.contains(id))
                };
                let Some(at) = self.held.iter().position(|(_, item)| task(item)) else {
                    return Default::default(); // `live.task_status` has it.
                };
                let (_, mut item) = self.held.remove(at);
                item.response["status"] = json!("finished");
                item.response["message"] = json!(text);
                (vec![Self::answer(&item)], vec![])
            }
            LiveCommand::ToolResponses(items) => {
                let mut out = Vec::new();
                for mut item in items {
                    if item.name == "live.run_task" && item.response["task_id"].is_string() {
                        item.response["message"] =
                            json!("Still running. Call live__task_status to get the result.");
                        self.held.push((now + HOLD, item));
                    } else {
                        out.push(Self::answer(&item));
                    }
                }
                (out, vec![])
            }
        }
    }

    /// Whether the player gets this piece.
    fn plays(&mut self, b64: &str, now: Instant) -> bool {
        let Some(samples) = decode_pcm16(b64).filter(|s| !s.is_empty()) else {
            return false;
        };
        let from = self.played.max(now);
        if from - now > MAX_LEAD && samples.iter().all(|s| s.unsigned_abs() < QUIET) {
            return false;
        }
        self.played = from + samples_time(samples.len(), 24_000);
        true
    }

    fn server(&mut self, v: &Value, now: Instant) -> Server {
        let text = |key: &str| v[key].as_str().unwrap_or_default().to_owned();
        let mut out = Vec::new();
        match v["event_type"].as_str().unwrap_or_default() {
            "interaction.connected" => {
                self.connected = true;
                out.push(LiveServerEvent::SetupComplete);
            }
            "interaction.requires_reconnection" => return Server::Reconnect,
            "interaction.completed" | "interaction.cancelled" | "interaction.canceled" => {
                return Server::Ended;
            }
            "error" => {
                let why = v["error"]["message"].as_str().or(v["message"].as_str());
                let why = why.unwrap_or("unknown error").to_owned();
                if !self.connected {
                    return Server::Failed(why);
                }
                // The server closes the connection when it cannot go on.
                out.push(LiveServerEvent::Notice(why));
            }
            "output.audio.append" => {
                let data = text("data");
                if self.plays(&data, now) {
                    out.push(LiveServerEvent::AudioChunk {
                        mime_type: "audio/pcm;rate=24000".to_owned(),
                        data_base64: data,
                    });
                }
            }
            "output.transcript.start" => {
                let user = v["source"].as_str() == Some("user");
                self.speakers.insert(text("transcript_id"), user);
            }
            "output.transcript.delta" => {
                let words = text("text");
                // Interim text is sent again when it is final.
                if v["transcription_type"].as_str() != Some("interim") && !words.is_empty() {
                    out.push(match self.speakers.get(&text("transcript_id")) {
                        Some(true) => LiveServerEvent::InputTranscript(words),
                        _ => LiveServerEvent::OutputTranscript(words),
                    });
                }
            }
            "output.transcript.stop" => {
                if self.speakers.remove(&text("transcript_id")) == Some(false) {
                    out.push(LiveServerEvent::TurnComplete);
                }
            }
            "function_call" => {
                let arguments = match v.get("arguments") {
                    Some(Value::String(raw)) => parse_tool_arguments(raw),
                    Some(args @ Value::Object(_)) => args.clone(),
                    _ => json!({}),
                };
                out.push(LiveServerEvent::ToolCall(vec![ToolCallRequest {
                    id: text("call_id"),
                    name: self.names.original(&text("name")),
                    arguments,
                }]));
            }
            "interaction.status_update" => {
                if v["status"].as_str() == Some("failed") {
                    return Server::Failed("the session failed".to_owned());
                }
                out.extend(self.usage(&v["usage"]));
            }
            _ => {} // Echoes of the input and other information.
        }
        Server::Events(out)
    }

    /// New tokens since the last report. The model is billed by the
    /// minute; tokens are only reported by some accounts.
    fn usage(&mut self, usage: &Value) -> Option<LiveServerEvent> {
        let total = |key: &str| usage[key].as_u64().unwrap_or(0);
        let now = (
            total("total_input_tokens"),
            total("total_output_tokens") + total("total_thought_tokens"),
        );
        let new = (
            now.0.saturating_sub(self.counted.0),
            now.1.saturating_sub(self.counted.1),
        );
        if new == (0, 0) {
            return None;
        }
        self.counted = now;
        Some(LiveServerEvent::Usage {
            prompt_tokens: Some(new.0),
            completion_tokens: Some(new.1),
            cached_tokens: None,
            total_tokens: Some(new.0 + new.1),
        })
    }
}

/// Open a session. It continues by itself when the server closes a
/// connection.
pub async fn connect_gemini_duplex(cfg: GeminiDuplexConfig) -> Result<LiveSession> {
    let id = create(&cfg).await?;
    let ws = open(&cfg, &id).await?;
    let (tx, rx) = mpsc::channel(64);
    let (ev_tx, ev_rx) = mpsc::channel(128);
    tokio::spawn(run(cfg, id, ws, rx, ev_tx));
    Ok(LiveSession {
        sender: LiveSender::Commands(tx),
        events: ev_rx,
    })
}

async fn run(
    cfg: GeminiDuplexConfig,
    id: String,
    mut ws: Socket,
    mut commands: mpsc::Receiver<LiveCommand>,
    events: mpsc::Sender<Result<LiveServerEvent>>,
) {
    let mut state = Duplex::new(&cfg);
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Connected now; connected at least once.
    let (mut ready, mut announced) = (false, false);
    let mut reconnects = 0;
    loop {
        let mut lost: Option<String> = None;
        let mut out = Vec::new();
        let mut news = Vec::new();
        tokio::select! {
            () = events.closed() => break,
            _ = ticks.tick(), if ready => out = state.tick(Instant::now()),
            command = commands.recv(), if ready => match command {
                None => break,
                Some(c) => (out, news) = state.command(c, Instant::now()),
            },
            message = ws.next() => {
                let event: Option<Value> = match message {
                    Some(Ok(WsMessage::Text(t))) => serde_json::from_str(&t).ok(),
                    Some(Ok(WsMessage::Binary(b))) => serde_json::from_slice(&b).ok(),
                    Some(Ok(WsMessage::Close(frame))) => {
                        let why = frame.map(|f| f.reason.to_string()).filter(|r| !r.is_empty());
                        lost = Some(why.unwrap_or_else(|| "the server closed the connection".into()));
                        None
                    }
                    Some(Ok(_)) => None,
                    Some(Err(e)) => { lost = Some(e.to_string()); None }
                    None => { lost = Some("the connection was lost".into()); None }
                };
                match event.map(|v| state.server(&v, Instant::now())) {
                    Some(Server::Events(e)) => news = e,
                    Some(Server::Reconnect) => lost = Some("the server is restarting".into()),
                    Some(Server::Ended) => return,
                    Some(Server::Failed(e)) => {
                        let _ = events.send(Err(failed(e))).await;
                        break;
                    }
                    None => {}
                }
            }
        }
        for ev in news {
            if ev == LiveServerEvent::SetupComplete {
                ready = true;
                reconnects = 0;
                state.fed = Instant::now();
                if std::mem::replace(&mut announced, true) {
                    continue; // The caller must not notice.
                }
            }
            if events.send(Ok(ev)).await.is_err() {
                break;
            }
        }
        for event in out {
            if let Err(e) = send(&mut ws, &event).await {
                lost = Some(e);
                break;
            }
        }
        let Some(why) = lost else { continue };
        ready = false;
        let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(None)).await;
        let mut next = Err(failed(why));
        while announced && next.is_err() && reconnects < MAX_RECONNECTS {
            reconnects += 1;
            // Only one connection at a time is allowed.
            tokio::time::sleep(Duration::from_millis(300)).await;
            next = open(&cfg, &id).await;
        }
        match next {
            Ok(fresh) => ws = fresh,
            Err(e) => {
                let _ = events.send(Err(e)).await;
                return;
            }
        }
    }
    // Billed by the minute: end it now instead of after a timeout.
    let _ = send(&mut ws, &json!({ "event_type": "interaction.complete" })).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.close(None)).await;
}

#[cfg(test)]
#[path = "gemini_duplex_tests.rs"]
mod tests;
