#![allow(dead_code)]
//! Zero-dependency PCM16 audio frame framing & base64 encoding for live
//! OpenAI Realtime (`input_audio_buffer.append`) and Gemini Live (`realtimeInput`)
//! WebSocket sessions. Ready to receive chunks from any OS capture backend.

/// Convert normalized `f32` mono samples (`-1.0..=1.0`) to little-endian PCM16 bytes.
pub fn f32_to_pcm16_le(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let q = (clamped * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&q.to_le_bytes());
    }
    out
}

/// Standard base64 encoder (zero extra crate dependency).
pub fn encode_base64(bytes: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TBL[(b0 >> 2) as usize] as char);
        out.push(TBL[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TBL[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Build an OpenAI Realtime `input_audio_buffer.append` JSON payload.
pub fn openai_audio_append_event(pcm16_le: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "type": "input_audio_buffer.append",
        "audio": encode_base64(pcm16_le),
    })
}

/// Build a Gemini Live `realtimeInput.mediaChunks` JSON payload (24 kHz PCM16).
pub fn gemini_audio_chunk_event(pcm16_le: &[u8], sample_rate_hz: u32) -> serde_json::Value {
    serde_json::json!({
        "realtimeInput": {
            "mediaChunks": [{
                "mimeType": format!("audio/pcm;rate={sample_rate_hz}"),
                "data": encode_base64(pcm16_le),
            }]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_pcm16_and_realtime_payloads() {
        let pcm = f32_to_pcm16_le(&[0.0, 1.0, -1.0]);
        assert_eq!(pcm.len(), 6);
        assert_eq!(encode_base64(b"hi"), "aGk=");
        let ev = openai_audio_append_event(&pcm);
        assert_eq!(ev["type"], "input_audio_buffer.append");
        let gem = gemini_audio_chunk_event(&pcm, 24_000);
        assert_eq!(
            gem["realtimeInput"]["mediaChunks"][0]["mimeType"],
            "audio/pcm;rate=24000"
        );
    }
}
