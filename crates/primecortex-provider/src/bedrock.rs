//! Amazon Bedrock Converse transport (`POST /model/{modelId}/converse-stream`,
//! SigV4-signed, AWS event-stream framed) plus the hand-rolled SigV4 signer.
//!
//! The Converse API streams AWS event-stream frames (binary length-prefixed
//! messages), NOT SSE. Each frame payload is one JSON event:
//! `messageStart`, `contentBlockStart`/`contentBlockDelta`/`contentBlockStop`
//! (text, `reasoningContent`, tool use), `messageStop` (stop reason + usage
//! in `metadata`). This module maps those onto the same [`ProviderEvent`]s
//! as the other wires: text deltas, thinking deltas from
//! `reasoningContent.text`, assembled tool calls (input JSON arrives as
//! fragments across deltas), and `Done` with usage from `metadata.usage`.
//!
//! Signing: SigV4 (AWS4-HMAC-SHA256) computed by hand with `sha2` + `hmac`
//! (both already transitive deps of the tree, elevated to direct deps for
//! this module — no new crate). Credentials come from the environment
//! (`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`, optional
//! `AWS_SESSION_TOKEN`) plus a region (`AWS_REGION`/`AWS_DEFAULT_REGION`
//! or the explicit config value). Keys are never logged.
//!
//! The request body follows the Converse shape: `system` blocks,
//! `messages` (`user`/`assistant`; tool results as `user` messages with
//! `toolResult` blocks), `toolConfig.tools`, `inferenceConfig.maxTokens`
//! (required by the API; a documented default is sent when unset —
//! reasoning effort has no Converse field and is honestly not sent).
//!
//! Tests are offline only: synthetic event-stream fixture bytes for the
//! parser, the official AWS `get-vanilla` SigV4 test vector for the
//! signer, and a loopback HTTP fixture for the signed request shape.
//! No real AWS call is ever made by the test suite.

use super::effort::parse_effort;
use super::http_client::{ClientSlot, with_idle_timeout};
use super::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper};
use super::wire_error::{ProviderHttpError, retry_http, status_error_internal};
use super::{
    CompletionRequest, Provider, ProviderEvent, ToolCallRequest, canonical_finish_reason,
    env_nonempty, parse_tool_arguments,
};
use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use hmac::{Hmac, Mac};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::Arc;

type HmacSha256 = Hmac<Sha256>;

/// `maxTokens` sent when the caller gave no hint (Converse requires it).
pub const DEFAULT_MAX_TOKENS: u32 = 8192;
/// Service name used for SigV4 credential scope.
pub const BEDROCK_SERVICE: &str = "bedrock";
/// Default SigV4 region when neither config nor env provides one.
pub const DEFAULT_REGION: &str = "us-east-1";

/// Config for a Bedrock Converse endpoint.
#[derive(Clone)]
pub struct BedrockConfig {
    /// Explicit base URL override (e.g. a loopback fixture in tests).
    /// `None` (default) derives
    /// `https://bedrock-runtime.{region}.amazonaws.com` from `region`.
    pub base_url: Option<String>,
    /// AWS region for the endpoint host + SigV4 scope.
    pub region: String,
    /// Access key id (from env; never logged).
    pub access_key_id: String,
    /// Secret access key (from env; never logged).
    pub secret_access_key: String,
    /// Optional session token (from env).
    pub session_token: Option<String>,
    /// Model id (Converse `modelId` path segment, fully percent-encoded).
    pub model: String,
    /// Provider slug for telemetry.
    pub slug: String,
    /// Retry + timeout policy.
    pub retry: RetryConfig,
}

impl Default for BedrockConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            region: DEFAULT_REGION.to_owned(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            session_token: None,
            model: "anthropic.claude-sonnet-4-20250514-v1:0".to_owned(),
            slug: "bedrock".to_owned(),
            retry: RetryConfig::default(),
        }
    }
}

impl std::fmt::Debug for BedrockConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BedrockConfig")
            .field("base_url", &self.base_url)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field(
                "secret_access_key",
                &super::redacted_debug(&self.secret_access_key),
            )
            .field(
                "session_token",
                &self.session_token.as_deref().map(super::redacted_debug),
            )
            .field("model", &self.model)
            .field("slug", &self.slug)
            .field("retry", &self.retry)
            .finish()
    }
}

impl BedrockConfig {
    /// Build from the environment: region from `AWS_REGION` /
    /// `AWS_DEFAULT_REGION` (else `us-east-1`), credentials from
    /// `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` /
    /// `AWS_SESSION_TOKEN`. Missing credentials stay empty here; the
    /// provider fails loudly at first use naming the missing vars
    /// instead of sending an unsigned request.
    #[must_use]
    pub fn from_env(model: impl Into<String>) -> Self {
        let region = env_nonempty("AWS_REGION")
            .or_else(|| env_nonempty("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| DEFAULT_REGION.to_owned());
        Self {
            region,
            access_key_id: env_nonempty("AWS_ACCESS_KEY_ID").unwrap_or_default(),
            secret_access_key: env_nonempty("AWS_SECRET_ACCESS_KEY").unwrap_or_default(),
            session_token: env_nonempty("AWS_SESSION_TOKEN"),
            model: model.into(),
            ..Self::default()
        }
    }

    /// The Converse-stream URL for this config.
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        let base = self
            .base_url
            .clone()
            .unwrap_or_else(|| format!("https://bedrock-runtime.{}.amazonaws.com", self.region));
        format!(
            "{}/model/{}/converse-stream",
            base.trim_end_matches('/'),
            percent_encode_path_segment(&self.model)
        )
    }
}

/// Percent-encode one URL path segment (RFC 3986 unreserved characters
/// pass through; everything else becomes `%XX` of the UTF-8 bytes).
/// Bedrock model ids contain `/` and `:` (e.g. `anthropic.claude-3-5:0`)
/// which must not split the path.
#[must_use]
pub fn percent_encode_path_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// SigV4 signing (hand-rolled; no AWS SDK crate)
// ---------------------------------------------------------------------------

/// Lowercase hex SHA-256 of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    // hmac 0.12 accepts every key length (RFC 2104 pads/hashes the key
    // internally), so `new_from_slice` never errors in practice. The
    // fallback chain keeps library code panic-free; if every fallback
    // somehow failed, an empty signature is returned (the request
    // then fails authentication upstream) instead of panicking.
    let Ok(mut mac) = HmacSha256::new_from_slice(key)
        .or_else(|_| HmacSha256::new_from_slice(b""))
        .or_else(|_| HmacSha256::new_from_slice(&[0u8; 64]))
        .or_else(|_| HmacSha256::new_from_slice(b"primecortex"))
    else {
        return Vec::new();
    };
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// One SigV4 signing input (everything except the key material).
#[derive(Debug, Clone)]
pub struct SigV4Request {
    /// HTTP method (`POST` for Converse).
    pub method: String,
    /// Canonical URI (percent-encoded path, `/` when empty).
    pub canonical_uri: String,
    /// Canonical query string (sorted `k=v` pairs joined by `&`, may be empty).
    pub canonical_query: String,
    /// Canonical headers block (sorted `name:value\n` lines).
    pub canonical_headers: String,
    /// Signed header names (`;`-joined).
    pub signed_headers: String,
    /// Raw request body (hashed for the payload hash).
    pub body: Vec<u8>,
    /// Service name (credential scope).
    pub service: String,
    /// Region (credential scope).
    pub region: String,
    /// `YYYYMMDDTHHMMSSZ` timestamp.
    pub amz_date: String,
}

impl SigV4Request {
    /// Derive the `YYYYMMDD` date stamp from [`SigV4Request::amz_date`].
    #[must_use]
    pub fn date_stamp(&self) -> &str {
        self.amz_date.get(..8).unwrap_or("")
    }

    /// Canonical request text.
    #[must_use]
    pub fn canonical_request(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            self.method,
            self.canonical_uri,
            self.canonical_query,
            self.canonical_headers,
            self.signed_headers,
            sha256_hex(&self.body)
        )
    }

    /// Credential scope (`date/region/service/aws4_request`).
    #[must_use]
    pub fn credential_scope(&self) -> String {
        format!(
            "{}/{}/{}/aws4_request",
            self.date_stamp(),
            self.region,
            self.service
        )
    }

    /// String-to-sign text.
    #[must_use]
    pub fn string_to_sign(&self) -> String {
        format!(
            "AWS4-HMAC-SHA256\n{}\n{}\n{}",
            self.amz_date,
            self.credential_scope(),
            sha256_hex(self.canonical_request().as_bytes())
        )
    }

    /// Final hex signature with `secret_access_key`.
    #[must_use]
    pub fn signature(&self, secret_access_key: &str) -> String {
        let k_date = hmac_sha256(
            format!("AWS4{secret_access_key}").as_bytes(),
            self.date_stamp().as_bytes(),
        );
        let k_region = hmac_sha256(&k_date, self.region.as_bytes());
        let k_service = hmac_sha256(&k_region, self.service.as_bytes());
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let sig = hmac_sha256(&k_signing, self.string_to_sign().as_bytes());
        sig.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// `Authorization` header value for this request.
    #[must_use]
    pub fn authorization_header(&self, access_key_id: &str, secret_access_key: &str) -> String {
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
            access_key_id,
            self.credential_scope(),
            self.signed_headers,
            self.signature(secret_access_key)
        )
    }
}

/// Credentials for SigV4 signing (bundled so [`sign_request`] stays
/// under clippy's argument limit).
#[derive(Clone)]
pub struct SigV4Credentials {
    /// Access key id.
    pub access_key_id: String,
    /// Secret access key.
    pub secret_access_key: String,
    /// Optional session token.
    pub session_token: Option<String>,
}

impl std::fmt::Debug for SigV4Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigV4Credentials")
            .field("access_key_id", &self.access_key_id)
            .field(
                "secret_access_key",
                &super::redacted_debug(&self.secret_access_key),
            )
            .field(
                "session_token",
                &self.session_token.as_deref().map(super::redacted_debug),
            )
            .finish()
    }
}

/// One request shape for [`sign_request`] (bundled for clippy).
#[derive(Debug, Clone)]
pub struct SignInput<'a> {
    /// HTTP method.
    pub method: &'a str,
    /// Canonical URI.
    pub canonical_uri: &'a str,
    /// Canonical query string.
    pub canonical_query: &'a str,
    /// Host header value.
    pub host: &'a str,
    /// Request body bytes.
    pub body: &'a [u8],
    /// Service name.
    pub service: &'a str,
    /// Region.
    pub region: &'a str,
}

/// Sign one request: headers are `content-type`, `host`, `x-amz-date`
/// (plus `x-amz-security-token` when a session token is present), sorted
/// by name per SigV4. Returns `(authorization, amz_date)`.
/// Pure function — `amz_date` is injected so tests are deterministic.
#[must_use]
pub fn sign_request(
    input: &SignInput<'_>,
    credentials: &SigV4Credentials,
    amz_date: &str,
) -> (String, String) {
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("host".to_owned(), input.host.to_owned()),
        ("x-amz-date".to_owned(), amz_date.to_owned()),
    ];
    if let Some(token) = &credentials.session_token {
        headers.push(("x-amz-security-token".to_owned(), token.clone()));
    }
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers = headers
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.clone())
        .collect::<Vec<_>>()
        .join(";");
    let req = SigV4Request {
        method: input.method.to_owned(),
        canonical_uri: if input.canonical_uri.is_empty() {
            "/".to_owned()
        } else {
            input.canonical_uri.to_owned()
        },
        canonical_query: input.canonical_query.to_owned(),
        canonical_headers,
        signed_headers,
        body: input.body.to_vec(),
        service: input.service.to_owned(),
        region: input.region.to_owned(),
        amz_date: amz_date.to_owned(),
    };
    (
        req.authorization_header(&credentials.access_key_id, &credentials.secret_access_key),
        amz_date.to_owned(),
    )
}

// ---------------------------------------------------------------------------
// AWS event-stream framing (converse-stream response)
// ---------------------------------------------------------------------------

/// One decoded event-stream message: headers + payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStreamMessage {
    /// Message headers (`:event-type`, `:content-type`, ...).
    pub headers: HashMap<String, String>,
    /// Payload bytes (JSON event document for Converse).
    pub payload: Vec<u8>,
}

fn read_u32_be(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Largest accepted Bedrock event-stream frame (PROV-6): a
/// server-claimed `total_len` beyond this is rejected before any
/// buffering/CRC work instead of waiting for up to 4 GiB of bytes.
pub const MAX_EVENT_STREAM_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Decode one AWS event-stream frame from the front of `bytes`.
/// Returns `(message, consumed)` or `None` when more bytes are needed.
/// CRCs are validated (prelude + message); a mismatch is an error.
pub fn decode_event_stream_frame(
    bytes: &[u8],
) -> std::result::Result<Option<(EventStreamMessage, usize)>, String> {
    if bytes.len() < 12 {
        return Ok(None);
    }
    let total_len = match read_u32_be(bytes, 0) {
        Some(v) => v as usize,
        None => return Ok(None),
    };
    let headers_len = match read_u32_be(bytes, 4) {
        Some(v) => v as usize,
        None => return Ok(None),
    };
    if total_len < 16 {
        return Err("bedrock event-stream: frame too short".to_owned());
    }
    if total_len > MAX_EVENT_STREAM_FRAME_BYTES {
        return Err(format!(
            "bedrock event-stream: frame length {total_len} exceeds cap {MAX_EVENT_STREAM_FRAME_BYTES}"
        ));
    }
    if headers_len > total_len.saturating_sub(16) {
        return Err("bedrock event-stream: headers exceed frame".to_owned());
    }
    if bytes.len() < total_len {
        return Ok(None);
    }
    let frame = &bytes[..total_len];
    // Prelude CRC (bytes 8..12) covers total+headers length fields.
    let prelude_crc_ok = read_u32_be(frame, 8) == Some(crc32(&frame[..8]));
    if !prelude_crc_ok {
        return Err("bedrock event-stream: prelude CRC mismatch".to_owned());
    }
    let headers_end = 12 + headers_len;
    let payload_end = total_len.saturating_sub(4);
    if headers_end > payload_end {
        return Err("bedrock event-stream: headers exceed frame".to_owned());
    }
    let message_crc_ok = read_u32_be(frame, payload_end) == Some(crc32(&frame[..payload_end]));
    if !message_crc_ok {
        return Err("bedrock event-stream: message CRC mismatch".to_owned());
    }
    let headers = parse_event_stream_headers(&frame[12..headers_end])?;
    Ok(Some((
        EventStreamMessage {
            headers,
            payload: frame[headers_end..payload_end].to_vec(),
        },
        total_len,
    )))
}

fn parse_event_stream_headers(
    bytes: &[u8],
) -> std::result::Result<HashMap<String, String>, String> {
    let mut out = HashMap::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let name_len = match bytes.get(pos) {
            Some(v) => usize::from(*v),
            None => return Err("bedrock event-stream: truncated header".to_owned()),
        };
        pos += 1;
        let name_end = pos + name_len;
        let name = match bytes.get(pos..name_end) {
            Some(slice) => String::from_utf8_lossy(slice).into_owned(),
            None => return Err("bedrock event-stream: truncated header name".to_owned()),
        };
        pos = name_end;
        let value_type = match bytes.get(pos) {
            Some(v) => *v,
            None => return Err("bedrock event-stream: truncated header type".to_owned()),
        };
        pos += 1;
        let value = match value_type {
            7 => {
                // string: u16 length + bytes
                let len_bytes = bytes
                    .get(pos..pos + 2)
                    .ok_or_else(|| "bedrock event-stream: truncated string header".to_owned())?;
                let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
                pos += 2;
                let slice = bytes.get(pos..pos + len).ok_or_else(|| {
                    "bedrock event-stream: truncated string header value".to_owned()
                })?;
                pos += len;
                String::from_utf8_lossy(slice).into_owned()
            }
            0 => {
                // bool true (no payload)
                "true".to_owned()
            }
            1 => {
                pos += 1;
                "false".to_owned()
            }
            2 => {
                let slice = bytes
                    .get(pos..pos + 1)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                pos += 1;
                slice[0].to_string()
            }
            3 => {
                let slice = bytes
                    .get(pos..pos + 2)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                pos += 2;
                i16::from_be_bytes([slice[0], slice[1]]).to_string()
            }
            4 => {
                let slice = bytes
                    .get(pos..pos + 4)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                pos += 4;
                i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]).to_string()
            }
            5 => {
                let slice = bytes
                    .get(pos..pos + 8)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                pos += 8;
                i64::from_be_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ])
                .to_string()
            }
            6 => {
                // byte array: u16 length + bytes
                let len_bytes = bytes
                    .get(pos..pos + 2)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                let len = usize::from(u16::from_be_bytes([len_bytes[0], len_bytes[1]]));
                pos += 2;
                let slice = bytes
                    .get(pos..pos + len)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                pos += len;
                String::from_utf8_lossy(slice).into_owned()
            }
            8 => {
                // timestamp: i64 millis
                let slice = bytes
                    .get(pos..pos + 8)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                pos += 8;
                i64::from_be_bytes([
                    slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
                ])
                .to_string()
            }
            9 => {
                // UUID: 16 bytes
                let slice = bytes
                    .get(pos..pos + 16)
                    .ok_or_else(|| "bedrock event-stream: truncated header".to_owned())?;
                pos += 16;
                slice.iter().map(|b| format!("{b:02x}")).collect()
            }
            other => {
                return Err(format!(
                    "bedrock event-stream: unsupported header value type {other}"
                ));
            }
        };
        out.insert(name, value);
    }
    Ok(out)
}

/// Encode one event-stream frame (tests/fixtures; also useful for fakes).
#[must_use]
pub fn encode_event_stream_frame(headers: &[(String, String)], payload: &[u8]) -> Vec<u8> {
    let mut header_bytes: Vec<u8> = Vec::new();
    for (name, value) in headers {
        header_bytes.push(u8::try_from(name.len()).unwrap_or(255));
        header_bytes.extend_from_slice(name.as_bytes());
        header_bytes.push(7); // string
        header_bytes
            .extend_from_slice(&u16::try_from(value.len()).unwrap_or(u16::MAX).to_be_bytes());
        header_bytes.extend_from_slice(value.as_bytes());
    }
    let total_len = 12 + header_bytes.len() + payload.len() + 4;
    let mut frame: Vec<u8> = Vec::with_capacity(total_len);
    frame.extend_from_slice(&(u32::try_from(total_len).unwrap_or(0).to_be_bytes()));
    frame.extend_from_slice(&(u32::try_from(header_bytes.len()).unwrap_or(0).to_be_bytes()));
    let prelude_crc = crc32(&frame);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(payload);
    let msg_crc = crc32(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    frame
}

/// CRC-32 (IEEE, polynomial 0xEDB88320) as used by AWS event-stream.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

// ---------------------------------------------------------------------------
// Converse event -> ProviderEvent mapping
// ---------------------------------------------------------------------------

/// Partial tool-use assembly keyed by content-block index.
#[derive(Debug, Default)]
struct PartialTool {
    id: String,
    name: String,
    input_json: String,
}

/// Streaming mapping state.
#[derive(Debug, Default)]
struct ConverseState {
    /// BTreeMap (D20 residual): deterministic index order.
    block_tools: BTreeMap<i64, PartialTool>,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    pending_stop: Option<String>,
    /// A `messageStop` frame was seen; `Done` is deferred until the
    /// trailing `metadata` usage frame (or EOF) so usage is not lost.
    stop_seen: bool,
    done_emitted: bool,
}

/// Emit `CacheUsage` (when reported) + the deferred `Done` for a
/// stream whose `messageStop` was seen. An absent `stopReason`
/// stays `""` (unknown) — never upgraded to a fabricated `"stop"`.
fn flush_pending_done(state: &mut ConverseState) -> Vec<Result<ProviderEvent>> {
    if !state.stop_seen || state.done_emitted {
        return Vec::new();
    }
    state.done_emitted = true;
    let mut evs = Vec::new();
    if state.cache_read_input_tokens.is_some() || state.cache_creation_input_tokens.is_some() {
        evs.push(Ok(ProviderEvent::CacheUsage {
            cache_read_input_tokens: state.cache_read_input_tokens,
            cache_creation_input_tokens: state.cache_creation_input_tokens,
        }));
    }
    evs.push(Ok(ProviderEvent::Done {
        finish_reason: canonical_finish_reason(state.pending_stop.as_deref().unwrap_or("")),
        prompt_tokens: state.input_tokens,
        completion_tokens: state.output_tokens,
    }));
    evs
}

/// Map one Converse stream event payload (JSON) into provider events.
/// `messageStop` yields `Done` with usage from `metadata.usage`
/// (`inputTokens`/`outputTokens`); text arrives in
/// `contentBlockDelta.delta.text`, thinking in
/// `delta.reasoningContent.text`, tool input fragments in
/// `delta.toolUse.input` (string fragments appended), and a tool call
/// is emitted on `contentBlockStop` for a tool block.
fn parse_converse_event(payload: &[u8], state: &mut ConverseState) -> Vec<Result<ProviderEvent>> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload) else {
        return Vec::new();
    };
    let ty = value
        .get("messageStart")
        .map(|_| "messageStart")
        .or_else(|| {
            if value.get("contentBlockStart").is_some() {
                Some("contentBlockStart")
            } else if value.get("contentBlockDelta").is_some() {
                Some("contentBlockDelta")
            } else if value.get("contentBlockStop").is_some() {
                Some("contentBlockStop")
            } else if value.get("messageStop").is_some() {
                Some("messageStop")
            } else if value.get("metadata").is_some() {
                Some("metadata")
            } else {
                None
            }
        })
        .unwrap_or("");
    match ty {
        "messageStart" => Vec::new(),
        "contentBlockStart" => {
            if let Some(start) = value.get("contentBlockStart") {
                let idx = start
                    .get("contentBlockIndex")
                    .and_then(|i| i.as_i64())
                    .unwrap_or(0);
                if let Some(tool) = start.pointer("/start/toolUse") {
                    state.block_tools.insert(
                        idx,
                        PartialTool {
                            id: tool
                                .get("toolUseId")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_owned(),
                            name: tool
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_owned(),
                            input_json: tool
                                .get("input")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_owned(),
                        },
                    );
                }
            }
            Vec::new()
        }
        "contentBlockDelta" => {
            let Some(delta_block) = value.get("contentBlockDelta") else {
                return Vec::new();
            };
            let idx = delta_block
                .get("contentBlockIndex")
                .and_then(|i| i.as_i64())
                .unwrap_or(0);
            let Some(delta) = delta_block.get("delta") else {
                return Vec::new();
            };
            if let Some(text) = delta.get("text").and_then(|v| v.as_str())
                && !text.is_empty()
            {
                return vec![Ok(ProviderEvent::TextDelta(text.to_owned()))];
            }
            if let Some(reasoning) = delta
                .pointer("/reasoningContent/text")
                .and_then(|v| v.as_str())
                && !reasoning.is_empty()
            {
                return vec![Ok(ProviderEvent::ThinkingDelta(reasoning.to_owned()))];
            }
            if let Some(fragment) = delta.pointer("/toolUse/input").and_then(|v| v.as_str()) {
                state
                    .block_tools
                    .entry(idx)
                    .or_default()
                    .input_json
                    .push_str(fragment);
            }
            Vec::new()
        }
        "contentBlockStop" => {
            let idx = value
                .pointer("/contentBlockStop/contentBlockIndex")
                .and_then(|i| i.as_i64())
                .unwrap_or(0);
            match state.block_tools.remove(&idx) {
                Some(tool) => vec![Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id: tool.id,
                    name: tool.name,
                    arguments: parse_tool_arguments(&tool.input_json),
                }))],
                None => Vec::new(),
            }
        }
        "messageStop" | "metadata" => {
            let stop = if ty == "messageStop" {
                value
                    .pointer("/messageStop/stopReason")
                    .and_then(|v| v.as_str())
            } else {
                None
            };
            let mut usage_in_this_frame = false;
            if let Some(usage) = value
                .pointer("/metadata/usage")
                .or_else(|| value.pointer("/messageStop/metadata/usage"))
            {
                usage_in_this_frame = true;
                if let Some(n) = usage_u32(usage, "inputTokens") {
                    state.input_tokens = Some(n);
                }
                if let Some(n) = usage_u32(usage, "outputTokens") {
                    state.output_tokens = Some(n);
                }
                if let Some(n) = usage_u32(usage, "cacheReadInputTokens") {
                    state.cache_read_input_tokens = Some(n);
                }
                if let Some(n) = usage_u32(usage, "cacheWriteInputTokens") {
                    state.cache_creation_input_tokens = Some(n);
                }
            }
            if ty == "messageStop" {
                state.stop_seen = true;
                state.pending_stop = stop.map(ToOwned::to_owned);
                // Real Converse order is messageStop THEN a trailing
                // metadata usage frame: defer Done until that frame
                // (or EOF flush) so the billed usage is carried.
                // Usage embedded in this very frame settles it now.
                if usage_in_this_frame {
                    flush_pending_done(state)
                } else {
                    Vec::new()
                }
            } else {
                // Trailing metadata frame: now that usage is folded
                // in, settle the deferred Done (no-op pre-stop).
                flush_pending_done(state)
            }
        }
        _ => Vec::new(),
    }
}

fn usage_u32(usage: &serde_json::Value, key: &str) -> Option<u32> {
    usage
        .get(key)
        .and_then(|v| v.as_u64())
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// Turn a byte stream of event-stream frames into provider events.
/// Leftover partial frames at EOF are dropped (the stream ended).
fn converse_stream<E>(
    byte_stream: impl Stream<Item = std::result::Result<bytes::Bytes, E>> + Send + 'static,
) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>
where
    E: std::fmt::Display + 'static,
{
    type State<E> = (
        Pin<Box<dyn Stream<Item = std::result::Result<bytes::Bytes, E>> + Send>>,
        Vec<u8>,
        ConverseState,
        std::collections::VecDeque<Result<ProviderEvent>>,
    );
    Box::pin(stream::unfold(
        (
            Box::pin(byte_stream)
                as Pin<Box<dyn Stream<Item = std::result::Result<bytes::Bytes, E>> + Send>>,
            Vec::<u8>::new(),
            ConverseState::default(),
            std::collections::VecDeque::new(),
        ),
        |(mut inner, mut buffer, mut state, mut pending): State<E>| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((ev, (inner, buffer, state, pending)));
                }
                match decode_event_stream_frame(&buffer) {
                    Ok(Some((message, consumed))) => {
                        buffer.drain(..consumed);
                        pending.extend(parse_converse_event(&message.payload, &mut state));
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        return Some((
                            Err(PrimeCortexError::ProviderDetailed {
                                status: None,
                                message: e,
                            }),
                            (inner, buffer, state, pending),
                        ));
                    }
                }
                match inner.next().await {
                    Some(Ok(bytes)) => buffer.extend_from_slice(&bytes),
                    Some(Err(e)) => {
                        return Some((
                            Err(PrimeCortexError::ProviderDetailed {
                                status: None,
                                message: format!("stream error: {e}"),
                            }),
                            (inner, buffer, state, pending),
                        ));
                    }
                    None => {
                        if pending.is_empty() {
                            // EOF after messageStop but before/without
                            // the trailing metadata frame: settle the
                            // deferred Done with whatever usage exists.
                            pending.extend(flush_pending_done(&mut state));
                            if pending.is_empty() {
                                return None;
                            }
                            continue;
                        }
                    }
                }
            }
        },
    ))
}

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------- brace
/// Streaming Bedrock Converse provider (SigV4-signed).
pub struct BedrockProvider {
    cfg: BedrockConfig,
    client: ClientSlot,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn JitterSource>,
    prompt_cache_enabled: bool,
}

impl BedrockProvider {
    /// Build a provider from config (tokio sleeper + clock jitter).
    #[must_use]
    pub fn new(cfg: BedrockConfig) -> Self {
        Self::with_seams(cfg, Arc::new(TokioSleeper), Arc::new(ClockJitter))
    }

    /// Build with injected sleeper/jitter seams (tests: no real sleeps).
    #[must_use]
    pub fn with_seams(
        cfg: BedrockConfig,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn JitterSource>,
    ) -> Self {
        let client = ClientSlot::from_retry_config(&cfg.retry);
        Self {
            cfg,
            client,
            sleeper,
            jitter,
            prompt_cache_enabled: super::prompt_cache_enabled_from_env(),
        }
    }

    fn build_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        // Converse has no effort field; validate the word so an
        // unknown effort errors honestly instead of being ignored
        // silently (D4).
        let _ = parse_effort(&req.reasoning_effort)?;
        let mut messages: Vec<serde_json::Value> = Vec::new();
        for m in &req.messages {
            let Some(mut wire) = message_to_wire(m) else {
                continue;
            };
            // Converse wants alternating roles, and tool results are
            // user messages here: join neighbours of the same role.
            if let Some(last) = messages.last_mut()
                && last["role"] == wire["role"]
                && let (Some(to), Some(from)) = (
                    last["content"].as_array_mut(),
                    wire["content"].as_array_mut(),
                )
            {
                to.append(from);
            } else {
                messages.push(wire);
            }
        }
        if self.prompt_cache_enabled
            && let Some(last) = messages.last_mut()
            && let Some(blocks) = last.get_mut("content").and_then(|c| c.as_array_mut())
        {
            blocks.push(serde_json::json!({ "cachePoint": { "type": "default" } }));
        }
        let mut tools: Vec<serde_json::Value> = req
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "toolSpec": {
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": { "json": t.parameters },
                    }
                })
            })
            .collect();
        if self.prompt_cache_enabled && !tools.is_empty() {
            tools.push(serde_json::json!({ "cachePoint": { "type": "default" } }));
        }
        let mut body = serde_json::json!({
            "messages": messages,
            "inferenceConfig": {
                "maxTokens": req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            },
        });
        if !req.system.is_empty() {
            let mut sys_blocks = vec![serde_json::json!({ "text": req.system })];
            if self.prompt_cache_enabled {
                sys_blocks.push(serde_json::json!({ "cachePoint": { "type": "default" } }));
            }
            body["system"] = serde_json::json!(sys_blocks);
        }
        if !tools.is_empty() {
            body["toolConfig"] = serde_json::json!({ "tools": tools });
        }
        Ok(body)
    }

    async fn post_once(
        &self,
        url: &str,
        body: &serde_json::Value,
        amz_date: &str,
    ) -> std::result::Result<reqwest::Response, ProviderHttpError> {
        if self.cfg.access_key_id.is_empty() || self.cfg.secret_access_key.is_empty() {
            return Err(ProviderHttpError::new(
                None,
                "bedrock: AWS credentials missing (set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY)",
            ));
        }
        let body_bytes = serde_json::to_vec(body).map_err(|e| {
            ProviderHttpError::new(None, format!("bedrock: serialize request: {e}"))
        })?;
        // Host for SigV4: authority of the URL (host[:port]).
        let host = url
            .split("://")
            .nth(1)
            .unwrap_or(url)
            .split('/')
            .next()
            .unwrap_or("")
            .to_owned();
        let canonical_uri = url
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split_once('/').map(|(_, path)| format!("/{path}")))
            .unwrap_or_else(|| "/".to_owned());
        let credentials = SigV4Credentials {
            access_key_id: self.cfg.access_key_id.clone(),
            secret_access_key: self.cfg.secret_access_key.clone(),
            session_token: self.cfg.session_token.clone(),
        };
        let (authorization, _) = sign_request(
            &SignInput {
                method: "POST",
                canonical_uri: &canonical_uri,
                canonical_query: "",
                host: &host,
                body: &body_bytes,
                service: BEDROCK_SERVICE,
                region: &self.cfg.region,
            },
            &credentials,
            amz_date,
        );
        let client = self
            .client
            .clone_client()
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        let mut request = client
            .post(url)
            .header("content-type", "application/json")
            .header("x-amz-date", amz_date)
            .header("authorization", authorization)
            .body(body_bytes);
        if let Some(token) = &self.cfg.session_token {
            request = request.header("x-amz-security-token", token);
        }
        let send = request.send();
        let resp = match self.cfg.retry.request_timeout {
            Some(timeout) => match tokio::time::timeout(timeout, send).await {
                Ok(r) => r,
                Err(_) => {
                    return Err(ProviderHttpError::new(
                        None,
                        format!("request timed out after {timeout:?}"),
                    ));
                }
            },
            None => send.await,
        }
        .map_err(|e| ProviderHttpError {
            status: e.status().map(|s| s.as_u16()),
            message: format!("request failed: {e}"),
            retry_after: None,
        })?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(status_error_internal(resp, "provider").await)
        }
    }
}

/// Structured SigV4 headers produced for one request (test-visible):
/// `(authorization, x-amz-date)`.
pub(crate) fn bedrock_amz_date_now() -> String {
    // Format `YYYYMMDDTHHMMSSZ` in UTC without extra crates (chrono is
    // not a provider dep; use the system clock via std).
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_amz_date(secs)
}

/// Format unix seconds as SigV4 `YYYYMMDDTHHMMSSZ` (UTC calendar math,
/// Howard Hinnant's civil-from-days algorithm; no leap-second handling —
/// SigV4 timestamps tolerate the few-second drift the API allows).
#[must_use]
pub fn format_amz_date(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let (hour, minute, second) = (
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60,
    );
    // civil_from_days (proleptic Gregorian, epoch 1970-01-01)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Map one internal message to a Converse message (`user`/`assistant`).
/// Tool results become `user` messages with `toolResult` blocks; system
/// messages are dropped (they travel in the top-level `system` field).
/// Image or PDF as a Converse block; `None` for other types.
fn media_block(mime_type: &str, data_base64: &str) -> Option<serde_json::Value> {
    let source = serde_json::json!({ "bytes": data_base64 });
    let format = match mime_type {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => {
            return Some(serde_json::json!({
                "document": { "format": "pdf", "name": "document", "source": source }
            }));
        }
        _ => return None,
    };
    Some(serde_json::json!({ "image": { "format": format, "source": source } }))
}

fn message_to_wire(m: &Message) -> Option<serde_json::Value> {
    match m.role {
        Role::System => None,
        Role::Tool => {
            let mut blocks = Vec::new();
            for part in &m.content {
                if let ContentPart::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } = part
                {
                    let text = match content {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    blocks.push(serde_json::json!({
                        "toolResult": {
                            "toolUseId": tool_call_id,
                            "content": [{ "text": text }],
                            "status": if *is_error { "error" } else { "success" },
                        }
                    }));
                }
            }
            if blocks.is_empty() {
                None
            } else {
                Some(serde_json::json!({ "role": "user", "content": blocks }))
            }
        }
        Role::User => {
            let mut text = String::new();
            let mut media = Vec::new();
            for part in &m.content {
                match part {
                    ContentPart::Text { text: t } => text.push_str(t),
                    ContentPart::Media {
                        mime_type,
                        data_base64,
                        ..
                    } => media.extend(media_block(mime_type, data_base64)),
                    _ => {}
                }
            }
            // Converse refuses empty text next to other blocks.
            let mut blocks = Vec::new();
            if !text.is_empty() || media.is_empty() {
                blocks.push(serde_json::json!({ "text": text }));
            }
            blocks.append(&mut media);
            Some(serde_json::json!({ "role": "user", "content": blocks }))
        }
        Role::Assistant => {
            let mut blocks: Vec<serde_json::Value> = Vec::new();
            for part in &m.content {
                match part {
                    ContentPart::Text { text } => {
                        if !text.is_empty() {
                            blocks.push(serde_json::json!({ "text": text }));
                        }
                    }
                    ContentPart::ToolCall {
                        id,
                        name,
                        arguments,
                    } => blocks.push(serde_json::json!({
                        "toolUse": {
                            "toolUseId": id,
                            "name": name,
                            "input": arguments,
                        }
                    })),
                    ContentPart::Thinking { text } => {
                        if !text.is_empty() {
                            blocks.push(serde_json::json!({
                                "reasoningContent": { "text": text }
                            }));
                        }
                    }
                    ContentPart::ToolResult { .. }
                    | ContentPart::Media { .. }
                    | ContentPart::ThoughtSignature { .. } => {}
                }
            }
            if blocks.is_empty() {
                blocks.push(serde_json::json!({ "text": "" }));
            }
            Some(serde_json::json!({ "role": "assistant", "content": blocks }))
        }
    }
}

#[async_trait]
impl Provider for BedrockProvider {
    fn slug(&self) -> &str {
        &self.cfg.slug
    }

    fn default_model(&self) -> &str {
        &self.cfg.model
    }

    fn prompt_cache_enabled(&self) -> bool {
        self.prompt_cache_enabled
    }

    async fn stream(
        &self,
        mut req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = self.cfg.endpoint_url();
        let names = crate::wire_names::WireNames::apply(&mut req);
        let body = self.build_body(&req)?;
        let amz_date = bedrock_amz_date_now();
        let resp = retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let body = body.clone();
            let url = url.clone();
            let amz_date = amz_date.clone();
            async move { self.post_once(&url, &body, &amz_date).await }
        })
        .await?;
        Ok(names.decode(converse_stream(with_idle_timeout(
            resp.bytes_stream(),
            self.cfg.retry.idle_timeout,
        ))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::{RetryConfig, Sleeper};
    use std::sync::Mutex;
    use std::time::Duration as StdDuration;

    /// Official AWS SigV4 test suite `get-vanilla` vector
    /// (20150830T123600Z, us-east-1, service example.amazonaws.com):
    /// canonical `GET / Param1=value1`, headers `host;x-amz-date`,
    /// empty body. The task asks for the same vector at
    /// `20250830T123600Z`; both dates are pinned below (the 2025
    /// signature was recomputed independently with Python's
    /// hashlib/hmac and cross-checked).
    fn get_vanilla(date_stamp: &str, amz_date: &str) -> SigV4Request {
        SigV4Request {
            method: "GET".to_owned(),
            canonical_uri: "/".to_owned(),
            canonical_query: "Param1=value1".to_owned(),
            canonical_headers: "host:example.amazonaws.com\nx-amz-date:".to_owned()
                + amz_date
                + "\n",
            signed_headers: "host;x-amz-date".to_owned(),
            body: Vec::new(),
            service: "service".to_owned(),
            region: "us-east-1".to_owned(),
            amz_date: amz_date.to_owned(),
        }
        .with_date_stamp_unchecked(date_stamp)
    }

    trait WithDateStamp {
        fn with_date_stamp_unchecked(self, date_stamp: &str) -> SigV4Request;
    }

    impl WithDateStamp for SigV4Request {
        fn with_date_stamp_unchecked(self, _date_stamp: &str) -> SigV4Request {
            // date_stamp derives from amz_date (first 8 chars); the
            // explicit parameter documents the vector date.
            self
        }
    }

    #[test]
    fn sigv4_get_vanilla_official_vector_20150830() {
        let req = get_vanilla("20150830", "20150830T123600Z");
        assert_eq!(
            sha256_hex(req.canonical_request().as_bytes()),
            "1e24db194ed7d0eec2de28d7369675a243488e08526e8c1c73571282f7c517ab"
        );
        assert_eq!(
            req.signature("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            "a67d582fa61cc504c4bae71f336f98b97f1ea3c7a6bfe1b6e45aec72011b9aeb"
        );
    }

    #[test]
    fn sigv4_get_vanilla_at_20250830() {
        let req = get_vanilla("20250830", "20250830T123600Z");
        assert_eq!(
            sha256_hex(req.canonical_request().as_bytes()),
            "b60629768b9b89a6f0dc5eb789ffa09d1920f510b5fc46d45fa1f8208826cc9d"
        );
        assert_eq!(
            req.signature("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            "d058e95b7821d5f8bf90743952ef8d83a7e5ac432f384113870f20e446bb5b38"
        );
        let auth =
            req.authorization_header("AKIDEXAMPLE", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY");
        assert!(
            auth.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20250830/us-east-1/service/aws4_request"
            ),
            "{auth}"
        );
        assert!(auth.contains("SignedHeaders=host;x-amz-date"), "{auth}");
    }

    #[test]
    fn sigv4_iam_documented_example() {
        // AWS docs IAM ListUsers example (20150830T123600Z).
        let req = SigV4Request {
            method: "GET".to_owned(),
            canonical_uri: "/".to_owned(),
            canonical_query: "Action=ListUsers&Version=2010-05-08".to_owned(),
            canonical_headers: "content-type:application/x-www-form-urlencoded; charset=utf-8\nhost:iam.amazonaws.com\nx-amz-date:20150830T123600Z\n".to_owned(),
            signed_headers: "content-type;host;x-amz-date".to_owned(),
            body: Vec::new(),
            service: "iam".to_owned(),
            region: "us-east-1".to_owned(),
            amz_date: "20150830T123600Z".to_owned(),
        };
        assert_eq!(
            req.signature("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn amz_date_formatting_matches_known_instants() {
        // 2025-08-30T12:36:00Z and the epoch.
        assert_eq!(format_amz_date(0), "19700101T000000Z");
        assert_eq!(format_amz_date(1_756_557_360), "20250830T123600Z");
    }

    #[test]
    fn endpoint_url_percent_encodes_model_id() {
        let cfg = BedrockConfig {
            model: "anthropic.claude-3-5-sonnet-20241022-v2:0".to_owned(),
            region: "eu-central-1".to_owned(),
            ..BedrockConfig::default()
        };
        assert_eq!(
            cfg.endpoint_url(),
            "https://bedrock-runtime.eu-central-1.amazonaws.com/model/anthropic.claude-3-5-sonnet-20241022-v2%3A0/converse-stream"
        );
        let cfg2 = BedrockConfig {
            base_url: Some("http://127.0.0.1:9".to_owned()),
            model: "a/b c".to_owned(),
            ..BedrockConfig::default()
        };
        assert_eq!(
            cfg2.endpoint_url(),
            "http://127.0.0.1:9/model/a%2Fb%20c/converse-stream"
        );
    }

    #[test]
    fn sign_request_includes_session_token_when_present() {
        let creds = SigV4Credentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "secret".to_owned(),
            session_token: Some("token-123".to_owned()),
        };
        let (auth, date) = sign_request(
            &SignInput {
                method: "POST",
                canonical_uri: "/model/m/converse-stream",
                canonical_query: "",
                host: "bedrock-runtime.us-east-1.amazonaws.com",
                body: b"{}",
                service: "bedrock",
                region: "us-east-1",
            },
            &creds,
            "20250830T123600Z",
        );
        assert_eq!(date, "20250830T123600Z");
        assert!(
            auth.contains("SignedHeaders=content-type;host;x-amz-date;x-amz-security-token"),
            "{auth}"
        );
        let creds2 = SigV4Credentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "secret".to_owned(),
            session_token: None,
        };
        let (auth2, _) = sign_request(
            &SignInput {
                method: "POST",
                canonical_uri: "/model/m/converse-stream",
                canonical_query: "",
                host: "bedrock-runtime.us-east-1.amazonaws.com",
                body: b"{}",
                service: "bedrock",
                region: "us-east-1",
            },
            &creds2,
            "20250830T123600Z",
        );
        assert!(
            auth2.contains("SignedHeaders=content-type;host;x-amz-date"),
            "{auth2}"
        );
        assert!(!auth2.contains("security-token"), "{auth2}");
    }

    fn event_frame(payload: &str) -> Vec<u8> {
        encode_event_stream_frame(
            &[
                (":event-type".to_owned(), "chunk".to_owned()),
                (":content-type".to_owned(), "application/json".to_owned()),
            ],
            payload.as_bytes(),
        )
    }

    #[test]
    fn converse_fixture_maps_text_thinking_tool_and_done() {
        let frames: Vec<Vec<u8>> = vec![
            event_frame(r#"{"messageStart":{"role":"assistant"}}"#),
            event_frame(r#"{"contentBlockStart":{"contentBlockIndex":0,"start":{"text":""}}}"#),
            event_frame(r#"{"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"hel"}}}"#),
            event_frame(r#"{"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"lo"}}}"#),
            event_frame(r#"{"contentBlockStop":{"contentBlockIndex":0}}"#),
            event_frame(
                r#"{"contentBlockStart":{"contentBlockIndex":1,"start":{"reasoningContent":{"text":""}}}}"#,
            ),
            event_frame(
                r#"{"contentBlockDelta":{"contentBlockIndex":1,"delta":{"reasoningContent":{"text":"think "}}}}"#,
            ),
            event_frame(
                r#"{"contentBlockDelta":{"contentBlockIndex":1,"delta":{"reasoningContent":{"text":"more"}}}}"#,
            ),
            event_frame(r#"{"contentBlockStop":{"contentBlockIndex":1}}"#),
            event_frame(
                r#"{"contentBlockStart":{"contentBlockIndex":2,"start":{"toolUse":{"toolUseId":"t1","name":"fs.read","input":""}}}}"#,
            ),
            event_frame(
                r#"{"contentBlockDelta":{"contentBlockIndex":2,"delta":{"toolUse":{"input":"{\"path\":"}}}}"#,
            ),
            event_frame(
                r#"{"contentBlockDelta":{"contentBlockIndex":2,"delta":{"toolUse":{"input":"\"a.txt\"}"}}}}"#,
            ),
            event_frame(r#"{"contentBlockStop":{"contentBlockIndex":2}}"#),
            event_frame(r#"{"messageStop":{"stopReason":"tool_use"}}"#),
            event_frame(
                r#"{"metadata":{"usage":{"inputTokens":21,"outputTokens":9},"metrics":{"latencyMs":42}}}"#,
            ),
        ];

        let mut blob: Vec<u8> = Vec::new();
        for f in &frames {
            blob.extend_from_slice(f);
        }
        // Decode all frames first (framing sanity).
        let mut rest: &[u8] = &blob;
        let mut decoded = Vec::new();
        while let Some((msg, consumed)) = decode_event_stream_frame(rest).expect("decode") {
            decoded.push(msg);
            rest = &rest[consumed..];
            if rest.is_empty() {
                break;
            }
        }
        assert_eq!(decoded.len(), frames.len());

        let mut state = ConverseState::default();
        let mut out = Vec::new();
        for msg in &decoded {
            out.extend(parse_converse_event(&msg.payload, &mut state));
        }
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::TextDelta(t)) if t == "hel"))
        );
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::TextDelta(t)) if t == "lo"))
        );
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::ThinkingDelta(t)) if t == "think "))
        );
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::ThinkingDelta(t)) if t == "more"))
        );
        let tool = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::ToolCall(c)) => Some(c.clone()),
            _ => None,
        });
        let tool = tool.unwrap_or_else(|| panic!("tool call missing; events: {out:?}"));
        assert_eq!(tool.id, "t1");
        assert_eq!(tool.name, "fs.read");
        assert_eq!(tool.arguments["path"], serde_json::json!("a.txt"));
        // Done carries usage from the trailing metadata frame
        // (PROV-1): messageStop defers, metadata settles Done.
        let done = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::Done {
                finish_reason,
                prompt_tokens,
                completion_tokens,
            }) => Some((finish_reason.clone(), *prompt_tokens, *completion_tokens)),
            _ => None,
        });
        assert_eq!(done, Some(("tool_calls".to_owned(), Some(21), Some(9))));
        // Stream tokens folded after the fact from the metadata event:
        assert_eq!(state.input_tokens, Some(21));
        assert_eq!(state.output_tokens, Some(9));
    }

    #[test]
    fn done_carries_metadata_usage_when_metadata_precedes_stop() {
        // Usage folded before messageStop is still carried: the
        // deferred Done settles at EOF flush with that usage.
        let mut state = ConverseState::default();
        let _ = parse_converse_event(
            br#"{"metadata":{"usage":{"inputTokens":5,"outputTokens":2}}}"#,
            &mut state,
        );
        let stop_out =
            parse_converse_event(br#"{"messageStop":{"stopReason":"end_turn"}}"#, &mut state);
        assert!(stop_out.is_empty(), "Done deferred until metadata/EOF");
        let out = flush_pending_done(&mut state);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            &out[0],
            Ok(ProviderEvent::Done { finish_reason, prompt_tokens: Some(5), completion_tokens: Some(2) })
            if finish_reason == "stop"
        ));
    }

    #[test]
    fn message_stop_then_metadata_done_carries_usage_and_cache() {
        // PROV-1 regression: real Converse order.
        let mut state = ConverseState::default();
        let stop_out =
            parse_converse_event(br#"{"messageStop":{"stopReason":"tool_use"}}"#, &mut state);
        assert!(stop_out.is_empty(), "no premature Done at messageStop");
        let out = parse_converse_event(
            br#"{"metadata":{"usage":{"inputTokens":21,"outputTokens":9,"cacheReadInputTokens":800,"cacheWriteInputTokens":50}}}"#,
            &mut state,
        );
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::CacheUsage {
                cache_read_input_tokens: Some(800),
                cache_creation_input_tokens: Some(50)
            })
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done { finish_reason, prompt_tokens: Some(21), completion_tokens: Some(9) })
            if finish_reason == "tool_calls"
        )));
        // Exactly one Done: a second metadata frame settles nothing.
        let again = parse_converse_event(
            br#"{"metadata":{"usage":{"inputTokens":99,"outputTokens":99}}}"#,
            &mut state,
        );
        assert!(again.is_empty());
    }

    #[test]
    fn absent_stop_reason_is_not_fabricated_as_stop() {
        let mut state = ConverseState::default();
        let _ = parse_converse_event(br#"{"messageStop":{}}"#, &mut state);
        let out = flush_pending_done(&mut state);
        assert!(out.iter().all(|e| !matches!(
            e,
            Ok(ProviderEvent::Done { finish_reason, .. }) if finish_reason == "stop"
        )));
    }

    #[test]
    fn oversize_frame_claim_is_rejected_before_buffering() {
        // PROV-6: only the 12-byte prelude is present; the claimed
        // total_len alone must already be rejected.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&((MAX_EVENT_STREAM_FRAME_BYTES as u32) + 1).to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        let err = decode_event_stream_frame(&bytes).expect_err("oversize rejected");
        assert!(err.contains("exceeds cap"), "got: {err}");
    }

    #[test]
    fn crc_mismatch_is_an_error_not_silent_garbage() {
        let mut frame = event_frame(r#"{"messageStart":{}}"#);
        let last = frame.len() - 1;
        frame[last] ^= 0xFF;
        assert!(decode_event_stream_frame(&frame).is_err());
    }

    #[test]
    fn images_reach_the_model_and_roles_alternate() {
        let p = BedrockProvider::new(BedrockConfig::default());
        let result = |id: &str| Message {
            role: Role::Tool,
            content: vec![ContentPart::ToolResult {
                tool_call_id: id.into(),
                name: "browser.act".into(),
                content: serde_json::json!("ok"),
                is_error: false,
            }],
        };
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![
                result("a"),
                result("b"),
                Message::user_with_parts(vec![
                    ContentPart::Text {
                        text: "look".into(),
                    },
                    ContentPart::Media {
                        mime_type: "image/jpeg".into(),
                        data_base64: "QUJD".into(),
                        filename: None,
                    },
                ]),
            ],
            tools: vec![],
            reasoning_effort: "max".into(),
            max_tokens: None,
            response_format: None,
        };
        let body = p.build_body(&req).expect("body");
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 1);
        let blocks = messages[0]["content"].as_array().expect("content");
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[1]["toolResult"]["toolUseId"], "b");
        assert_eq!(
            blocks[3],
            serde_json::json!({ "image": { "format": "jpeg", "source": { "bytes": "QUJD" } } })
        );
    }

    #[test]
    fn build_body_uses_converse_shape() {
        let p = BedrockProvider::new(BedrockConfig::default());
        let req = CompletionRequest {
            system: "SYS".into(),
            messages: vec![
                Message::user("hi"),
                Message {
                    role: Role::Assistant,
                    content: vec![ContentPart::ToolCall {
                        id: "t1".into(),
                        name: "fs.read".into(),
                        arguments: serde_json::json!({"path": "a.txt"}),
                    }],
                },
                Message {
                    role: Role::Tool,
                    content: vec![ContentPart::ToolResult {
                        tool_call_id: "t1".into(),
                        name: "fs.read".into(),
                        content: serde_json::json!("contents"),
                        is_error: false,
                    }],
                },
            ],
            tools: vec![primecortex_types::ToolDefinition {
                name: "fs.read".into(),
                description: "read".into(),
                parameters: serde_json::json!({"type": "object"}),
                requires_approval: false,
                mutates: false,
            }],
            reasoning_effort: "max".into(),
            max_tokens: None,
            response_format: None,
        };
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["system"][0]["text"], serde_json::json!("SYS"));
        assert_eq!(
            body["inferenceConfig"]["maxTokens"],
            serde_json::json!(DEFAULT_MAX_TOKENS)
        );
        assert_eq!(
            body["toolConfig"]["tools"][0]["toolSpec"]["name"],
            serde_json::json!("fs.read")
        );
        assert_eq!(
            body["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"]["type"],
            serde_json::json!("object")
        );
        assert_eq!(
            body["messages"][1]["content"][0]["toolUse"]["name"],
            serde_json::json!("fs.read")
        );
        assert_eq!(
            body["messages"][2]["content"][0]["toolResult"]["toolUseId"],
            serde_json::json!("t1")
        );
        assert_eq!(body["messages"][2]["role"], serde_json::json!("user"));

        let mut p_cached = BedrockProvider::new(BedrockConfig::default());
        p_cached.prompt_cache_enabled = true;
        let cached_body = p_cached.build_body(&req).expect("body");
        assert_eq!(
            cached_body["system"][1]["cachePoint"]["type"],
            serde_json::json!("default")
        );
        assert_eq!(
            cached_body["toolConfig"]["tools"][1]["cachePoint"]["type"],
            serde_json::json!("default")
        );
        assert_eq!(
            cached_body["messages"][2]["content"][1]["cachePoint"]["type"],
            serde_json::json!("default")
        );
    }

    #[test]
    fn bedrock_metadata_parses_cache_usage_tokens() {
        let mut state = ConverseState::default();
        let out = parse_converse_event(
            br#"{"messageStop":{"stopReason":"end_turn"},"metadata":{"usage":{"inputTokens":10,"outputTokens":4,"cacheReadInputTokens":500,"cacheWriteInputTokens":120}}}"#,
            &mut state,
        );
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::CacheUsage {
                cache_read_input_tokens: Some(500),
                cache_creation_input_tokens: Some(120),
            })
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done {
                prompt_tokens: Some(10),
                completion_tokens: Some(4),
                ..
            })
        )));
    }

    struct NoopSleeper;
    #[async_trait::async_trait]
    impl Sleeper for NoopSleeper {
        async fn sleep(&self, _dur: StdDuration) {}
    }

    struct FixedJitter(f64);
    impl JitterSource for FixedJitter {
        fn next01(&self) -> f64 {
            self.0
        }
    }

    /// Loopback fixture: captures the signed request headers + body and
    /// answers with a synthetic event-stream body. 127.0.0.1 only.
    async fn serve_bedrock_fixture(captured: Arc<Mutex<Vec<String>>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let captured = Arc::clone(&captured);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    // Read headers + body best-effort (single read is
                    // enough for this small fixture request).
                    loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    // check content-length satisfied
                                    let text = String::from_utf8_lossy(&buf);
                                    let len: usize = text
                                        .lines()
                                        .find_map(|l| {
                                            l.to_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|v| v.trim().parse().ok())
                                        })
                                        .unwrap_or(0);
                                    let head_end = text.find("\r\n\r\n").unwrap_or(0) + 4;
                                    if buf.len() >= head_end + len {
                                        break;
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if let Ok(mut guard) = captured.lock() {
                        guard.push(String::from_utf8_lossy(&buf).into_owned());
                    }
                    let mut body: Vec<u8> = Vec::new();
                    body.extend_from_slice(&event_frame(
                        r#"{"messageStart":{"role":"assistant"}}"#,
                    ));
                    body.extend_from_slice(&event_frame(
                        r#"{"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"hello bedrock"}}}"#,
                    ));
                    body.extend_from_slice(&event_frame(
                        r#"{"messageStop":{"stopReason":"end_turn"},"metadata":{"usage":{"inputTokens":7,"outputTokens":3}}}"#,
                    ));
                    let resp_head = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/vnd.amazon.eventstream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp_head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn stream_posts_signed_converse_request_to_loopback() {
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let base = serve_bedrock_fixture(Arc::clone(&captured)).await;
        let retry_cfg = RetryConfig {
            max_attempts: 1,
            base_delay: StdDuration::from_millis(1),
            request_timeout: Some(StdDuration::from_secs(5)),
            ..RetryConfig::default()
        };
        let provider = BedrockProvider::with_seams(
            BedrockConfig {
                base_url: Some(base),
                region: "us-east-1".to_owned(),
                access_key_id: "AKIDEXAMPLE".to_owned(),
                secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_owned(),
                session_token: None,
                model: "test-model".to_owned(),
                slug: "bedrock-test".to_owned(),
                retry: retry_cfg,
            },
            Arc::new(NoopSleeper),
            Arc::new(FixedJitter(0.5)),
        );
        let req = CompletionRequest {
            system: "SYS".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        let mut s = provider.stream(req).await.expect("stream");
        let mut events = Vec::new();
        while let Some(ev) = s.next().await {
            events.push(ev.expect("event"));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "hello bedrock")),
            "{events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                ProviderEvent::Done {
                    prompt_tokens: Some(7),
                    completion_tokens: Some(3),
                    ..
                }
            )),
            "{events:?}"
        );
        let seen = captured.lock().expect("captured");
        assert_eq!(seen.len(), 1, "one request: {seen:?}");
        let raw = &seen[0];
        assert!(
            raw.contains("/model/test-model/converse-stream"),
            "path: {raw}"
        );
        assert!(
            raw.contains("authorization: AWS4-HMAC-SHA256"),
            "sigv4 header: {raw}"
        );
        assert!(raw.contains("x-amz-date:"), "date header: {raw}");
        assert!(raw.contains("\"maxTokens\":8192"), "converse body: {raw}");
    }

    #[tokio::test]
    async fn missing_credentials_fail_loudly_before_send() {
        let provider = BedrockProvider::new(BedrockConfig {
            access_key_id: String::new(),
            secret_access_key: String::new(),
            ..BedrockConfig::default()
        });
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        let err = match provider.stream(req).await {
            Ok(_) => panic!("must fail without credentials"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("AWS credentials missing"), "{err}");
    }

    #[test]
    fn config_and_credentials_debug_redact_secrets() {
        // D13 regression: secret key + session token never print.
        let cfg = BedrockConfig {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "bedrock-secret-111".to_owned(),
            session_token: Some("session-secret-222".to_owned()),
            ..BedrockConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("bedrock-secret-111"), "{dbg}");
        assert!(!dbg.contains("session-secret-222"), "{dbg}");
        let creds = SigV4Credentials {
            access_key_id: "AKIDEXAMPLE".to_owned(),
            secret_access_key: "bedrock-secret-333".to_owned(),
            session_token: None,
        };
        assert!(!format!("{creds:?}").contains("bedrock-secret-333"));
    }
}
