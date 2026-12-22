//! A live session on top of any chat model.
//!
//! The model gets the newest picture of the screen with every step and
//! answers with text and tool calls. It is slower than a real live
//! model, but every model that can see pictures and call tools works.
//! Speech is cut into utterances here and transcribed by the caller's
//! speech-to-text function.

use crate::gemini_live::{LiveServerEvent, LiveToolResponseItem};
use crate::live_session::{LiveCommand, LiveSender, LiveSession, decode_pcm16};
use crate::{CompletionRequest, Provider, ProviderEvent, ToolCallRequest};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role, ToolDefinition};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Steps for one request before the model has to report back.
const MAX_STEPS: usize = 60;
/// Older messages are dropped beyond this many.
const MAX_HISTORY: usize = 160;
const STEP_TIMEOUT: Duration = Duration::from_secs(120);

/// Turns a WAV recording into text.
pub type Transcribe = Arc<dyn Fn(Vec<u8>) -> BoxFuture<'static, Result<String>> + Send + Sync>;

pub struct StandardLiveConfig {
    pub provider: Arc<dyn Provider>,
    pub system_instruction: String,
    pub reasoning_effort: String,
    pub tools: Vec<ToolDefinition>,
    pub transcribe: Option<Transcribe>,
    pub silence_ms: u32,
    /// The session is useless without pictures, as desktop control is.
    pub needs_vision: bool,
}

/// Start a session; it is ready at once.
#[must_use]
pub fn start_standard_live(cfg: StandardLiveConfig) -> LiveSession {
    let (tx, rx) = mpsc::channel(64);
    let (ev_tx, ev_rx) = mpsc::channel(128);
    let worker = Worker {
        ears: Ears::new(cfg.silence_ms),
        cfg,
        commands: rx,
        events: ev_tx,
        history: Vec::new(),
        frame: None,
        blind: false,
        idle: true,
        notes: Vec::new(),
        heard: mpsc::channel(8),
    };
    tokio::spawn(worker.run());
    LiveSession {
        sender: LiveSender::Commands(tx),
        events: ev_rx,
    }
}

/// Finds utterances in the microphone signal by loudness.
struct Ears {
    recording: Vec<i16>,
    /// Audio from just before speech was detected.
    lead: Vec<i16>,
    noise: f32,
    loud_ms: u32,
    quiet_ms: u32,
    silence_ms: u32,
}

const RATE: usize = 16_000;
const MIN_SPEECH_MS: u32 = 200;
const MAX_UTTERANCE: usize = RATE * 45;

impl Ears {
    fn new(silence_ms: u32) -> Self {
        Self {
            recording: Vec::new(),
            lead: Vec::new(),
            noise: 120.0,
            loud_ms: 0,
            quiet_ms: 0,
            silence_ms: silence_ms.clamp(300, 3_000),
        }
    }

    /// Feed audio; returns a finished utterance.
    fn hear(&mut self, samples: &[i16]) -> Option<Vec<i16>> {
        if samples.is_empty() {
            return None;
        }
        let energy: f64 = samples.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
        let level = (energy / samples.len() as f64).sqrt() as f32;
        let ms = (samples.len() * 1000 / RATE) as u32;
        let loud = level > (self.noise * 3.0).max(350.0);
        if !loud && self.recording.is_empty() {
            self.noise = self.noise * 0.95 + level * 0.05;
        }
        if self.recording.is_empty() && !loud {
            self.lead.extend_from_slice(samples);
            let extra = self.lead.len().saturating_sub(RATE * 3 / 10);
            self.lead.drain(..extra);
            return None;
        }
        if self.recording.is_empty() {
            self.recording = std::mem::take(&mut self.lead);
        }
        self.recording.extend_from_slice(samples);
        if loud {
            self.loud_ms += ms;
            self.quiet_ms = 0;
        } else {
            self.quiet_ms += ms;
        }
        if self.quiet_ms < self.silence_ms && self.recording.len() < MAX_UTTERANCE {
            return None;
        }
        let spoken = self.loud_ms;
        (self.loud_ms, self.quiet_ms) = (0, 0);
        let recording = std::mem::take(&mut self.recording);
        // A click or a cough is not a request.
        (spoken >= MIN_SPEECH_MS).then_some(recording)
    }
}

fn wav(samples: &[i16]) -> Vec<u8> {
    let len = samples.len() as u32 * 2;
    let rate = RATE as u32;
    let mut out = Vec::with_capacity(44 + len as usize);
    out.extend(b"RIFF");
    out.extend((36 + len).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(rate.to_le_bytes());
    out.extend((rate * 2).to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(len.to_le_bytes());
    out.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
    out
}

struct Worker {
    cfg: StandardLiveConfig,
    commands: mpsc::Receiver<LiveCommand>,
    events: mpsc::Sender<Result<LiveServerEvent>>,
    history: Vec<Message>,
    frame: Option<String>,
    /// The model refused pictures.
    blind: bool,
    /// Waiting for a request, so notes may start one.
    idle: bool,
    notes: Vec<String>,
    ears: Ears,
    /// Finished transcriptions.
    heard: (mpsc::Sender<Result<String>>, mpsc::Receiver<Result<String>>),
}

/// What came in while waiting.
enum Input {
    Request(String),
    Responses(Vec<LiveToolResponseItem>),
    Closed,
}

impl Worker {
    async fn emit(&self, event: LiveServerEvent) {
        let _ = self.events.send(Ok(event)).await;
    }

    /// Next input that matters; pictures and audio are handled here.
    async fn next(&mut self) -> Input {
        loop {
            let command = tokio::select! {
                () = self.events.closed() => return Input::Closed,
                Some(text) = self.heard.1.recv() => match text {
                    Ok(text) if text.trim().is_empty() => continue,
                    Ok(text) => {
                        self.emit(LiveServerEvent::InputTranscript(text.clone())).await;
                        return Input::Request(text);
                    }
                    Err(e) => {
                        self.emit(LiveServerEvent::Notice(format!("speech recognition: {e}"))).await;
                        continue;
                    }
                },
                command = self.commands.recv() => command,
            };
            match command {
                None => return Input::Closed,
                Some(LiveCommand::Frame(b64)) => self.frame = Some(b64),
                Some(LiveCommand::Text(text)) => return Input::Request(text),
                Some(LiveCommand::Note(text)) if self.idle => return Input::Request(text),
                Some(LiveCommand::Note(text)) => self.notes.push(text),
                Some(LiveCommand::ToolResponses(items)) => return Input::Responses(items),
                Some(LiveCommand::Audio(b64)) => {
                    let Some(transcribe) = self.cfg.transcribe.clone() else {
                        continue;
                    };
                    let samples = decode_pcm16(&b64).unwrap_or_default();
                    if let Some(utterance) = self.ears.hear(&samples) {
                        let tx = self.heard.0.clone();
                        tokio::spawn(async move {
                            let _ = tx.send(transcribe(wav(&utterance)).await).await;
                        });
                    }
                }
            }
        }
    }

    async fn run(mut self) {
        self.emit(LiveServerEvent::SetupComplete).await;
        let mut pending: Option<String> = None;
        loop {
            let request = match pending.take() {
                Some(r) => r,
                None => match self.next().await {
                    Input::Request(r) => r,
                    Input::Responses(_) => continue,
                    Input::Closed => return,
                },
            };
            self.history.push(Message::user(request));
            self.trim();
            self.idle = false;
            let end = self.work().await;
            self.idle = true;
            match end {
                Input::Request(next) => pending = Some(next),
                Input::Closed => return,
                Input::Responses(_) => {
                    self.emit(LiveServerEvent::TurnComplete).await;
                    if !self.notes.is_empty() {
                        pending = Some(std::mem::take(&mut self.notes).join("\n\n"));
                    }
                }
            }
        }
    }

    /// Drop old messages, but never split a call from its result.
    fn trim(&mut self) {
        if self.history.len() <= MAX_HISTORY {
            return;
        }
        let from = self.history.len() - MAX_HISTORY / 2;
        let start = (from..self.history.len())
            .find(|i| self.history[*i].role == Role::User)
            .unwrap_or(self.history.len() - 1);
        self.history.drain(..start);
    }

    fn request(&self) -> CompletionRequest {
        let mut messages = self.history.clone();
        // Only ever the newest picture: old ones cost tokens and mislead.
        if let Some(jpeg) = self.frame.as_ref().filter(|_| !self.blind) {
            messages.push(Message::user_with_parts(vec![
                ContentPart::Text {
                    text: "[Current screen]".into(),
                },
                ContentPart::Media {
                    mime_type: "image/jpeg".into(),
                    data_base64: jpeg.clone(),
                    filename: Some("screen.jpg".into()),
                },
            ]));
        }
        CompletionRequest {
            system: self.cfg.system_instruction.clone(),
            messages,
            tools: self.cfg.tools.clone(),
            reasoning_effort: self.cfg.reasoning_effort.clone(),
            max_tokens: None,
            response_format: None,
        }
    }

    /// Work on the request until the model is done (`Responses`), the
    /// user says something new, or the session ends.
    async fn work(&mut self) -> Input {
        for _ in 0..MAX_STEPS {
            let request = self.request();
            let provider = Arc::clone(&self.cfg.provider);
            let events = self.events.clone();
            // On its own task, so input is read while the model thinks.
            let mut step = tokio::spawn(async move {
                tokio::time::timeout(STEP_TIMEOUT, model_step(provider, request, events))
                    .await
                    .unwrap_or_else(|_| {
                        Err(PrimeCortexError::Provider(
                            "the model did not answer within 2 minutes".into(),
                        ))
                    })
            });
            let reply = loop {
                tokio::select! {
                    done = &mut step => break done,
                    input = self.next() => match input {
                        Input::Responses(_) => {}
                        other => {
                            step.abort();
                            self.emit(LiveServerEvent::Interrupted).await;
                            return other;
                        }
                    },
                }
            };
            let (parts, calls) = match reply {
                Ok(Ok(r)) => r,
                Ok(Err(e)) if !self.blind && crate::is_image_refusal(&e) => {
                    if !self.cfg.needs_vision {
                        self.blind = true;
                        continue;
                    }
                    let model = self.cfg.provider.default_model();
                    self.emit(LiveServerEvent::Notice(format!(
                        "{model} cannot see images, which this needs. Choose another model."
                    )))
                    .await;
                    return Input::Responses(Vec::new());
                }
                Ok(Err(e)) => {
                    self.emit(LiveServerEvent::Notice(e.to_string())).await;
                    return Input::Responses(Vec::new());
                }
                Err(e) => {
                    self.emit(LiveServerEvent::Notice(e.to_string())).await;
                    return Input::Responses(Vec::new());
                }
            };
            let spoke = parts.iter().any(|p| matches!(p, ContentPart::Text { .. }));
            if !parts.is_empty() {
                self.history.push(Message {
                    role: Role::Assistant,
                    content: parts,
                });
            }
            if calls.is_empty() {
                return Input::Responses(Vec::new());
            }
            // Separate this text from that of the next step.
            if spoke {
                self.emit(LiveServerEvent::TextDelta(" ".into())).await;
            }
            if let Some(input) = self.tools(calls).await {
                return input;
            }
        }
        self.emit(LiveServerEvent::Notice(format!(
            "stopped after {MAX_STEPS} steps; say \"continue\" to go on"
        )))
        .await;
        Input::Responses(Vec::new())
    }

    /// Hand calls to the caller and wait for all results. A new request
    /// interrupts; the results are still collected, because every call
    /// in the history needs one.
    async fn tools(&mut self, calls: Vec<ToolCallRequest>) -> Option<Input> {
        let mut results: Vec<Option<serde_json::Value>> = vec![None; calls.len()];
        self.emit(LiveServerEvent::ToolCall(calls.clone())).await;
        let mut interrupted: Option<Input> = None;
        while results.iter().any(Option::is_none) {
            match self.next().await {
                Input::Responses(items) => {
                    for item in items {
                        if let Some(i) = calls.iter().position(|c| c.id == item.id) {
                            results[i] = Some(item.response);
                        }
                    }
                }
                Input::Closed => return Some(Input::Closed),
                Input::Request(text) => {
                    self.emit(LiveServerEvent::Interrupted).await;
                    interrupted = Some(match interrupted {
                        Some(Input::Request(before)) => Input::Request(format!("{before}\n{text}")),
                        _ => Input::Request(text),
                    });
                }
            }
        }
        for (call, result) in calls.into_iter().zip(results) {
            let content = result.unwrap_or_default();
            self.history.push(Message {
                role: Role::Tool,
                content: vec![ContentPart::ToolResult {
                    tool_call_id: call.id,
                    name: call.name,
                    is_error: content.get("error").is_some(),
                    content,
                }],
            });
        }
        interrupted
    }
}

/// One model call: text is passed on while it arrives.
async fn model_step(
    provider: Arc<dyn Provider>,
    request: CompletionRequest,
    events: mpsc::Sender<Result<LiveServerEvent>>,
) -> Result<(Vec<ContentPart>, Vec<ToolCallRequest>)> {
    let mut stream = provider.stream(request).await?;
    let (mut text, mut thinking) = (String::new(), String::new());
    let mut signatures = Vec::new();
    let mut calls = Vec::new();
    while let Some(event) = stream.next().await {
        match event? {
            ProviderEvent::TextDelta(delta) => {
                text.push_str(&delta);
                let _ = events.send(Ok(LiveServerEvent::TextDelta(delta))).await;
            }
            ProviderEvent::ThinkingDelta(delta) => thinking.push_str(&delta),
            ProviderEvent::ThoughtSignature {
                signature,
                tool_call_id,
            } => signatures.push(ContentPart::ThoughtSignature {
                signature,
                tool_call_id,
            }),
            ProviderEvent::ToolCall(call) => calls.push(call),
            ProviderEvent::Done {
                prompt_tokens,
                completion_tokens,
                ..
            } => {
                let usage = LiveServerEvent::Usage {
                    prompt_tokens: prompt_tokens.map(u64::from),
                    completion_tokens: completion_tokens.map(u64::from),
                    cached_tokens: None,
                    total_tokens: None,
                };
                let _ = events.send(Ok(usage)).await;
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    if !thinking.is_empty() {
        parts.push(ContentPart::Thinking { text: thinking });
    }
    if !text.is_empty() {
        parts.push(ContentPart::Text { text });
    }
    parts.extend(calls.iter().map(|c| ContentPart::ToolCall {
        id: c.id.clone(),
        name: c.name.clone(),
        arguments: c.arguments.clone(),
    }));
    parts.extend(signatures);
    Ok((parts, calls))
}

#[cfg(test)]
#[path = "live_standard_tests.rs"]
mod tests;
