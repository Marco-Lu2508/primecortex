//! Skydive-style local CDP `Page.startScreencast` protocol helpers wired to
//! `primecortex_provider::FrameRingBuffer` (#10).
//!
//! Feeds base64 JPEG/PNG screencast frames directly into a bounded ring buffer
//! for millisecond-scale local frame-diff & DOM/visual settle detection.

use super::conn_api::decode_base64_std;
use primecortex_provider::{FrameMeta, FrameRingBuffer};

/// Build the CDP `Page.startScreencast` JSON-RPC command.
#[must_use]
pub fn start_screencast_cmd(
    id: u64,
    quality: u8,
    max_width: u32,
    max_height: u32,
    every_nth_frame: u32,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "method": "Page.startScreencast",
        "params": {
            "format": "jpeg",
            "quality": quality.clamp(10, 95),
            "maxWidth": max_width.max(320),
            "maxHeight": max_height.max(240),
            "everyNthFrame": every_nth_frame.max(1),
        }
    })
}

/// Build the CDP `Page.stopScreencast` JSON-RPC command.
#[must_use]
pub fn stop_screencast_cmd(id: u64) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "method": "Page.stopScreencast",
    })
}

/// Build the required `Page.screencastFrameAck` reply for `session_id`.
#[must_use]
pub fn screencast_ack_cmd(id: u64, session_id: u64) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "method": "Page.screencastFrameAck",
        "params": { "sessionId": session_id },
    })
}

/// Parse one incoming `Page.screencastFrame` CDP event, push it into `ring`,
/// and return `(ack_session_id, FrameMeta)`.
#[must_use]
pub fn ingest_screencast_event(
    event: &serde_json::Value,
    ring: &mut FrameRingBuffer,
    ts_ms: u64,
) -> Option<(u64, FrameMeta)> {
    if event.get("method").and_then(serde_json::Value::as_str) != Some("Page.screencastFrame") {
        return None;
    }
    let params = event.get("params")?;
    let session_id = params
        .get("sessionId")
        .and_then(serde_json::Value::as_u64)?;
    let b64 = params.get("data").and_then(serde_json::Value::as_str)?;
    let bytes = decode_base64_std(b64).ok()?;
    let meta = params.get("metadata");
    let width = meta
        .and_then(|m| m.get("deviceWidth"))
        .and_then(serde_json::Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0) as u32;
    let height = meta
        .and_then(|m| m.get("deviceHeight"))
        .and_then(serde_json::Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(0.0) as u32;
    let recorded = ring.push_frame(ts_ms, width, height, &bytes);
    Some((session_id, recorded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_cdp_commands_and_ingests_screencast_frames_into_ring() {
        let start = start_screencast_cmd(1, 60, 1280, 720, 1);
        assert_eq!(start["method"], "Page.startScreencast");
        assert_eq!(start["params"]["format"], "jpeg");

        let mut ring = FrameRingBuffer::new(4);
        let b64 = "anBlZy1ieXRlcy0x"; // base64("jpeg-bytes-1")
        let evt = serde_json::json!({
            "method": "Page.screencastFrame",
            "params": {
                "data": b64,
                "sessionId": 42,
                "metadata": { "deviceWidth": 1280, "deviceHeight": 720 }
            }
        });
        let (sid, meta) = ingest_screencast_event(&evt, &mut ring, 1000).expect("ingested");
        assert_eq!(sid, 42);
        assert!(meta.changed_from_prev);
        let ack = screencast_ack_cmd(2, sid);
        assert_eq!(ack["params"]["sessionId"], 42);
    }
}
