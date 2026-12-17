//! Same-origin frame parity helpers (W6 T59): shared `[frame <src-path>]`
//! block rendering for `browser.snapshot` text, the `browser.open` `full`
//! AX `state`, and digest frame lists, so every surface that carries a
//! digest also carries its same-origin frames.
use super::digest::{DIGEST_MAX_FRAME_TEXT_CHARS, DIGEST_MAX_FRAMES};
use super::shape::frame_path_of;
use super::*;

/// One `[frame <src-path>] … [/frame]` block per same-origin frame with
/// non-empty text, joined by newlines (empty when none qualify).
#[must_use]
pub(crate) fn frame_blocks_text(frames: &[serde_json::Value]) -> String {
    let mut blocks: Vec<String> = Vec::new();
    for frame in frames.iter().take(DIGEST_MAX_FRAMES) {
        if frame.get("same_origin").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let text = frame
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if text.is_empty() {
            continue;
        }
        let src = frame
            .get("src")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let body: String = strip_control_chars(text)
            .chars()
            .take(DIGEST_MAX_FRAME_TEXT_CHARS)
            .collect::<String>()
            .trim()
            .to_owned();
        blocks.push(format!("[frame {}]\n{body}\n[/frame]", frame_path_of(src)));
    }
    blocks.join("\n")
}

/// Append same-origin frame blocks for `frames` to `base` (with a
/// separating newline), skipping blocks already present in `base`.
#[must_use]
pub(crate) fn append_frame_blocks(base: &str, frames: &[serde_json::Value]) -> String {
    let blocks = frame_blocks_text(frames);
    if blocks.is_empty() {
        return base.to_owned();
    }
    let mut out = base.to_owned();
    for block in blocks.split("\n[/frame]\n") {
        let block = block.trim();
        if block.is_empty() || out.contains(block) {
            continue;
        }
        let full = if block.ends_with("[/frame]") {
            block.to_owned()
        } else {
            format!("{block}\n[/frame]")
        };
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&full);
        out.push('\n');
    }
    out.trim_end_matches('\n').to_owned()
}

/// Append same-origin frame blocks from `digest.frames` to an AX
/// `state` string so `state` and `digest` never disagree on iframes.
#[must_use]
pub(crate) fn state_with_digest_frames(state: &str, digest_frames: &serde_json::Value) -> String {
    let Some(frames) = digest_frames.as_array() else {
        return state.to_owned();
    };
    append_frame_blocks(state, frames)
}
