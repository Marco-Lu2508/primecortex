//! Live Realtime Voice WebSocket client supporting both OpenAI Realtime
//! (`/api/live/openai/ws`) and Gemini Live (`/api/live/ws`) with barge-in.

use crate::api::mint_ws_ticket;
use crate::types::DesktopConfig;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceBackend {
    OpenAiRealtime,
    GeminiLive,
}

impl VoiceBackend {
    pub fn label(self) -> &'static str {
        match self {
            VoiceBackend::OpenAiRealtime => "OpenAI Realtime",
            VoiceBackend::GeminiLive => "Gemini Live",
        }
    }

    pub fn ws_path(self) -> &'static str {
        match self {
            VoiceBackend::OpenAiRealtime => "/api/live/openai/ws",
            VoiceBackend::GeminiLive => "/api/live/ws",
        }
    }
}

#[derive(Debug)]
pub enum VoiceCommand {
    SendText(String),
    BargeIn,
    Disconnect,
}

#[derive(Debug)]
pub enum VoiceEvent {
    Connected(bool),
    Transcript { role: String, text: String },
    Status(String),
    Error(String),
}

fn to_ws_url(http_base: &str, path: &str, ticket: Option<&str>) -> Option<String> {
    let mut parsed = url::Url::parse(http_base.trim()).ok()?;
    let ws_scheme = match parsed.scheme() {
        "https" => "wss".to_owned(),
        "http" => "ws".to_owned(),
        other => other.to_owned(),
    };
    let _ = parsed.set_scheme(&ws_scheme);
    parsed.set_path(path);
    if let Some(t) = ticket {
        parsed.set_query(Some(&format!("ticket={t}")));
    } else {
        parsed.set_query(None);
    }
    Some(parsed.to_string())
}

pub async fn run_voice_ws(
    cfg: DesktopConfig,
    backend: VoiceBackend,
    mut cmd_rx: UnboundedReceiver<VoiceCommand>,
    tx: UnboundedSender<VoiceEvent>,
    ctx: egui::Context,
) {
    let ticket = mint_ws_ticket(&cfg, "live").await;
    let Some(ws_url) = to_ws_url(&cfg.server_url, backend.ws_path(), ticket.as_deref()) else {
        let _ = tx.send(VoiceEvent::Error("Invalid server URL".to_owned()));
        ctx.request_repaint();
        return;
    };
    let Ok(mut req) = ws_url.into_client_request() else {
        let _ = tx.send(VoiceEvent::Error("Failed to build WS request".to_owned()));
        ctx.request_repaint();
        return;
    };
    if let Ok(origin_val) = cfg.server_url.trim_end_matches('/').parse() {
        req.headers_mut().insert("origin", origin_val);
    }
    let tok = cfg.bearer_token.trim();
    if !tok.is_empty()
        && ticket.is_none()
        && let Ok(hv) = format!("Bearer {tok}").parse()
    {
        req.headers_mut().insert("authorization", hv);
    }

    let ws_stream = match tokio_tungstenite::connect_async(req).await {
        Ok((s, _)) => s,
        Err(e) => {
            let _ = tx.send(VoiceEvent::Error(format!(
                "{} connect failed: {e}",
                backend.label()
            )));
            let _ = tx.send(VoiceEvent::Connected(false));
            ctx.request_repaint();
            return;
        }
    };
    let _ = tx.send(VoiceEvent::Connected(true));
    let _ = tx.send(VoiceEvent::Status(format!("{} live", backend.label())));
    ctx.request_repaint();

    let (mut sink, mut stream) = ws_stream.split();
    loop {
        tokio::select! {
            Some(cmd) = cmd_rx.recv() => {
                let msg = match cmd {
                    VoiceCommand::Disconnect => break,
                    VoiceCommand::BargeIn => serde_json::json!({ "type": "barge_in" }).to_string(),
                    VoiceCommand::SendText(text) => serde_json::json!({
                        "type": "conversation.item.create",
                        "item": {
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": text }]
                        }
                    }).to_string(),
                };
                if sink.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Text(txt))) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        if let Some(delta) = v.get("delta").and_then(|x| x.as_str()) {
                            let _ = tx.send(VoiceEvent::Transcript {
                                role: "assistant".to_owned(),
                                text: delta.to_owned(),
                            });
                        } else if let Some(msg) = v.get("message").and_then(|x| x.as_str()) {
                            let _ = tx.send(VoiceEvent::Status(msg.to_owned()));
                        } else if let Some(kind) = v.get("type").and_then(|x| x.as_str()) {
                            let _ = tx.send(VoiceEvent::Status(kind.to_owned()));
                        }
                    } else {
                        let _ = tx.send(VoiceEvent::Status(txt.to_string()));
                    }
                    ctx.request_repaint();
                }
                Some(Ok(Message::Close(_))) | None => break,
                _ => {}
            }
        }
    }
    let _ = tx.send(VoiceEvent::Connected(false));
    let _ = tx.send(VoiceEvent::Status("Disconnected".to_owned()));
    ctx.request_repaint();
}
