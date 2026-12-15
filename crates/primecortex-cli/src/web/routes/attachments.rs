//! Chat attachment upload/download handlers (base64 payloads
//! persisted under the data dir uploads store).

use super::*;

#[derive(Deserialize)]
pub(crate) struct UploadAttachmentBody {
    pub(crate) filename: String,
    #[serde(default)]
    pub(crate) mime_type: String,
    pub(crate) data_base64: String,
}

#[derive(serde::Serialize, Deserialize)]
pub(crate) struct StoredAttachmentMeta {
    pub(crate) id: String,
    pub(crate) filename: String,
    pub(crate) mime_type: String,
    pub(crate) size_bytes: usize,
}

pub(crate) fn is_valid_attachment_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Maximum decoded attachment size (30 MiB).
pub(crate) const MAX_ATTACHMENT_BYTES: usize = 30 * 1024 * 1024;

/// Estimated decoded length of a base64 payload without decoding:
/// counts data characters (6 bits each), ignoring whitespace and
/// padding. Used to reject oversized uploads BEFORE base64 decode.
#[must_use]
pub fn estimated_decoded_len(input: &str) -> usize {
    let trimmed = input
        .split_once(";base64,")
        .map_or(input, |(_, rhs)| rhs)
        .trim();
    let data_chars = trimmed
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .count();
    data_chars * 6 / 8
}

/// Decode standard (or URL-safe) base64 with a hard decoded-size cap:
/// rejects as soon as the output would exceed `max_bytes`, instead
/// of materializing the whole payload first.
pub fn decode_std_base64_limited(input: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let trimmed = input
        .split_once(";base64,")
        .map_or(input, |(_, rhs)| rhs)
        .trim();
    if estimated_decoded_len(trimmed) > max_bytes {
        return Err("base64 payload exceeds the decoded size limit".into());
    }
    let mut out = Vec::with_capacity(trimmed.len().min(max_bytes.saturating_add(1)) * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in trimmed.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("invalid base64 payload".into()),
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
            if out.len() > max_bytes {
                return Err("base64 payload exceeds the decoded size limit".into());
            }
        }
    }
    Ok(out)
}


pub(crate) fn load_uploaded_attachment_bytes(
    data_dir: &std::path::Path,
    id: &str,
) -> Option<Vec<u8>> {
    if !is_valid_attachment_id(id) {
        return None;
    }
    std::fs::read(data_dir.join("uploads").join(format!("{id}.bin"))).ok()
}

pub(crate) async fn upload_attachment_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<UploadAttachmentBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = state
        .data_dir
        .as_ref()
        .ok_or_else(|| err_json(StatusCode::SERVICE_UNAVAILABLE, "data_dir not configured"))?;
    // Reject oversized payloads BEFORE base64 decoding completes:
    // the estimate is computed from the still-encoded string.
    if estimated_decoded_len(&body.data_base64) > MAX_ATTACHMENT_BYTES {
        return Err(err_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            "attachment exceeds 30 MiB upload limit",
        ));
    }
    let bytes = decode_std_base64_limited(&body.data_base64, MAX_ATTACHMENT_BYTES)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e))?;
    if bytes.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "empty attachment"));
    }
    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(err_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            "attachment exceeds 30 MiB upload limit",
        ));
    }
    let clean_name = body
        .filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("attachment")
        .trim()
        .to_owned();
    let filename = if clean_name.is_empty() {
        "attachment".to_owned()
    } else {
        clean_name
    };
    let mime_type = primecortex_tools::canonical_mime(&filename, &body.mime_type);
    let id = format!("att_{}", uuid::Uuid::new_v4().simple());
    let uploads_dir = dir.join("uploads");
    std::fs::create_dir_all(&uploads_dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    std::fs::write(uploads_dir.join(format!("{id}.bin")), &bytes)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let meta = StoredAttachmentMeta {
        id: id.clone(),
        filename: filename.clone(),
        mime_type: mime_type.clone(),
        size_bytes: bytes.len(),
    };
    let meta_json = serde_json::to_string(&meta).unwrap_or_default();
    let _ = std::fs::write(uploads_dir.join(format!("{id}.json")), meta_json);
    let preview_kind = if mime_type.starts_with("image/") {
        "image"
    } else if mime_type == "application/pdf" {
        "pdf"
    } else if mime_type.starts_with("audio/") {
        "audio"
    } else if mime_type.starts_with("video/") {
        "video"
    } else {
        "document"
    };
    Ok(Json(serde_json::json!({
        "id": id,
        "filename": filename,
        "mime_type": mime_type,
        "size_bytes": bytes.len(),
        "preview_kind": preview_kind,
        "download_url": format!("/api/attachments/{id}"),
    })))
}

pub(crate) async fn download_attachment_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    if !is_valid_attachment_id(&id) {
        return Err(err_json(StatusCode::BAD_REQUEST, "invalid attachment id"));
    }
    let dir = state
        .data_dir
        .as_ref()
        .ok_or_else(|| err_json(StatusCode::SERVICE_UNAVAILABLE, "data_dir not configured"))?;
    let uploads_dir = dir.join("uploads");
    let bytes = std::fs::read(uploads_dir.join(format!("{id}.bin")))
        .map_err(|_| err_json(StatusCode::NOT_FOUND, "attachment not found"))?;
    let meta: StoredAttachmentMeta =
        std::fs::read_to_string(uploads_dir.join(format!("{id}.json")))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(StoredAttachmentMeta {
                id: id.clone(),
                filename: format!("{id}.bin"),
                mime_type: "application/octet-stream".into(),
                size_bytes: bytes.len(),
            });
    let safe_disp_name: String = meta
        .filename
        .chars()
        .filter(|c| *c != '"' && *c != '\r' && *c != '\n')
        .collect();
    let disposition = if meta.mime_type.starts_with("image/") || meta.mime_type == "application/pdf"
    {
        format!("inline; filename=\"{safe_disp_name}\"")
    } else {
        format!("attachment; filename=\"{safe_disp_name}\"")
    };
    let resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, meta.mime_type)
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .body(axum::body::Body::from(bytes))
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(resp)
}
