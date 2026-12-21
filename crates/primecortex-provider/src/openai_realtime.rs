//! OpenAI Realtime WebSocket protocol helpers (#10, `PerceptionMode::RealtimeLive`).
//!
//! Complements `gemini_live` so users with an OpenAI Realtime model get the
//! same full-duplex barge-in audio/event relay without vendor lock-in.

use crate::airgap::AirGapPolicy;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};

/// Default OpenAI Realtime WebSocket base endpoint.
pub const DEFAULT_OPENAI_REALTIME_BASE: &str = "wss://api.openai.com/v1/realtime";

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
    let http_equiv = if url.scheme() == "wss" {
        trimmed.replacen("wss://", "https://", 1)
    } else {
        trimmed.replacen("ws://", "http://", 1)
    };
    airgap.check_outbound_url(&http_equiv)?;
    let mut out = url;
    out.query_pairs_mut().append_pair("model", m);
    Ok(out.to_string())
}

/// Build an OpenAI Realtime `session.update` event configuring voice & VAD.
#[must_use]
pub fn session_update_event(instructions: &str, voice: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "session.update",
        "session": {
            "modalities": ["text", "audio"],
            "instructions": instructions,
            "voice": voice,
            "input_audio_format": "pcm16",
            "output_audio_format": "pcm16",
            "turn_detection": { "type": "server_vad" },
        }
    })
}

/// Build a barge-in `response.cancel` event interrupting active speech output.
#[must_use]
pub fn cancel_response_event() -> serde_json::Value {
    serde_json::json!({ "type": "response.cancel" })
}

/// Normalized server event parsed from OpenAI Realtime WebSocket frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RealtimeServerEvent {
    SpeechStarted,
    AudioDelta { delta_b64: String },
    TranscriptDelta { text: String },
    ResponseDone,
    Error { message: String },
    Other { event_type: String },
}

/// Parse one incoming OpenAI Realtime JSON frame.
#[must_use]
pub fn parse_realtime_event(raw: &str) -> Option<RealtimeServerEvent> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let ty = val.get("type")?.as_str()?;
    Some(match ty {
        "input_audio_buffer.speech_started" => RealtimeServerEvent::SpeechStarted,
        "response.audio.delta" => RealtimeServerEvent::AudioDelta {
            delta_b64: val
                .get("delta")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        },
        "response.audio_transcript.delta" | "response.text.delta" => {
            RealtimeServerEvent::TranscriptDelta {
                text: val
                    .get("delta")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            }
        }
        "response.done" => RealtimeServerEvent::ResponseDone,
        "error" => RealtimeServerEvent::Error {
            message: val
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("realtime error")
                .to_owned(),
        },
        other => RealtimeServerEvent::Other {
            event_type: other.to_owned(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_url_enforces_airgap_and_parses_events() {
        let url = build_realtime_ws_url(
            DEFAULT_OPENAI_REALTIME_BASE,
            "gpt-realtime-preview",
            AirGapPolicy::default(),
        )
        .expect("url");
        assert!(url.contains("model=gpt-realtime-preview"));
        assert!(
            build_realtime_ws_url(
                DEFAULT_OPENAI_REALTIME_BASE,
                "gpt-realtime-preview",
                AirGapPolicy::enabled(),
            )
            .is_err()
        );
        let parsed =
            parse_realtime_event(r#"{"type":"response.audio_transcript.delta","delta":"Hello"}"#)
                .expect("parsed");
        assert_eq!(
            parsed,
            RealtimeServerEvent::TranscriptDelta {
                text: "Hello".into()
            }
        );
        assert_eq!(cancel_response_event()["type"], "response.cancel");
    }
}
