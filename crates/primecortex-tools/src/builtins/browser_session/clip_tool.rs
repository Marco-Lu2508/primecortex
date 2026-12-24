//! On-demand `browser.clip` tool: captures a short burst of live browser frames
//! and encodes them to a compact MP4 clip via [`clip_encoder`] ONLY when the
//! agent explicitly needs motion, animation, transition, or timing inspection.
//! Zero overhead on normal AX-tree/screenshot turns.

use super::clip_encoder::encode_frames_to_video_part;
use super::conn_api::decode_base64_std;
use super::input::web_browser_frame;
use async_trait::async_trait;
use primecortex_types::{ContentPart, PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::time::Duration;

const DEFAULT_FRAMES: u64 = 6;
const DEFAULT_INTERVAL_MS: u64 = 250;
const DEFAULT_FPS: u64 = 4;

/// Clamped clip capture parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipParams {
    pub frames: usize,
    pub interval_ms: u64,
    pub fps: u8,
}

/// Parse and safely clamp `browser.clip` numeric arguments.
#[must_use]
pub fn parse_clip_params(args: &serde_json::Value) -> ClipParams {
    let frames = args
        .get("frames")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_FRAMES)
        .clamp(2, 30) as usize;
    let interval_ms = args
        .get("interval_ms")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_INTERVAL_MS)
        .clamp(100, 2000);
    let fps = args
        .get("fps")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(DEFAULT_FPS)
        .clamp(1, 30) as u8;
    ClipParams {
        frames,
        interval_ms,
        fps,
    }
}

/// `browser.clip` — on-demand short MP4 clip from an open browser session.
pub struct BrowserClipTool;

#[async_trait]
impl crate::Tool for BrowserClipTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.clip".to_owned(),
            description: "On-demand short MP4 video clip from an open browser session. Use ONLY \
                when motion, animation, loading progress, flicker, drag-and-drop, or timing over \
                time matters; for normal clicks, forms, and reading, prefer browser.snapshot / \
                browser.cua / browser.screenshot."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Browser session id (default: \"shared\")."
                    },
                    "frames": {
                        "type": "integer",
                        "minimum": 2,
                        "maximum": 30,
                        "description": "Number of frames to capture (default: 6)."
                    },
                    "interval_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 2000,
                        "description": "Delay between frames in ms (default: 250)."
                    },
                    "fps": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 30,
                        "description": "Output MP4 framerate (default: 4)."
                    }
                }
            }),
            mutates: false,
            requires_approval: false,
        }
    }

    async fn run(&self, ctx: &crate::ToolContext, args: serde_json::Value) -> Result<ToolOutput> {
        let id = args
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || super::resolve_browser_session_or_shared(ctx, &serde_json::json!({})),
                ToOwned::to_owned,
            );
        let id = id.as_str();
        let params = parse_clip_params(&args);

        let mut jpegs: Vec<Vec<u8>> = Vec::with_capacity(params.frames);
        let mut last_url = String::new();
        let mut last_title = String::new();
        for i in 0..params.frames {
            let frame = web_browser_frame(id).await?;
            let bytes = decode_base64_std(&frame.jpeg_base64).map_err(|e| {
                PrimeCortexError::Tool(format!("browser.clip base64 decode failed: {e}"))
            })?;
            last_url = frame.url;
            last_title = frame.title;
            jpegs.push(bytes);
            if i + 1 < params.frames {
                tokio::time::sleep(Duration::from_millis(params.interval_ms)).await;
            }
        }

        let part = encode_frames_to_video_part(&jpegs, params.fps).await?;
        let (mime_type, data_base64) = match part {
            ContentPart::Media {
                mime_type,
                data_base64,
                ..
            } => (mime_type, data_base64),
            _ => {
                return Err(PrimeCortexError::Tool(
                    "browser.clip expected video/mp4 media part".to_owned(),
                ));
            }
        };
        let approx_bytes = data_base64.len() * 3 / 4;
        let duration_ms = (params.frames as u64).saturating_mul(params.interval_ms);
        Ok(ToolOutput::ok(serde_json::json!({
            "session": id,
            "frames": params.frames,
            "fps": params.fps,
            "interval_ms": params.interval_ms,
            "duration_ms": duration_ms,
            "url": last_url,
            "title": last_title,
            "mime_type": mime_type,
            "approx_bytes": approx_bytes,
            "data_base64": data_base64,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tool;

    #[test]
    fn definition_and_param_clamping_are_safe() {
        let def = BrowserClipTool.definition();
        assert_eq!(def.name, "browser.clip");
        assert!(!def.mutates);
        assert!(!def.requires_approval);
        let p = parse_clip_params(&serde_json::json!({
            "frames": 999,
            "interval_ms": 1,
            "fps": 0
        }));
        assert_eq!(p.frames, 30);
        assert_eq!(p.interval_ms, 100);
        assert_eq!(p.fps, 1);
    }

    #[tokio::test]
    async fn missing_session_fails_honestly() {
        let ctx = crate::ToolContext {
            cwd: ".".to_owned(),
            session_id: "clip-test".to_owned(),
        };
        let res = BrowserClipTool
            .run(&ctx, serde_json::json!({ "id": "nonexistent-clip-test" }))
            .await;
        assert!(res.is_err());
    }
}
