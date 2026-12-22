//! What every live backend has in common, so a call works the same with
//! Gemini Live, OpenAI Realtime and ordinary chat models.

use crate::gemini_live::{GeminiLiveSender, LiveServerEvent, LiveToolResponseItem};
use primecortex_types::{PrimeCortexError, Result};
use tokio::sync::mpsc;

/// Input for a session.
#[derive(Debug, Clone)]
pub enum LiveCommand {
    /// Base64 PCM16 mono at 16 kHz.
    Audio(String),
    /// Base64 JPEG.
    Frame(String),
    Text(String),
    /// News from the background, for example a finished task. Waits
    /// until the model is free instead of interrupting it.
    Note(String),
    ToolResponses(Vec<LiveToolResponseItem>),
}

/// Input side of a session.
#[derive(Clone)]
pub enum LiveSender {
    Gemini(GeminiLiveSender),
    Commands(mpsc::Sender<LiveCommand>),
}

impl LiveSender {
    pub async fn send(&self, command: LiveCommand) -> Result<()> {
        match self {
            Self::Gemini(g) => match command {
                LiveCommand::Audio(b64) => g.send_audio_pcm16(&b64).await,
                LiveCommand::Frame(b64) => g.send_video_jpeg(&b64).await,
                LiveCommand::Text(text) | LiveCommand::Note(text) => g.send_text(&text, true).await,
                LiveCommand::ToolResponses(items) => g.send_tool_responses(&items).await,
            },
            Self::Commands(tx) => tx
                .send(command)
                .await
                .map_err(|_| PrimeCortexError::Provider("live session closed".into())),
        }
    }
}

/// A running session.
pub struct LiveSession {
    pub sender: LiveSender,
    pub events: mpsc::Receiver<Result<LiveServerEvent>>,
}

/// Standard base64 of little-endian PCM16 to samples. `None` when it is
/// not valid base64.
pub(crate) fn decode_pcm16(b64: &str) -> Option<Vec<i16>> {
    let bytes = decode_base64(b64)?;
    let (pairs, _) = bytes.as_chunks::<2>();
    Some(pairs.iter().map(|p| i16::from_le_bytes(*p)).collect())
}

pub(crate) fn encode_pcm16(samples: &[i16]) -> String {
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    encode_base64(&bytes)
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in text.bytes().filter(|c| *c != b'=') {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let at = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = (at(0) << 16) | (at(1) << 8) | at(2);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_survives_base64_in_every_length() {
        for len in 0..7i16 {
            let samples: Vec<i16> = (0..len).map(|i| (i - 3) * 7001).collect();
            assert_eq!(decode_pcm16(&encode_pcm16(&samples)), Some(samples));
        }
        assert_eq!(encode_base64(b"hello"), "aGVsbG8=");
        assert_eq!(decode_pcm16("not base64!"), None);
    }
}
