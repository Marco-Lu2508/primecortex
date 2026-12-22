//! Adaptive browser / computer-use [`PerceptionMode`] capability router.
//!
//! Picks the fastest perception path a configured provider/model actually
//! supports — without locking PrimeCortex to any single vendor:
//! - [`PerceptionMode::RealtimeLive`]: bidirectional WebRTC/WebSocket live
//!   video+audio streaming (`gemini-live-1`, `gemini-live-duplex-1`,
//!   `gemini-4-live`, or OpenAI Realtime endpoints).
//! - [`PerceptionMode::VideoClip`]: short encoded action clips sent via
//!   video-input APIs (regular Gemini 4 models via Interactions API,
//!   `gpt-6.3-astra` via Responses API, or any model declaring video input).
//! - [`PerceptionMode::FrameDiffAndAxDelta`]: universal default for all other
//!   models (Claude, DeepSeek, Qwen, Llama, Ollama, OpenAI-compat) — local
//!   CDP screencast ring buffer + frame/DOM diff + AX-tree delta.

use serde::{Deserialize, Serialize};

/// Selected perception transport for browser/desktop automation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerceptionMode {
    /// Bidirectional WebRTC/WebSocket video + audio stream.
    RealtimeLive,
    /// Short bounded video clip per action/verification window.
    VideoClip,
    /// Local CDP frame diff + AX-tree delta + optional crop screenshot fallback.
    #[default]
    FrameDiffAndAxDelta,
}

impl PerceptionMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RealtimeLive => "realtime_live",
            Self::VideoClip => "video_clip",
            Self::FrameDiffAndAxDelta => "frame_diff_and_ax_delta",
        }
    }

    #[must_use]
    pub fn parse_lossy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "realtime_live" | "realtime" | "live" => Some(Self::RealtimeLive),
            "video_clip" | "video" | "clip" => Some(Self::VideoClip),
            "frame_diff_and_ax_delta" | "ax" | "diff" | "default" => {
                Some(Self::FrameDiffAndAxDelta)
            }
            _ => None,
        }
    }
}

/// Resolve the best supported [`PerceptionMode`] for `model_id` and whether
/// the caller/catalog knows the model accepts video input.
///
/// Matches verified endpoint capabilities (Dec 2026):
/// - Google Live endpoints (`gemini-live-1`, `gemini-live-duplex-1`,
///   `gemini-4-live` — excluding audio-only `*-translate*`) -> `RealtimeLive`.
/// - OpenAI Realtime endpoints (`*realtime*`) -> `RealtimeLive`.
/// - Regular Gemini 4 models (`gemini-4-*`, `gemini-4.*`, `gemini/gemini-4*`),
///   `gpt-6.3-astra`, or explicit `supports_video_input = true` -> `VideoClip`.
/// - Everything else -> `FrameDiffAndAxDelta`.
#[must_use]
pub fn resolve_perception_mode(model_id: &str, supports_video_input: bool) -> PerceptionMode {
    let m = model_id.trim().to_ascii_lowercase();
    let tail = m.rsplit('/').next().unwrap_or(&m);

    // Exclude audio-only live translate endpoints.
    if tail.contains("live-translate") {
        return PerceptionMode::FrameDiffAndAxDelta;
    }
    if tail.starts_with("gemini-live-")
        || tail.starts_with("gemini-4-live")
        || tail.contains("realtime")
    {
        return PerceptionMode::RealtimeLive;
    }
    if supports_video_input
        || tail.starts_with("gemini-4")
        || tail.starts_with("gemini-helium")
        || tail.contains("gpt-6.3-astra")
    {
        return PerceptionMode::VideoClip;
    }
    PerceptionMode::FrameDiffAndAxDelta
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_live_video_clip_and_ax_fallback_accurately() {
        assert_eq!(
            resolve_perception_mode("gemini-live-1", false),
            PerceptionMode::RealtimeLive
        );
        assert_eq!(
            resolve_perception_mode("google/gemini-live-duplex-1", false),
            PerceptionMode::RealtimeLive
        );
        assert_eq!(
            resolve_perception_mode("gemini-4-live", false),
            PerceptionMode::RealtimeLive
        );
        assert_eq!(
            resolve_perception_mode("gpt-realtime-preview", false),
            PerceptionMode::RealtimeLive
        );
        assert_eq!(
            resolve_perception_mode("gemini-4-live-translate", false),
            PerceptionMode::FrameDiffAndAxDelta
        );
        assert_eq!(
            resolve_perception_mode("google/gemini-4-helium", false),
            PerceptionMode::VideoClip
        );
        assert_eq!(
            resolve_perception_mode("openai/gpt-6.3-astra", false),
            PerceptionMode::VideoClip
        );
        assert_eq!(
            resolve_perception_mode("custom-local-vlm", true),
            PerceptionMode::VideoClip
        );
        assert_eq!(
            resolve_perception_mode("anthropic/claude-sonnet-4", false),
            PerceptionMode::FrameDiffAndAxDelta
        );
        assert_eq!(
            resolve_perception_mode("ollama/qwen3-coder", false),
            PerceptionMode::FrameDiffAndAxDelta
        );
    }
}
