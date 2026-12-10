//! `image.read` — local image file inspection with a capped base64 preview.
//!
//! Honest scope: the file stays local. Nothing is uploaded anywhere;
//! the tool reports format/media type, dimensions (parsed from the
//! format headers, no decoder dependency), byte size, and — capped —
//! a base64 preview of the first bytes so a vision-capable caller can
//! look at small images. Files whose magic bytes match no known image
//! format are rejected instead of being base64-labelled as images.
//! No OCR/vision model runs here; there is no text extraction.

use super::path::{optional_usize, relative_display, required_string, resolve_confined};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::Path;

/// Default preview cap (bytes of the original file encoded to base64).
const DEFAULT_PREVIEW_BYTES: usize = 65_536;
/// Hard cap on the preview (`preview_bytes` argument).
const MAX_PREVIEW_BYTES: usize = 1_048_576;
/// Hard cap on the image file size this tool will read (16 MiB).
const MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Detected image kind: stable format name, media type, dimensions when
/// the header carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageInfo {
    pub format: &'static str,
    pub media_type: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Standard base64 (RFC 4648, padded) — hand-rolled so the crate needs
/// no extra dependency for one encoder; covered by known-vector tests.
pub(crate) fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    bytes
        .get(at..at + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
}

fn le_u16(bytes: &[u8], at: usize) -> Option<u16> {
    bytes
        .get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn le_i32(bytes: &[u8], at: usize) -> Option<i32> {
    bytes
        .get(at..at + 4)
        .map(|s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le_u24(bytes: &[u8], at: usize) -> Option<u32> {
    bytes
        .get(at..at + 3)
        .map(|s| u32::from(s[0]) | (u32::from(s[1]) << 8) | (u32::from(s[2]) << 16))
}

/// JPEG dimensions from the first Start-Of-Frame segment, if present
/// before the entropy-coded data begins.
fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // bytes[0..2] == FF D8 verified by caller.
    let mut pos = 2usize;
    loop {
        // Find the next marker prefix, skipping 0xFF fill bytes.
        if bytes.get(pos) != Some(&0xFF) {
            return None;
        }
        while bytes.get(pos) == Some(&0xFF) {
            pos += 1;
        }
        let marker = *bytes.get(pos)?;
        pos += 1;
        match marker {
            // EOI / SOS: no frame header before the scan data.
            0xD9 | 0xDA => return None,
            // Standalone markers carry no segment length.
            0x01 | 0xD0..=0xD8 => continue,
            _ => {}
        }
        let seg_len = usize::from(be_u16(bytes, pos)?);
        if seg_len < 2 {
            return None;
        }
        const SOF_MARKERS: &[u8] = &[
            0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF,
        ];
        if SOF_MARKERS.contains(&marker) {
            // precision(1) height(2) width(2) follow the length field.
            let height = u32::from(be_u16(bytes, pos + 3)?);
            let width = u32::from(be_u16(bytes, pos + 5)?);
            return Some((width, height));
        }
        pos += seg_len;
    }
}

/// WebP dimensions from the first chunk (VP8X / VP8L / lossy VP8).
fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let fourcc = bytes.get(12..16)?;
    let data_at = 20usize;
    match fourcc {
        b"VP8X" => Some((le_u24(bytes, data_at)? + 1, le_u24(bytes, data_at + 3)? + 1)),
        b"VP8L" => {
            if bytes.get(data_at) != Some(&0x2F) {
                return None;
            }
            let raw = bytes.get(data_at + 1..data_at + 5)?;
            let value = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
            Some(((value & 0x3FFF) + 1, ((value >> 14) & 0x3FFF) + 1))
        }
        b"VP8 " => {
            if bytes.get(data_at + 3..data_at + 6)? != [0x9D, 0x01, 0x2A] {
                return None;
            }
            let width = u32::from(le_u16(bytes, data_at + 6)? & 0x3FFF);
            let height = u32::from(le_u16(bytes, data_at + 8)? & 0x3FFF);
            Some((width, height))
        }
        _ => None,
    }
}

/// Detect an image format from magic bytes and parse header dimensions.
/// Returns `None` for anything not recognized — callers must not label
/// arbitrary bytes as an image.
pub(crate) fn detect_image(bytes: &[u8]) -> Option<ImageInfo> {
    // PNG: 8-byte signature, IHDR width/height (big-endian) at 16/20.
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(ImageInfo {
            format: "png",
            media_type: "image/png",
            width: be_u32(bytes, 16),
            height: be_u32(bytes, 20),
        });
    }
    // JPEG: SOI marker.
    if bytes.starts_with(b"\xFF\xD8\xFF") {
        let dims = jpeg_dimensions(bytes);
        return Some(ImageInfo {
            format: "jpeg",
            media_type: "image/jpeg",
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
        });
    }
    // GIF: header + logical screen descriptor (little-endian).
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(ImageInfo {
            format: "gif",
            media_type: "image/gif",
            width: le_u16(bytes, 6).map(u32::from),
            height: le_u16(bytes, 8).map(u32::from),
        });
    }
    // WebP: RIFF container.
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let dims = webp_dimensions(bytes);
        return Some(ImageInfo {
            format: "webp",
            media_type: "image/webp",
            width: dims.map(|(w, _)| w),
            height: dims.map(|(_, h)| h),
        });
    }
    // BMP: "BM", DIB header width/height (little-endian i32).
    if bytes.starts_with(b"BM") {
        let height = le_i32(bytes, 22).map(|h| h.unsigned_abs());
        return Some(ImageInfo {
            format: "bmp",
            media_type: "image/bmp",
            width: le_i32(bytes, 18).and_then(|w| u32::try_from(w).ok()),
            height,
        });
    }
    None
}

/// `image.read` — inspect a local image file (no upload, capped preview).
pub struct ImageReadTool;

#[async_trait]
impl Tool for ImageReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "image.read".to_owned(),
            description: "Inspect a local image file inside the workspace: format, media type, \
                 pixel dimensions, byte size, and a capped base64 preview of the first \
                 bytes. The file stays local — nothing is uploaded; no OCR/vision model \
                 runs. Non-image files are rejected by content, not by extension."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative image path."},
                    "preview_bytes": {"type": "integer", "description": "How many leading bytes to base64-encode (default 65536, max 1048576; 0 = no preview)."}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path = required_string(&arguments, "path")?;
        let preview_cap = optional_usize(&arguments, "preview_bytes")?
            .unwrap_or(DEFAULT_PREVIEW_BYTES)
            .min(MAX_PREVIEW_BYTES);

        let full = resolve_confined(&ctx.cwd, &path)?;
        let base = Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        let meta = tokio::fs::metadata(&full).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::NotFound(format!("image.read path not found: {path}"))
            } else {
                PrimeCortexError::Tool(format!("image.read {path}: {e}"))
            }
        })?;
        if !meta.is_file() {
            return Err(PrimeCortexError::InvalidInput(format!(
                "image.read: {path} is not a file"
            )));
        }
        if meta.len() > MAX_IMAGE_BYTES {
            return Err(PrimeCortexError::InvalidInput(format!(
                "image.read: {path} is {} bytes, over the {MAX_IMAGE_BYTES}-byte cap",
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&full)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("image.read {path}: {e}")))?;
        let Some(info) = detect_image(&bytes) else {
            return Err(PrimeCortexError::Tool(format!(
                "image.read: {path} is not a recognized image (magic bytes match no \
                 PNG/JPEG/GIF/WebP/BMP signature)"
            )));
        };
        let preview_len = preview_cap.min(bytes.len());
        let preview_base64 = base64_encode(&bytes[..preview_len]);
        let width = info.width;
        let height = info.height;
        Ok(ToolOutput::ok(serde_json::json!({
            "path": relative_display(&base, &full),
            "format": info.format,
            "media_type": info.media_type,
            "width": width,
            "height": height,
            "bytes": bytes.len(),
            "preview_bytes_included": preview_len,
            "preview_truncated": preview_len < bytes.len(),
            "preview_base64": preview_base64,
        })))
    }
}

#[cfg(test)]
#[path = "image_tests.rs"]
mod tests;
