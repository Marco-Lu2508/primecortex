//! Capability-driven multimodal attachment routing & Pure-Rust document extraction.
//!
//! Zero Python/Node sidecars:
//! - Routes images (PNG/JPEG/WebP/GIF), PDFs, audio (MP3/WAV/OGG/FLAC), and video (MP4/WebM)
//!   **natively** as [`ContentPart::Media`] whenever the active provider wire and model
//!   capabilities support that MIME type within the size limit.
//! - Automatically falls back to Pure-Rust PDF text extraction (including `FlateDecode` streams
//!   via `miniz_oxide`) when a model lacks native PDF support or the PDF exceeds the native limit.
//! - Extracts DOCX, XLSX (as Markdown tables), and PPTX (slide-by-slide) in Pure Rust using
//!   ZIP Central Directory / Local Header parsing + `miniz_oxide` DEFLATE + XML extraction.
//! - Produces an explicit, honest notice for unsupported audio/video instead of silently dropping it.

use miniz_oxide::inflate::{
    TINFLStatus, decompress_to_vec_with_limit, decompress_to_vec_zlib_with_limit,
};
use primecortex_types::ContentPart;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Default native PDF size ceiling (20 MiB). Above this limit we fall back to text extraction.
pub const DEFAULT_MAX_NATIVE_PDF_BYTES: usize = 20 * 1024 * 1024;

/// Maximum decompressed bytes read from any single Office XML member (zip-bomb guard: 16 MiB).
const MAX_XML_ENTRY_BYTES: usize = 16 * 1024 * 1024;

/// Maximum extracted text characters attached per document so prompts never overflow silently.
const MAX_EXTRACTED_CHARS: usize = 120_000;
/// Maximum total decompressed bytes kept from one ZIP archive
/// (zip-bomb guard across members, on top of the per-member cap).
const MAX_ZIP_TOTAL_BYTES: usize = 48 * 1024 * 1024;
/// Maximum inflated bytes for one PDF stream (enforced while
/// inflating, not after).
const MAX_PDF_STREAM_BYTES: usize = 16 * 1024 * 1024;
/// Maximum total inflated bytes across all streams of one PDF.
const MAX_PDF_TOTAL_BYTES: usize = 32 * 1024 * 1024;

/// Provider wire category used for capability routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentWire {
    Gemini,
    VertexGemini,
    Anthropic,
    VertexAnthropic,
    OpenAiResponses,
    AzureResponses,
    OpenAiChat,
    AzureChat,
    VertexOpenAiPartner,
    Bedrock,
}

impl AttachmentWire {
    /// Parse a wire slug string (`"gemini"`, `"messages"`, `"responses"`, `"chat_completions"`, ...).
    #[must_use]
    pub fn from_slug(wire: &str, provider_id: &str) -> Self {
        let w = wire.trim().to_ascii_lowercase();
        let p = provider_id.trim().to_ascii_lowercase();
        if p.contains("vertex") {
            if w.contains("message") || w.contains("anthropic") {
                return Self::VertexAnthropic;
            }
            if w.contains("chat") || w.contains("openai") {
                return Self::VertexOpenAiPartner;
            }
            return Self::VertexGemini;
        }
        if p.contains("azure") {
            if w.contains("response") {
                return Self::AzureResponses;
            }
            return Self::AzureChat;
        }
        match w.as_str() {
            "gemini" => Self::Gemini,
            "messages" | "anthropic" => Self::Anthropic,
            "responses" => Self::OpenAiResponses,
            "bedrock" => Self::Bedrock,
            _ => Self::OpenAiChat,
        }
    }
}

/// Resolved multimodal input capabilities for a `(wire, model)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMediaCapabilities {
    pub supports_image: bool,
    pub supports_native_pdf: bool,
    pub supports_native_audio: bool,
    pub supports_native_video: bool,
    pub max_native_pdf_bytes: usize,
}

impl ModelMediaCapabilities {
    /// Infer native multimodal capabilities from provider wire, model ID, and optional
    /// `models.dev` input modalities (e.g. `["text", "image", "pdf", "audio", "video"]`).
    #[must_use]
    pub fn infer(
        wire: AttachmentWire,
        model_id: &str,
        catalog_input_modalities: Option<&[String]>,
    ) -> Self {
        let lower = model_id.trim().to_ascii_lowercase();
        let has_mod = |m: &str| {
            catalog_input_modalities.map(|list| list.iter().any(|x| x.eq_ignore_ascii_case(m)))
        };

        // Model-level hints when models.dev list is unavailable or partial
        let model_is_gemini = lower.contains("gemini");
        let model_is_claude = lower.contains("claude");
        let model_is_vision = has_mod("image").unwrap_or_else(|| {
            model_is_gemini
                || model_is_claude
                || lower.contains("gpt-4o")
                || lower.contains("gpt-4.1")
                || lower.contains("gpt-5")
                || lower.contains("o3")
                || lower.contains("o4")
                || lower.contains("vision")
                || lower.contains("-vl")
                || lower.contains("pixtral")
                || lower.contains("llama-4")
                || lower.contains("ember")
                || lower.contains("muse")
        });
        let model_supports_pdf = has_mod("pdf").unwrap_or_else(|| {
            model_is_gemini
                || model_is_claude
                || lower.contains("gpt-4o")
                || lower.contains("gpt-4.1")
                || lower.contains("gpt-5")
                || lower.contains("o3")
                || lower.contains("o4")
        });
        let model_supports_audio =
            has_mod("audio").unwrap_or_else(|| model_is_gemini || lower.contains("audio"));
        let model_supports_video = has_mod("video").unwrap_or(model_is_gemini);

        // Intersect with what the provider wire can actually carry natively!
        let (wire_img, wire_pdf, wire_audio, wire_video) = match wire {
            AttachmentWire::Gemini | AttachmentWire::VertexGemini => (true, true, true, true),
            AttachmentWire::Anthropic | AttachmentWire::VertexAnthropic => {
                (true, true, false, false)
            }
            AttachmentWire::OpenAiResponses | AttachmentWire::AzureResponses => {
                (true, true, false, false)
            }
            AttachmentWire::OpenAiChat | AttachmentWire::AzureChat => (true, false, true, false),
            AttachmentWire::VertexOpenAiPartner => (true, false, false, false),
            AttachmentWire::Bedrock => (false, false, false, false),
        };

        Self {
            supports_image: wire_img && model_is_vision,
            supports_native_pdf: wire_pdf && model_supports_pdf,
            supports_native_audio: wire_audio && model_supports_audio,
            supports_native_video: wire_video && model_supports_video,
            max_native_pdf_bytes: DEFAULT_MAX_NATIVE_PDF_BYTES,
        }
    }
}

/// How an attachment was routed to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRouteMode {
    /// Sent directly as binary `ContentPart::Media` (`inlineData` / `image` / `document` / `input_file`).
    NativeMedia,
    /// Extracted to structured text/Markdown in Pure Rust (`ContentPart::Text`).
    ExtractedText,
    /// Model/wire does not support this binary media natively; clear notice passed instead.
    FallbackNotice,
}

/// Result of routing a single user attachment.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedAttachment {
    pub part: ContentPart,
    pub mode: AttachmentRouteMode,
    pub mime_type: String,
    pub note: String,
}

/// Guess canonical MIME type from explicit MIME + filename extension.
#[must_use]
pub fn canonical_mime(filename: &str, declared_mime: &str) -> String {
    let decl = declared_mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !decl.is_empty() && decl != "application/octet-stream" {
        return decl;
    }
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "csv" => "text/csv",
        "md" => "text/markdown",
        "json" => "application/json",
        "xml" => "application/xml",
        "txt" | "log" | "rs" | "py" | "js" | "ts" | "toml" | "yaml" | "yml" | "html" | "css" => {
            "text/plain"
        }
        _ => "application/octet-stream",
    }
    .to_owned()
}

/// Route an attachment using `caps`: native binary when supported, Pure-Rust extraction or
/// clear notice otherwise. Never silently drops content.
#[must_use]
pub fn route_attachment(
    filename: &str,
    declared_mime: &str,
    bytes: &[u8],
    caps: &ModelMediaCapabilities,
) -> RoutedAttachment {
    let mime = canonical_mime(filename, declared_mime);
    let safe_name = if filename.trim().is_empty() {
        "attachment"
    } else {
        filename.trim()
    };

    // 1. Images (PNG, JPEG, WebP, GIF)
    if matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    ) {
        if caps.supports_image {
            return RoutedAttachment {
                part: ContentPart::Media {
                    mime_type: mime.clone(),
                    data_base64: b64_encode(bytes),
                    filename: Some(safe_name.to_owned()),
                },
                mode: AttachmentRouteMode::NativeMedia,
                mime_type: mime,
                note: "sent natively as vision image".into(),
            };
        }
        return RoutedAttachment {
            part: ContentPart::Text {
                text: format!(
                    "[Attachment `{safe_name}` ({mime}, {} bytes): active model does not support native image input. Switch to a vision-capable model to inspect this image.]",
                    bytes.len()
                ),
            },
            mode: AttachmentRouteMode::FallbackNotice,
            mime_type: mime,
            note: "model lacks image vision support".into(),
        };
    }

    // 2. PDFs: native when supported & within limit, else Pure-Rust PDF text extraction
    if mime == "application/pdf" {
        if caps.supports_native_pdf && bytes.len() <= caps.max_native_pdf_bytes {
            return RoutedAttachment {
                part: ContentPart::Media {
                    mime_type: mime.clone(),
                    data_base64: b64_encode(bytes),
                    filename: Some(safe_name.to_owned()),
                },
                mode: AttachmentRouteMode::NativeMedia,
                mime_type: mime,
                note: "sent natively as application/pdf".into(),
            };
        }
        let reason = if !caps.supports_native_pdf {
            "active model/wire lacks native PDF input"
        } else {
            "PDF exceeds native size limit"
        };
        let extracted = extract_pdf_text(bytes);
        let text = if extracted.trim().is_empty() {
            format!(
                "[Attachment `{safe_name}` (PDF, {} bytes): {reason}, and no extractable text layer was found (likely scanned/image-only PDF). Switch to a native-PDF model such as Gemini or Anthropic.]",
                bytes.len()
            )
        } else {
            format!(
                "--- Extracted PDF text (`{safe_name}`, fallback: {reason}) ---\n{}\n--- End PDF ---",
                truncate_chars(&extracted, MAX_EXTRACTED_CHARS)
            )
        };
        return RoutedAttachment {
            part: ContentPart::Text { text },
            mode: AttachmentRouteMode::ExtractedText,
            mime_type: mime,
            note: format!("PDF text fallback ({reason})"),
        };
    }

    // 3. Audio (MP3, WAV, OGG, FLAC, M4A)
    if mime.starts_with("audio/") {
        if caps.supports_native_audio {
            return RoutedAttachment {
                part: ContentPart::Media {
                    mime_type: mime.clone(),
                    data_base64: b64_encode(bytes),
                    filename: Some(safe_name.to_owned()),
                },
                mode: AttachmentRouteMode::NativeMedia,
                mime_type: mime,
                note: "sent natively as audio inlineData".into(),
            };
        }
        return RoutedAttachment {
            part: ContentPart::Text {
                text: format!(
                    "[Attachment `{safe_name}` ({mime}, {} bytes): active model/wire does not support native audio input. Switch to an audio-capable model (e.g. Gemini) or transcribe the audio first.]",
                    bytes.len()
                ),
            },
            mode: AttachmentRouteMode::FallbackNotice,
            mime_type: mime,
            note: "model/wire lacks native audio support".into(),
        };
    }

    // 4. Video (MP4, WebM, MOV)
    if mime.starts_with("video/") {
        if caps.supports_native_video {
            return RoutedAttachment {
                part: ContentPart::Media {
                    mime_type: mime.clone(),
                    data_base64: b64_encode(bytes),
                    filename: Some(safe_name.to_owned()),
                },
                mode: AttachmentRouteMode::NativeMedia,
                mime_type: mime,
                note: "sent natively as video inlineData".into(),
            };
        }
        return RoutedAttachment {
            part: ContentPart::Text {
                text: format!(
                    "[Attachment `{safe_name}` ({mime}, {} bytes): active model/wire does not support native video input. Switch to a video-capable model (e.g. Gemini) to inspect video frames and audio.]",
                    bytes.len()
                ),
            },
            mode: AttachmentRouteMode::FallbackNotice,
            mime_type: mime,
            note: "model/wire lacks native video support".into(),
        };
    }

    // 5. Office OpenXML containers (DOCX, XLSX, PPTX) — Pure-Rust ZIP + XML extraction
    let ext = safe_name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if mime.contains("wordprocessingml") || ext == "docx" {
        let extracted =
            extract_docx_text(bytes).unwrap_or_else(|e| format!("[DOCX parse error: {e}]"));
        return RoutedAttachment {
            part: ContentPart::Text {
                text: format!(
                    "--- Extracted DOCX (`{safe_name}`) ---\n{}\n--- End DOCX ---",
                    truncate_chars(&extracted, MAX_EXTRACTED_CHARS)
                ),
            },
            mode: AttachmentRouteMode::ExtractedText,
            mime_type: mime,
            note: "extracted DOCX text in Pure Rust".into(),
        };
    }
    if mime.contains("spreadsheetml") || ext == "xlsx" {
        let extracted =
            extract_xlsx_markdown(bytes).unwrap_or_else(|e| format!("[XLSX parse error: {e}]"));
        return RoutedAttachment {
            part: ContentPart::Text {
                text: format!(
                    "--- Extracted XLSX (`{safe_name}`) ---\n{}\n--- End XLSX ---",
                    truncate_chars(&extracted, MAX_EXTRACTED_CHARS)
                ),
            },
            mode: AttachmentRouteMode::ExtractedText,
            mime_type: mime,
            note: "extracted XLSX tables in Pure Rust".into(),
        };
    }
    if mime.contains("presentationml") || ext == "pptx" {
        let extracted =
            extract_pptx_text(bytes).unwrap_or_else(|e| format!("[PPTX parse error: {e}]"));
        return RoutedAttachment {
            part: ContentPart::Text {
                text: format!(
                    "--- Extracted PPTX (`{safe_name}`) ---\n{}\n--- End PPTX ---",
                    truncate_chars(&extracted, MAX_EXTRACTED_CHARS)
                ),
            },
            mode: AttachmentRouteMode::ExtractedText,
            mime_type: mime,
            note: "extracted PPTX slides in Pure Rust".into(),
        };
    }

    // 6. Plain text / code / JSON / CSV / XML
    if mime.starts_with("text/")
        || mime == "application/json"
        || mime == "application/xml"
        || std::str::from_utf8(bytes).is_ok()
    {
        let text = String::from_utf8_lossy(bytes);
        return RoutedAttachment {
            part: ContentPart::Text {
                text: format!(
                    "--- Attached file `{safe_name}` ({mime}) ---\n{}\n--- End file ---",
                    truncate_chars(&text, MAX_EXTRACTED_CHARS)
                ),
            },
            mode: AttachmentRouteMode::ExtractedText,
            mime_type: mime,
            note: "attached UTF-8 text".into(),
        };
    }

    RoutedAttachment {
        part: ContentPart::Text {
            text: format!(
                "[Attachment `{safe_name}` ({mime}, {} bytes): binary format not directly readable as text or native media.]",
                bytes.len()
            ),
        },
        mode: AttachmentRouteMode::FallbackNotice,
        mime_type: mime,
        note: "unsupported binary attachment".into(),
    }
}

// ============================================================================
// Pure-Rust ZIP reader (Stored + DEFLATE via miniz_oxide)
// ============================================================================

/// Inflate one ZIP member with the output limit enforced *while*
/// inflating (zip-bomb guard): `Ok(None)` = skip this member
/// (oversized or unsupported method), corrupt DEFLATE is an error.
fn inflate_zip_member(
    raw: &[u8],
    method: u16,
    name: &str,
) -> std::result::Result<Option<Vec<u8>>, String> {
    match method {
        0 => {
            if raw.len() > MAX_XML_ENTRY_BYTES {
                Ok(None)
            } else {
                Ok(Some(raw.to_vec()))
            }
        }
        8 => match decompress_to_vec_with_limit(raw, MAX_XML_ENTRY_BYTES) {
            Ok(decoded) => Ok(Some(decoded)),
            Err(e) if e.status == TINFLStatus::HasMoreOutput => Ok(None),
            Err(e) => Err(format!("ZIP deflate error in {name}: {e:?}")),
        },
        _ => Ok(None),
    }
}

/// Inflate one PDF stream with the output limit enforced while
/// inflating. On limit/corruption the bounded partial output is
/// used when present; a stream that produced nothing falls back to
/// its raw bytes (uncompressed stream case).
fn inflate_pdf_stream(raw: &[u8], limit: usize) -> Vec<u8> {
    match decompress_to_vec_zlib_with_limit(raw, limit) {
        Ok(decoded) => decoded,
        Err(e) if !e.output.is_empty() => e.output,
        Err(_) => raw.to_vec(),
    }
}

/// Read all entries from a ZIP archive (DOCX / XLSX / PPTX) in Pure Rust.
/// Uses the End-of-Central-Directory + Central Directory so data-descriptor
/// archives (size=0 in Local File Header) work reliably!
pub fn read_zip_entries(data: &[u8]) -> std::result::Result<HashMap<String, Vec<u8>>, String> {
    if data.len() < 22 {
        return Err("file too small to be a ZIP archive".into());
    }
    // Locate EOCD signature 0x06054b50 scanning backwards (up to 64 KiB comment)
    let min_pos = data.len().saturating_sub(65_557);
    let mut eocd = None;
    let mut i = data.len() - 22;
    loop {
        if data[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            eocd = Some(i);
            break;
        }
        if i == min_pos {
            break;
        }
        i -= 1;
    }
    let eocd_pos = eocd.ok_or_else(|| "ZIP EOCD signature not found".to_owned())?;
    let cd_entries = u16::from_le_bytes([data[eocd_pos + 10], data[eocd_pos + 11]]) as usize;
    let cd_offset = u32::from_le_bytes([
        data[eocd_pos + 16],
        data[eocd_pos + 17],
        data[eocd_pos + 18],
        data[eocd_pos + 19],
    ]) as usize;

    let mut out = HashMap::new();
    let mut total_decoded: usize = 0;
    let mut pos = cd_offset;
    for _ in 0..cd_entries {
        if pos + 46 > data.len() || data[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err("corrupt ZIP central directory header".into());
        }
        let method = u16::from_le_bytes([data[pos + 10], data[pos + 11]]);
        let comp_size = u32::from_le_bytes([
            data[pos + 20],
            data[pos + 21],
            data[pos + 22],
            data[pos + 23],
        ]) as usize;
        let uncomp_size = u32::from_le_bytes([
            data[pos + 24],
            data[pos + 25],
            data[pos + 26],
            data[pos + 27],
        ]) as usize;
        let name_len = u16::from_le_bytes([data[pos + 28], data[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([data[pos + 30], data[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([data[pos + 32], data[pos + 33]]) as usize;
        let lfh_offset = u32::from_le_bytes([
            data[pos + 42],
            data[pos + 43],
            data[pos + 44],
            data[pos + 45],
        ]) as usize;
        let name_end = pos + 46 + name_len;
        if name_end > data.len() {
            return Err("truncated ZIP entry name".into());
        }
        let name = String::from_utf8_lossy(&data[pos + 46..name_end]).into_owned();
        pos = name_end + extra_len + comment_len;

        if name.ends_with('/') {
            continue;
        }
        if lfh_offset + 30 > data.len()
            || data[lfh_offset..lfh_offset + 4] != [0x50, 0x4b, 0x03, 0x04]
        {
            continue;
        }
        let lfh_name_len =
            u16::from_le_bytes([data[lfh_offset + 26], data[lfh_offset + 27]]) as usize;
        let lfh_extra_len =
            u16::from_le_bytes([data[lfh_offset + 28], data[lfh_offset + 29]]) as usize;
        let data_start = lfh_offset + 30 + lfh_name_len + lfh_extra_len;
        let data_end = data_start.saturating_add(comp_size);
        if data_end > data.len() {
            continue;
        }
        let raw = &data[data_start..data_end];
        // Declared-size early skip (a lying header is still caught
        // by the bounded inflate below).
        if uncomp_size > MAX_XML_ENTRY_BYTES {
            continue;
        }
        let Some(decoded) = inflate_zip_member(raw, method, &name)? else {
            continue;
        };
        if total_decoded.saturating_add(decoded.len()) > MAX_ZIP_TOTAL_BYTES {
            break;
        }
        total_decoded += decoded.len();
        out.insert(name, decoded);
    }
    Ok(out)
}

// ============================================================================
// Pure-Rust DOCX / XLSX / PPTX XML extractors
// ============================================================================

/// Extract readable paragraphs from a `.docx` file (`word/document.xml`).
pub fn extract_docx_text(bytes: &[u8]) -> std::result::Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let doc_xml = entries
        .get("word/document.xml")
        .ok_or_else(|| "word/document.xml not found in DOCX".to_owned())?;
    let xml = String::from_utf8_lossy(doc_xml);
    let mut paragraphs = Vec::new();
    for para in xml.split("</w:p>") {
        let mut line = String::new();
        for piece in extract_xml_tag_texts(para, "w:t") {
            line.push_str(&piece);
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            paragraphs.push(trimmed.to_owned());
        }
    }
    Ok(paragraphs.join("\n\n"))
}

/// Extract sheets and Markdown tables from an `.xlsx` workbook.
pub fn extract_xlsx_markdown(bytes: &[u8]) -> std::result::Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let shared_strings: Vec<String> = entries
        .get("xl/sharedStrings.xml")
        .map(|raw| {
            let xml = String::from_utf8_lossy(raw);
            xml.split("</si>")
                .filter(|chunk| chunk.contains("<si"))
                .map(|chunk| extract_xml_tag_texts(chunk, "t").join(""))
                .collect()
        })
        .unwrap_or_default();

    let mut sheet_keys: Vec<String> = entries
        .keys()
        .filter(|k| k.starts_with("xl/worksheets/sheet") && k.ends_with(".xml"))
        .cloned()
        .collect();
    sheet_keys.sort();
    if sheet_keys.is_empty() {
        return Err("no worksheets found in XLSX".into());
    }

    let mut sections = Vec::new();
    for (idx, key) in sheet_keys.iter().enumerate() {
        let xml = String::from_utf8_lossy(&entries[key]);
        let mut rows: Vec<Vec<String>> = Vec::new();
        for row_chunk in xml.split("</row>") {
            if !row_chunk.contains("<row") {
                continue;
            }
            let mut cells = Vec::new();
            for cell_chunk in row_chunk.split("</c>") {
                let Some(c_pos) = cell_chunk.rfind("<c") else {
                    continue;
                };
                // SAFETY-UTF8: `c_pos` is the byte index of `<c` in
                // `cell_chunk` per `rfind` on the same string.
                #[allow(clippy::string_slice)]
                let cell_xml = &cell_chunk[c_pos..];
                let is_shared = cell_xml.contains("t=\"s\"") || cell_xml.contains("t='s'");
                let is_inline = cell_xml.contains("t=\"inlineStr\"");
                let val = if is_inline {
                    extract_xml_tag_texts(cell_xml, "t").join("")
                } else {
                    let raw_v = extract_xml_tag_texts(cell_xml, "v").join("");
                    if is_shared {
                        raw_v
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| shared_strings.get(i))
                            .cloned()
                            .unwrap_or(raw_v)
                    } else {
                        raw_v
                    }
                };
                cells.push(val.replace('|', "\\|").trim().to_owned());
            }
            if cells.iter().any(|c| !c.is_empty()) {
                rows.push(cells);
            }
        }
        if rows.is_empty() {
            continue;
        }
        let max_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        let mut md = format!("### Sheet {}\n", idx + 1);
        for (r_i, row) in rows.iter().enumerate() {
            md.push('|');
            for c_i in 0..max_cols {
                md.push(' ');
                md.push_str(row.get(c_i).map(String::as_str).unwrap_or(""));
                md.push_str(" |");
            }
            md.push('\n');
            if r_i == 0 {
                md.push('|');
                for _ in 0..max_cols {
                    md.push_str(" --- |");
                }
                md.push('\n');
            }
        }
        sections.push(md);
    }
    Ok(sections.join("\n"))
}

/// Extract slide-by-slide text from a `.pptx` deck (`ppt/slides/slide*.xml`).
pub fn extract_pptx_text(bytes: &[u8]) -> std::result::Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let mut slide_keys: Vec<(usize, String)> = entries
        .keys()
        .filter(|k| k.starts_with("ppt/slides/slide") && k.ends_with(".xml"))
        .map(|k| {
            let num = k
                .trim_start_matches("ppt/slides/slide")
                .trim_end_matches(".xml")
                .parse::<usize>()
                .unwrap_or(usize::MAX);
            (num, k.clone())
        })
        .collect();
    slide_keys.sort_by_key(|(n, _)| *n);
    if slide_keys.is_empty() {
        return Err("no slides found in PPTX".into());
    }

    let mut slides_out = Vec::new();
    for (num, key) in slide_keys {
        let xml = String::from_utf8_lossy(&entries[&key]);
        let mut lines = Vec::new();
        for p in xml.split("</a:p>") {
            let text = extract_xml_tag_texts(p, "a:t").join("");
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_owned());
            }
        }
        if !lines.is_empty() {
            slides_out.push(format!("### Slide {num}\n{}", lines.join("\n")));
        }
    }
    Ok(slides_out.join("\n\n"))
}

// ============================================================================
// Pure-Rust PDF text extractor (raw + FlateDecode streams via miniz_oxide)
// ============================================================================

/// Extract text from a PDF byte slice in Pure Rust (handles uncompressed content
/// streams AND `/FlateDecode` zlib-compressed streams via `miniz_oxide`).
#[must_use]
pub fn extract_pdf_text(bytes: &[u8]) -> String {
    let mut chunks: Vec<String> = Vec::new();

    // 1. Scan all `stream ... endstream` blocks and inflate each with
    // a hard output limit enforced while inflating (per-stream and
    // whole-document totals), so a zip-bomb PDF stream cannot expand
    // unboundedly in memory before any size check sees it.
    let mut pos = 0;
    let mut total_inflated: usize = 0;
    while let Some(rel) = find_subslice(&bytes[pos..], b"stream") {
        if total_inflated >= MAX_PDF_TOTAL_BYTES {
            break;
        }
        let mut s = pos + rel + 6;
        if s < bytes.len() && bytes[s] == b'\r' {
            s += 1;
        }
        if s < bytes.len() && bytes[s] == b'\n' {
            s += 1;
        }
        let Some(end_rel) = find_subslice(&bytes[s..], b"endstream") else {
            break;
        };
        let raw_stream = trim_ascii_end(&bytes[s..s + end_rel]);
        let remaining = MAX_PDF_TOTAL_BYTES.saturating_sub(total_inflated);
        let limit = MAX_PDF_STREAM_BYTES.min(remaining);
        let inflated = inflate_pdf_stream(raw_stream, limit);
        total_inflated = total_inflated.saturating_add(inflated.len());
        extract_pdf_text_ops(&inflated, &mut chunks);
        pos = s + end_rel + 9;
    }

    // 2. Fallback: scan whole PDF if no streams yielded text (e.g. tiny synthetic PDFs)
    if chunks.is_empty() {
        extract_pdf_text_ops(bytes, &mut chunks);
    }

    chunks.join("\n")
}

fn extract_pdf_text_ops(stream: &[u8], out: &mut Vec<String>) {
    let text = String::from_utf8_lossy(stream);
    // Extract literal strings `( ... )` and hex strings `<...>` inside `BT ... ET` blocks
    let mut rest = text.as_ref();
    while let Some(bt) = rest.find("BT") {
        // SAFETY-UTF8: `bt + 2` crosses the ASCII `BT` matched by `find`.
        #[allow(clippy::string_slice)]
        let after_bt = &rest[bt + 2..];
        let Some(et) = after_bt.find("ET") else {
            break;
        };
        // SAFETY-UTF8: `et` is the byte index of `ET` in `after_bt` per
        // `find` on the same string.
        #[allow(clippy::string_slice)]
        let block = &after_bt[..et];
        let mut line = String::new();
        let bytes = block.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'(' {
                i += 1;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        match bytes[i] {
                            b'n' => line.push('\n'),
                            b'r' => line.push('\r'),
                            b't' => line.push('\t'),
                            c => line.push(c as char),
                        }
                    } else if bytes[i] == b'(' {
                        depth += 1;
                        line.push('(');
                    } else if bytes[i] == b')' {
                        depth -= 1;
                        if depth > 0 {
                            line.push(')');
                        }
                    } else if bytes[i].is_ascii_graphic() || bytes[i] == b' ' {
                        line.push(bytes[i] as char);
                    }
                    i += 1;
                }
            } else if bytes[i] == b'<' && i + 1 < bytes.len() && bytes[i + 1] != b'<' {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'>' {
                    i += 1;
                }
                let hex = {
                    // SAFETY-UTF8: `start`/`i` are ASCII-delimiter (`<`/`>`)
                    // positions inside `block`; hex runs are ASCII.
                    #[allow(clippy::string_slice)]
                    &block[start..i]
                };
                decode_pdf_hex_string(hex, &mut line);
                i += 1;
            } else {
                i += 1;
            }
        }
        let cleaned = line.trim();
        if !cleaned.is_empty() {
            out.push(cleaned.to_owned());
        }
        // SAFETY-UTF8: `et + 2` crosses the ASCII `ET` found by `find`.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &after_bt[et + 2..]
            }
        };
    }
}

fn decode_pdf_hex_string(hex: &str, out: &mut String) {
    let clean: Vec<u8> = hex.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    if clean.len() < 2 {
        return;
    }
    let mut bytes = Vec::with_capacity(clean.len() / 2);
    for pair in clean.chunks(2) {
        let hi = hex_val(pair[0]);
        let lo = if pair.len() == 2 { hex_val(pair[1]) } else { 0 };
        bytes.push((hi << 4) | lo);
    }
    for &b in &bytes {
        if (0x20..=0x7e).contains(&b) {
            out.push(b as char);
        }
    }
}

fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

// ============================================================================
// XML & byte helpers
// ============================================================================

fn extract_xml_tag_texts(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find(&open) {
        // SAFETY-UTF8: `pos + open.len()` crosses the ASCII `<tag`
        // matched by `find` on the same string.
        #[allow(clippy::string_slice)]
        let after = &rest[pos + open.len()..];
        // Ensure exact tag boundary (`>`, whitespace, or `/`)
        let next = after.as_bytes().first().copied().unwrap_or(0);
        if next != b'>' && next != b' ' && next != b'/' && next != b'\t' && next != b'\n' {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else {
            break;
        };
        if gt > 0 && after.as_bytes()[gt - 1] == b'/' {
            // Self-closing tag `<w:t/>`
            // SAFETY-UTF8: `gt + 1` crosses the ASCII `>` found by `find`.
            rest = {
                #[allow(clippy::string_slice)]
                {
                    &after[gt + 1..]
                }
            };
            continue;
        }
        // SAFETY-UTF8: `gt + 1` crosses the ASCII `>`.
        #[allow(clippy::string_slice)]
        let content_start = &after[gt + 1..];
        let Some(end) = content_start.find(&close) else {
            break;
        };
        // SAFETY-UTF8: `end` is the byte index of `close` in
        // `content_start` per `find` on the same string.
        #[allow(clippy::string_slice)]
        let content = &content_start[..end];
        out.push(decode_xml_entities(content));
        // SAFETY-UTF8: `end + close.len()` crosses the ASCII close tag.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &content_start[end + close.len()..]
            }
        };
    }
    out
}

fn decode_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'");
    // Numeric character refs `&#123;` / `&#x1F;`
    while let Some(start) = out.find("&#") {
        // SAFETY-UTF8: `start + 2` crosses the ASCII `&#` matched by `find`.
        #[allow(clippy::string_slice)]
        let after = &out[start + 2..];
        let Some(semi) = after.find(';') else {
            break;
        };
        // SAFETY-UTF8: `semi` is the byte index of `;` in `after` per
        // `find` on the same string.
        #[allow(clippy::string_slice)]
        let code_str = &after[..semi];
        let parsed = if let Some(hex) = code_str
            .strip_prefix('x')
            .or_else(|| code_str.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok()
        } else {
            code_str.parse::<u32>().ok()
        };
        if let Some(ch) = parsed.and_then(char::from_u32) {
            let mut next = String::with_capacity(out.len());
            // SAFETY-UTF8: `start` is a boundary per `find` on `out`.
            #[allow(clippy::string_slice)]
            let before = &out[..start];
            // SAFETY-UTF8: `semi + 1` crosses the ASCII `;` in `after`.
            #[allow(clippy::string_slice)]
            let tail = &after[semi + 1..];
            next.push_str(before);
            next.push(ch);
            next.push_str(tail);
            out = next;
        } else {
            break;
        }
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn trim_ascii_end(mut b: &[u8]) -> &[u8] {
    while let Some(&last) = b.last() {
        if last == b'\n' || last == b'\r' {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let taken: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{taken}\n... [truncated at {max_chars} chars]")
    } else {
        taken
    }
}

fn b64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 0x3f) as usize] as char);
        out.push(T[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use miniz_oxide::deflate::{compress_to_vec, compress_to_vec_zlib};

    /// Build a real minimal valid ZIP archive with DEFLATE compression for tests.
    fn build_test_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, content) in files {
            let lfh_offset = out.len() as u32;
            let compressed = compress_to_vec(content, 6);
            let name_bytes = name.as_bytes();
            // Local file header
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&8u16.to_le_bytes()); // method = DEFLATE
            out.extend_from_slice(&0u32.to_le_bytes()); // mod time/date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);

            // Central directory entry
            cd.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&8u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(content.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&lfh_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        // EOCD
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn capability_routing_sends_images_pdfs_audio_video_natively_or_falls_back_cleanly() {
        let gemini_caps =
            ModelMediaCapabilities::infer(AttachmentWire::Gemini, "gemini-2.5-pro", None);
        assert!(gemini_caps.supports_image);
        assert!(gemini_caps.supports_native_pdf);
        assert!(gemini_caps.supports_native_audio);
        assert!(gemini_caps.supports_native_video);

        // Native PNG + native PDF + native MP3 + native MP4 on Gemini
        let r_img = route_attachment("chart.png", "image/png", b"\x89PNG", &gemini_caps);
        assert_eq!(r_img.mode, AttachmentRouteMode::NativeMedia);
        assert!(
            matches!(r_img.part, ContentPart::Media { ref mime_type, .. } if mime_type == "image/png")
        );

        let r_mp3 = route_attachment("voice.mp3", "audio/mpeg", b"ID3...", &gemini_caps);
        assert_eq!(r_mp3.mode, AttachmentRouteMode::NativeMedia);

        let r_mp4 = route_attachment("clip.mp4", "video/mp4", b"ftypmp42", &gemini_caps);
        assert_eq!(r_mp4.mode, AttachmentRouteMode::NativeMedia);

        // Anthropic: native PDF & Image, graceful FallbackNotice for Video
        let claude_caps =
            ModelMediaCapabilities::infer(AttachmentWire::Anthropic, "claude-sonnet-4", None);
        assert!(claude_caps.supports_native_pdf);
        assert!(!claude_caps.supports_native_video);
        let r_vid_claude = route_attachment("demo.mp4", "video/mp4", b"ftyp", &claude_caps);
        assert_eq!(r_vid_claude.mode, AttachmentRouteMode::FallbackNotice);

        // OpenAI Chat wire: Image native, PDF automatically falls back to Pure-Rust text extraction!
        let chat_caps = ModelMediaCapabilities::infer(AttachmentWire::OpenAiChat, "gpt-4o", None);
        assert!(chat_caps.supports_image);
        assert!(!chat_caps.supports_native_pdf);

        let compressed_stream =
            compress_to_vec_zlib(b"BT /F1 12 Tf (Quarterly Revenue: 42M EUR) Tj ET", 6);
        let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode >>\nstream\n".to_vec();
        pdf.extend_from_slice(&compressed_stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");

        let r_pdf_native = route_attachment("q4.pdf", "application/pdf", &pdf, &gemini_caps);
        assert_eq!(r_pdf_native.mode, AttachmentRouteMode::NativeMedia);

        let r_pdf_fallback = route_attachment("q4.pdf", "application/pdf", &pdf, &chat_caps);
        assert_eq!(r_pdf_fallback.mode, AttachmentRouteMode::ExtractedText);
        if let ContentPart::Text { text } = r_pdf_fallback.part {
            assert!(text.contains("Quarterly Revenue: 42M EUR"), "got: {text}");
        } else {
            panic!("expected extracted text part");
        }

        // Size limit forces fallback even on native-PDF models
        let mut small_limit_caps = gemini_caps;
        small_limit_caps.max_native_pdf_bytes = 10;
        let r_pdf_oversize =
            route_attachment("big.pdf", "application/pdf", &pdf, &small_limit_caps);
        assert_eq!(r_pdf_oversize.mode, AttachmentRouteMode::ExtractedText);
    }

    #[test]
    fn pure_rust_extracts_docx_xlsx_and_pptx_containers() {
        let caps = ModelMediaCapabilities::infer(AttachmentWire::Gemini, "gemini-2.5-pro", None);

        // DOCX
        let docx_bytes = build_test_zip(&[(
            "word/document.xml",
            br#"<w:document><w:body><w:p><w:r><w:t>Hello &amp; Welcome</w:t></w:r></w:p><w:p><w:r><w:t>Second Paragraph</w:t></w:r></w:p></w:body></w:document>"#,
        )]);
        let docx_routed = route_attachment("notes.docx", "", &docx_bytes, &caps);
        assert_eq!(docx_routed.mode, AttachmentRouteMode::ExtractedText);
        if let ContentPart::Text { text } = docx_routed.part {
            assert!(text.contains("Hello & Welcome") && text.contains("Second Paragraph"));
        } else {
            panic!("expected text");
        }

        // XLSX with sharedStrings + numbers
        let xlsx_bytes = build_test_zip(&[
            (
                "xl/sharedStrings.xml",
                br#"<sst><si><t>Host</t></si><si><t>Port</t></si><si><t>edge-sw-01</t></si></sst>"#,
            ),
            (
                "xl/worksheets/sheet1.xml",
                br#"<worksheet><sheetData><row r="1"><c t="s"><v>0</v></c><c t="s"><v>1</v></c></row><row r="2"><c t="s"><v>2</v></c><c><v>8443</v></c></row></sheetData></worksheet>"#,
            ),
        ]);
        let xlsx_text = extract_xlsx_markdown(&xlsx_bytes).expect("xlsx");
        assert!(xlsx_text.contains("| Host | Port |"), "got:\n{xlsx_text}");
        assert!(
            xlsx_text.contains("| edge-sw-01 | 8443 |"),
            "got:\n{xlsx_text}"
        );

        // PPTX with 2 slides
        let pptx_bytes = build_test_zip(&[
            (
                "ppt/slides/slide1.xml",
                br#"<p:sld><a:p><a:r><a:t>Q1 Architecture Review</a:t></a:r></a:p></p:sld>"#,
            ),
            (
                "ppt/slides/slide2.xml",
                br#"<p:sld><a:p><a:r><a:t>Pure Rust Zero Sidecars</a:t></a:r></a:p></p:sld>"#,
            ),
        ]);
        let pptx_text = extract_pptx_text(&pptx_bytes).expect("pptx");
        assert!(pptx_text.contains("### Slide 1\nQ1 Architecture Review"));
        assert!(pptx_text.contains("### Slide 2\nPure Rust Zero Sidecars"));
    }

    #[test]
    fn zip_inflate_is_bounded_during_inflation_and_total_capped() {
        // One member inflating past the per-member cap is skipped
        // (bounded while inflating); a small sibling still reads.
        let bomb = vec![b'x'; MAX_XML_ENTRY_BYTES + 1];
        let zip = build_test_zip(&[
            ("word/document.xml", &bomb[..]),
            ("docProps/core.xml", b"<core/>".as_slice()),
        ]);
        let entries = read_zip_entries(&zip).expect("zip reads");
        assert!(
            !entries.contains_key("word/document.xml"),
            "oversized member skipped"
        );
        assert_eq!(
            entries.get("docProps/core.xml").map(Vec::as_slice),
            Some(b"<core/>".as_slice())
        );

        // Total cap across members: four 15 MiB members, only the
        // first three fit under the 48 MiB total.
        let chunk = |b: u8| vec![b; 15 * 1024 * 1024];
        let (a, b, c, d) = (chunk(b'a'), chunk(b'b'), chunk(b'c'), chunk(b'd'));
        let zip = build_test_zip(&[
            ("a.xml", &a[..]),
            ("b.xml", &b[..]),
            ("c.xml", &c[..]),
            ("d.xml", &d[..]),
        ]);
        let entries = read_zip_entries(&zip).expect("zip reads");
        let total: usize = entries.values().map(Vec::len).sum();
        assert!(total <= MAX_ZIP_TOTAL_BYTES, "total {total} over cap");
        assert_eq!(
            entries.len(),
            3,
            "kept entries: {:?}",
            entries.keys().collect::<Vec<_>>()
        );

        // Helper-level: a small caller limit stops output at the cap.
        let capped = inflate_pdf_stream(&compress_to_vec_zlib(&vec![b'y'; 100_000], 6), 1_024);
        assert!(
            capped.len() <= 1_024,
            "bounded output, got {}",
            capped.len()
        );
    }

    #[test]
    fn pdf_stream_inflate_is_bounded() {
        // A stream whose inflated text exceeds the per-stream cap is
        // truncated while inflating; extracted text stays bounded.
        let inner = format!(
            "BT /F1 12 Tf ({}) Tj ET",
            "z".repeat(MAX_PDF_STREAM_BYTES + 1_000_000)
        );
        let compressed = compress_to_vec_zlib(inner.as_bytes(), 6);
        let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode >>\nstream\n".to_vec();
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF");
        let text = extract_pdf_text(&pdf);
        assert!(
            text.len() <= MAX_PDF_STREAM_BYTES + 4096,
            "extracted text must stay bounded, got {} chars",
            text.len()
        );
    }
}
