//! Anthropic Messages API transport (`POST /v1/messages`, SSE streaming).
//!
//! Same [`Provider`] trait, Anthropic wire: the system prompt is a
//! top-level field (not a message), thinking arrives as
//! `thinking_delta` content blocks, tool use streams as
//! `input_json_delta` fragments inside `tool_use` blocks, and usage is
//! cumulative on `message_delta`. Tool results go back as `user` messages
//! with `tool_result` blocks.
//!
//! Hardening mirrors the other transports: initial-request retry for
//! 429/5xx only, per-request timeouts, `x-api-key` + `anthropic-version`
//! headers, and `ProviderDetailed` on non-2xx. `max_tokens` is required by
//! the Messages API, so an unset hint sends a documented default instead
//! of omitting the field (which the API would reject).
//!
//! Prompt caching: with `PRIMECORTEX_PROMPT_CACHE=1` (captured at
//! construction) the system block, the LAST tool definition, and the
//! last history block carry
//! `cache_control: {"type": "ephemeral"}` (at most 3 of Anthropic's 4
//! breakpoints); unset writes no marker and the
//! body stays bit-identical. Reported `cache_read_input_tokens` /
//! `cache_creation_input_tokens` usage fields are surfaced as
//! [`ProviderEvent::CacheUsage`] just before `Done` (Masterplan 1.3);
//! when the wire omits them no such event is emitted (honest absence,
//! never a fabricated zero). `CompletionRequest::response_format` is
//! **unsupported here and honestly ignored** — the Messages API has no
//! such field (structured output travels via tool schemas); nothing is
//! faked onto the wire.

use super::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper, retry};
use super::sse::{SseFrame, sse_frames};
use super::{
    CompletionRequest, Provider, ProviderEvent, ToolCallRequest, canonical_finish_reason,
    parse_tool_arguments,
};
use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use reqwest::{Client, StatusCode};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

/// `anthropic-version` header value sent with every request.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// `max_tokens` sent when the caller gave no hint (Messages API requires it).
pub const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Config for an Anthropic-Messages endpoint.
#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    /// Base URL without trailing slash, e.g. `https://api.anthropic.com/v1`.
    pub base_url: String,
    /// API key via `x-api-key` header (from env; never logged).
    pub api_key: String,
    /// Model id to call.
    pub model: String,
    /// Provider slug for telemetry.
    pub slug: String,
    /// Retry + timeout policy.
    pub retry: RetryConfig,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com/v1".to_owned(),
            api_key: String::new(),
            model: "claude-sonnet-4-20250514".to_owned(),
            slug: "anthropic".to_owned(),
            retry: RetryConfig::default(),
        }
    }
}

/// Streaming Anthropic Messages provider.
pub struct AnthropicProvider {
    cfg: AnthropicConfig,
    client: Client,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn JitterSource>,
    /// `PRIMECORTEX_PROMPT_CACHE=1` captured at construction; `false`
    /// writes no `cache_control` marker anywhere.
    prompt_cache_enabled: bool,
    /// Optional `PRIMECORTEX_PROMPT_CACHE_TTL` (`"1h"` or `"5m"`).
    prompt_cache_ttl: Option<String>,
}

impl AnthropicProvider {
    /// Build a provider from config (tokio sleeper + clock jitter).
    #[must_use]
    pub fn new(cfg: AnthropicConfig) -> Self {
        Self::with_seams(cfg, Arc::new(TokioSleeper), Arc::new(ClockJitter))
    }

    /// Build with injected sleeper/jitter seams (tests: no real sleeps).
    #[must_use]
    pub fn with_seams(
        cfg: AnthropicConfig,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn JitterSource>,
    ) -> Self {
        let mut builder = Client::builder();
        if let Some(timeout) = cfg.retry.request_timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder.build().unwrap_or_else(|_| Client::new());
        Self {
            cfg,
            client,
            sleeper,
            jitter,
            prompt_cache_enabled: super::prompt_cache_enabled_from_env(),
            prompt_cache_ttl: super::prompt_cache_ttl_from_env(),
        }
    }

    fn cache_control_value(&self) -> serde_json::Value {
        match self.prompt_cache_ttl.as_deref() {
            Some(ttl) => serde_json::json!({ "type": "ephemeral", "ttl": ttl }),
            None => serde_json::json!({ "type": "ephemeral" }),
        }
    }

    fn build_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut messages: Vec<serde_json::Value> = Vec::new();
        for m in &req.messages {
            if let Some(wire) = message_to_wire(m) {
                messages.push(wire);
            }
        }
        // Prompt caching (opt-in via PRIMECORTEX_PROMPT_CACHE=1):
        // breakpoint at the end of the stable history (last block of
        // the last message — block form, converting a string content
        // if a caller ever produced one). Together with the system
        // block and the tools breakpoint below this stays within
        // Anthropic's limit of 4 cache breakpoints (3 used here).
        if self.prompt_cache_enabled
            && let Some(last) = messages.last_mut()
            && let Some(content) = last.get_mut("content")
        {
            let cc = self.cache_control_value();
            if content.is_array() {
                if let Some(block) = content.as_array_mut().and_then(|b| b.last_mut()) {
                    block["cache_control"] = cc;
                }
            } else if let serde_json::Value::String(text) = content.take() {
                *content = serde_json::json!([{
                    "type": "text",
                    "text": text,
                    "cache_control": cc,
                }]);
            }
        }
        let mut tools: Vec<serde_json::Value> = req
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect();
        // Prompt caching (opt-in via PRIMECORTEX_PROMPT_CACHE=1): mark
        // the LAST tool definition ephemeral — Anthropic caches the
        // prefix through the marked block (tools -> system ->
        // messages order), so marking the first tool would leave
        // every later tool outside the cached tool prefix. Tools are
        // otherwise untouched.
        if self.prompt_cache_enabled
            && let Some(last) = tools.last_mut()
        {
            last["cache_control"] = self.cache_control_value();
        }
        let mut body = serde_json::json!({
            "model": self.cfg.model,
            "messages": messages,
            "max_tokens": req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            "stream": true,
        });
        if !req.system.is_empty() {
            if self.prompt_cache_enabled {
                // Block form is required to carry cache_control; the
                // plain-string form is kept verbatim when caching is off.
                body["system"] = serde_json::json!([
                    {
                        "type": "text",
                        "text": req.system,
                        "cache_control": self.cache_control_value(),
                    }
                ]);
            } else {
                body["system"] = serde_json::json!(req.system);
            }
        }
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }
        if !req.reasoning_effort.is_empty() && req.reasoning_effort != "none" {
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": thinking_budget(&req.reasoning_effort),
            });
        }
        // `req.response_format` is deliberately NOT sent: the Messages
        // API has no such field (unsupported, ignored — see module docs).
        body
    }

    async fn post_once(&self, url: &str, body: &serde_json::Value) -> Result<reqwest::Response> {
        let send = self
            .client
            .post(url)
            .header("x-api-key", &self.cfg.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(body)
            .send();
        let resp = match self.cfg.retry.request_timeout {
            Some(timeout) => match tokio::time::timeout(timeout, send).await {
                Ok(r) => r,
                Err(_) => {
                    return Err(PrimeCortexError::ProviderDetailed {
                        status: None,
                        message: format!("request timed out after {timeout:?}"),
                    });
                }
            },
            None => send.await,
        }
        .map_err(|e| PrimeCortexError::ProviderDetailed {
            status: e.status().map(|s| s.as_u16()),
            message: format!("request failed: {e}"),
        })?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(status_error(resp).await)
        }
    }
}

/// Map a non-2xx response to `ProviderDetailed` (status + body excerpt).
async fn status_error(resp: reqwest::Response) -> PrimeCortexError {
    let status: StatusCode = resp.status();
    let text = resp.text().await.unwrap_or_default();
    PrimeCortexError::ProviderDetailed {
        status: Some(status.as_u16()),
        message: format!(
            "provider returned {status}: {}",
            text.chars().take(300).collect::<String>()
        ),
    }
}

/// Translate a reasoning-effort word into a thinking budget. The Messages
/// API has no effort enum; `max` (our default) maps to a large budget,
/// unknown words to a small one. `minimal`/`low` stay cheap on purpose.
fn thinking_budget(effort: &str) -> u32 {
    match effort {
        "minimal" | "low" => 1024,
        "medium" => 4096,
        "high" => 8192,
        "max" => 16384,
        _ => 2048,
    }
}

/// Map one internal message to a Messages-API message (`user`/`assistant`).
/// Tool results become `user` messages carrying `tool_result` blocks.
/// System messages are dropped here (they travel in the top-level field).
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
                        other => other.to_string(),
                    };
                    blocks.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": text,
                        "is_error": is_error,
                    }));
                }
            }
            Some(serde_json::json!({ "role": "user", "content": blocks }))
        }
        Role::User => {
            let mut blocks: Vec<serde_json::Value> = Vec::new();
            for part in &m.content {
                match part {
                    ContentPart::Text { text } if !text.is_empty() => {
                        blocks.push(serde_json::json!({ "type": "text", "text": text }));
                    }
                    ContentPart::Media {
                        mime_type,
                        data_base64,
                        ..
                    } => {
                        if mime_type.starts_with("image/") {
                            blocks.push(serde_json::json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": mime_type,
                                    "data": data_base64,
                                }
                            }));
                        } else if mime_type == "application/pdf" {
                            blocks.push(serde_json::json!({
                                "type": "document",
                                "source": {
                                    "type": "base64",
                                    "media_type": "application/pdf",
                                    "data": data_base64,
                                }
                            }));
                        }
                    }
                    _ => {}
                }
            }
            if blocks.is_empty() {
                blocks.push(serde_json::json!({ "type": "text", "text": "" }));
            }
            Some(serde_json::json!({
                "role": "user",
                "content": blocks,
            }))
        }
        Role::Assistant => {
            let mut blocks: Vec<serde_json::Value> = Vec::new();
            for part in &m.content {
                match part {
                    ContentPart::Text { text } => {
                        if !text.is_empty() {
                            blocks.push(serde_json::json!({ "type": "text", "text": text }));
                        }
                    }
                    ContentPart::ToolCall {
                        id,
                        name,
                        arguments,
                    } => blocks.push(serde_json::json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": arguments,
                    })),
                    ContentPart::Thinking { text } => {
                        if !text.is_empty() {
                            blocks
                                .push(serde_json::json!({ "type": "thinking", "thinking": text }));
                        }
                    }
                    ContentPart::ToolResult { .. }
                    | ContentPart::Media { .. }
                    | ContentPart::ThoughtSignature { .. } => {}
                }
            }
            if blocks.is_empty() {
                blocks.push(serde_json::json!({ "type": "text", "text": "" }));
            }
            Some(serde_json::json!({ "role": "assistant", "content": blocks }))
        }
    }
}

/// Partial tool-use assembly, keyed by content-block index.
#[derive(Debug, Default)]
struct PartialTool {
    id: String,
    name: String,
    input_json: String,
}

type ToolTable = HashMap<i64, PartialTool>;

/// Streaming state: which block index is a text/thinking/tool block, the
/// tool fragments, and the usage reported by `message_start`/`message_delta`.
#[derive(Debug, Default)]
struct AnthropicState {
    block_kinds: HashMap<i64, String>,
    tools: ToolTable,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    /// `cache_read_input_tokens` as last reported on the wire.
    cache_read_input_tokens: Option<u32>,
    /// `cache_creation_input_tokens` as last reported on the wire.
    cache_creation_input_tokens: Option<u32>,
}

/// Map one decoded stream event into provider events. The SSE `event:`
/// name and the payload `type` usually agree; dispatch uses the payload
/// type and falls back to the frame's event name.
fn parse_event(frame: &SseFrame, state: &mut AnthropicState) -> Vec<Result<ProviderEvent>> {
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(&frame.data) else {
        return Vec::new();
    };
    let ty = payload
        .get("type")
        .and_then(|t| t.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| frame.event.clone())
        .unwrap_or_default();
    match ty.as_str() {
        "message_start" => {
            if let Some(usage) = payload.pointer("/message/usage") {
                state.input_tokens = usage_u32(usage, "input_tokens");
                state.output_tokens = usage_u32(usage, "output_tokens");
                state.cache_read_input_tokens = usage_u32(usage, "cache_read_input_tokens");
                state.cache_creation_input_tokens = usage_u32(usage, "cache_creation_input_tokens");
            }
            Vec::new()
        }
        "content_block_start" => {
            let idx = payload.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
            let block = payload.get("content_block");
            let kind = block
                .and_then(|b| b.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_owned();
            state.block_kinds.insert(idx, kind.clone());
            if kind == "tool_use" {
                let mut tool = PartialTool {
                    id: block
                        .and_then(|b| b.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    name: block
                        .and_then(|b| b.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_owned(),
                    input_json: String::new(),
                };
                if let Some(input) = block.and_then(|b| b.get("input")) {
                    // The start block usually carries an empty `{}`
                    // placeholder; only seed a non-empty object, the real
                    // JSON arrives via input_json_delta fragments.
                    if input.as_object().is_some_and(|o| !o.is_empty()) {
                        tool.input_json = input.to_string();
                    }
                }
                state.tools.insert(idx, tool);
            }
            Vec::new()
        }
        "content_block_delta" => {
            let idx = payload.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
            let delta = payload.get("delta");
            let dtype = delta
                .and_then(|d| d.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("");
            match dtype {
                "text_delta" => str_event(delta, "text", ProviderEvent::TextDelta),
                "thinking_delta" => str_event(delta, "thinking", ProviderEvent::ThinkingDelta),
                "input_json_delta" => {
                    if let Some(partial) = delta
                        .and_then(|d| d.get("partial_json"))
                        .and_then(|v| v.as_str())
                    {
                        state
                            .tools
                            .entry(idx)
                            .or_default()
                            .input_json
                            .push_str(partial);
                    }
                    Vec::new()
                }
                _ => Vec::new(),
            }
        }
        "content_block_stop" => {
            let idx = payload.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
            state.block_kinds.remove(&idx);
            match state.tools.remove(&idx) {
                Some(tool) => vec![Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id: tool.id,
                    name: tool.name,
                    arguments: parse_tool_arguments(&tool.input_json),
                }))],
                None => Vec::new(),
            }
        }
        "message_delta" => {
            if let Some(usage) = payload.get("usage") {
                if let Some(n) = usage_u32(usage, "output_tokens") {
                    state.output_tokens = Some(n);
                }
                if let Some(n) = usage_u32(usage, "input_tokens") {
                    state.input_tokens = Some(n);
                }
                if let Some(n) = usage_u32(usage, "cache_read_input_tokens") {
                    state.cache_read_input_tokens = Some(n);
                }
                if let Some(n) = usage_u32(usage, "cache_creation_input_tokens") {
                    state.cache_creation_input_tokens = Some(n);
                }
            }
            let finish = payload
                .pointer("/delta/stop_reason")
                .and_then(|s| s.as_str())
                .unwrap_or("end_turn")
                .to_owned();
            let mut events = Vec::new();
            // Cache accounting (Masterplan 1.3): emitted only when the
            // wire actually reported at least one cache field — a
            // missing field stays `None` inside the event, and a wire
            // with no cache fields at all emits nothing (the honest
            // "not reported" signal downstream).
            if state.cache_read_input_tokens.is_some()
                || state.cache_creation_input_tokens.is_some()
            {
                events.push(Ok(ProviderEvent::CacheUsage {
                    cache_read_input_tokens: state.cache_read_input_tokens,
                    cache_creation_input_tokens: state.cache_creation_input_tokens,
                }));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: canonical_finish_reason(&finish),
                prompt_tokens: state.input_tokens,
                completion_tokens: state.output_tokens,
            }));
            events
        }
        "message_stop" => Vec::new(),
        "error" => {
            let message = payload
                .pointer("/error/message")
                .and_then(|m| m.as_str())
                .unwrap_or("stream error");
            vec![Err(PrimeCortexError::ProviderDetailed {
                status: None,
                message: format!("anthropic stream error: {message}"),
            })]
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

fn str_event(
    delta: Option<&serde_json::Value>,
    key: &str,
    wrap: fn(String) -> ProviderEvent,
) -> Vec<Result<ProviderEvent>> {
    match delta.and_then(|d| d.get(key)).and_then(|v| v.as_str()) {
        Some(text) if !text.is_empty() => vec![Ok(wrap(text.to_owned()))],
        _ => Vec::new(),
    }
}

fn events_stream(
    frames: impl Stream<Item = std::result::Result<SseFrame, String>> + Send + 'static,
) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> {
    Box::pin(stream::unfold(
        (
            Box::pin(frames),
            AnthropicState::default(),
            Vec::<Result<ProviderEvent>>::new(),
        ),
        |(mut inner, mut state, mut pending)| async move {
            loop {
                if !pending.is_empty() {
                    let ev = pending.remove(0);
                    return Some((ev, (inner, state, pending)));
                }
                match inner.next().await {
                    Some(Ok(frame)) => pending.extend(parse_event(&frame, &mut state)),
                    Some(Err(e)) => {
                        return Some((
                            Err(PrimeCortexError::ProviderDetailed {
                                status: None,
                                message: e,
                            }),
                            (inner, state, pending),
                        ));
                    }
                    None => {
                        if pending.is_empty() {
                            return None;
                        }
                    }
                }
            }
        },
    ))
}

#[async_trait]
impl Provider for AnthropicProvider {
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
        req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = format!("{}/messages", self.cfg.base_url.trim_end_matches('/'));
        let body = self.build_body(&req);
        let resp = retry(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let body = body.clone();
            let url = url.clone();
            async move { self.post_once(&url, &body).await }
        })
        .await?;
        Ok(events_stream(sse_frames(resp.bytes_stream())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(event: &str, data: &str) -> SseFrame {
        SseFrame {
            event: Some(event.into()),
            data: data.into(),
        }
    }

    #[test]
    fn streams_text_thinking_tool_and_done() {
        let mut st = AnthropicState::default();
        let mut out = Vec::new();
        out.extend(parse_event(
            &frame("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":21,"output_tokens":1}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#,
            ),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan "}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            &mut st,
        ));
        out.extend(parse_event(
            &frame(
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"text"}}"#,
            ),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hel"}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("content_block_delta", r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"lo"}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":1}"#,
            ),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("content_block_start", r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"t1","name":"fs.read","input":{}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("content_block_delta", r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("content_block_delta", r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":2}"#,
            ),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("message_stop", r#"{"type":"message_stop"}"#),
            &mut st,
        ));

        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::ThinkingDelta(t)) if t == "plan "))
        );
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::TextDelta(t)) if t == "hel"))
        );
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::TextDelta(t)) if t == "lo"))
        );
        let tool = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::ToolCall(c)) => Some(c.clone()),
            _ => None,
        });
        let tool = tool.expect("tool call");
        assert_eq!(tool.id, "t1");
        assert_eq!(tool.name, "fs.read");
        assert_eq!(tool.arguments["path"], serde_json::json!("a.txt"));
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done { finish_reason, prompt_tokens: Some(21), completion_tokens: Some(9) })
            if finish_reason == "tool_calls"
        )));
    }

    #[test]
    fn build_body_puts_system_and_tools_on_the_wire() {
        let p = AnthropicProvider::new(AnthropicConfig::default());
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
        let body = p.build_body(&req);
        assert_eq!(body["system"], serde_json::json!("SYS"));
        assert_eq!(body["max_tokens"], serde_json::json!(DEFAULT_MAX_TOKENS));
        assert_eq!(
            body["tools"][0]["input_schema"]["type"],
            serde_json::json!("object")
        );
        assert_eq!(body["thinking"]["budget_tokens"], serde_json::json!(16384));
        assert_eq!(
            body["messages"][1]["content"][0]["type"],
            serde_json::json!("tool_use")
        );
        assert_eq!(
            body["messages"][2]["content"][0]["tool_use_id"],
            serde_json::json!("t1")
        );
        assert_eq!(body["messages"][2]["role"], serde_json::json!("user"));
    }

    #[test]
    fn truncated_tool_json_is_marked_not_null() {
        let mut st = AnthropicState::default();
        let mut out = Vec::new();
        out.extend(parse_event(
            &frame("content_block_start", r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t9","name":"fs.read","input":{}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("content_block_delta", r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            &mut st,
        ));
        let tool = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::ToolCall(c)) => Some(c.clone()),
            _ => None,
        });
        let tool = tool.expect("tool call");
        assert_eq!(
            tool.arguments,
            serde_json::json!({ crate::MALFORMED_ARGUMENTS_KEY: "{\"path\":" })
        );
    }

    #[test]
    fn build_body_cache_control_only_when_opted_in_and_format_ignored() {
        let mut p = AnthropicProvider::new(AnthropicConfig::default());
        let req = CompletionRequest {
            system: "SYS".into(),
            messages: vec![Message::user("hi")],
            tools: vec![
                primecortex_types::ToolDefinition {
                    name: "fs.read".into(),
                    description: "read".into(),
                    parameters: serde_json::json!({"type": "object"}),
                    requires_approval: false,
                    mutates: false,
                },
                primecortex_types::ToolDefinition {
                    name: "fs.write".into(),
                    description: "write".into(),
                    parameters: serde_json::json!({"type": "object"}),
                    requires_approval: false,
                    mutates: true,
                },
            ],
            reasoning_effort: "max".into(),
            max_tokens: None,
            response_format: Some(serde_json::json!({
                "type": "json_schema",
                "json_schema": {"name": "answer", "strict": true, "schema": {"type": "object"}}
            })),
        };
        // Caching off: plain-string system, no cache_control anywhere,
        // and response_format is unsupported here — never written.
        p.prompt_cache_enabled = false;
        let body = p.build_body(&req);
        assert_eq!(body["system"], serde_json::json!("SYS"));
        assert!(body["tools"][0].get("cache_control").is_none());
        assert!(body.get("response_format").is_none());
        // Caching on: ephemeral markers on the system block, the LAST
        // tool definition (not the first), and the last history block;
        // response_format still not faked. At most 3 breakpoints
        // (Anthropic allows 4).
        p.prompt_cache_enabled = true;
        let body = p.build_body(&req);
        assert_eq!(body["system"][0]["type"], serde_json::json!("text"));
        assert_eq!(body["system"][0]["text"], serde_json::json!("SYS"));
        assert_eq!(
            body["system"][0]["cache_control"]["type"],
            serde_json::json!("ephemeral")
        );
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(
            body["tools"][1]["cache_control"]["type"],
            serde_json::json!("ephemeral")
        );
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            serde_json::json!("ephemeral")
        );
        assert_eq!(
            body.to_string().matches("cache_control").count(),
            3,
            "tools + system + history breakpoints, within Anthropic's limit of 4: {body}"
        );
        assert!(body.get("response_format").is_none());

        p.prompt_cache_ttl = Some("1h".to_owned());
        let body_1h = p.build_body(&req);
        assert_eq!(
            body_1h["system"][0]["cache_control"],
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        );
    }

    #[test]
    fn cache_usage_fixture_parses_read_and_creation() {
        let mut st = AnthropicState::default();
        let mut out = Vec::new();
        out.extend(parse_event(
            &frame("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":1,"cache_read_input_tokens":800,"cache_creation_input_tokens":50}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9,"cache_read_input_tokens":800,"cache_creation_input_tokens":50}}"#),
            &mut st,
        ));
        let cache = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::CacheUsage {
                cache_read_input_tokens,
                cache_creation_input_tokens,
            }) => Some((*cache_read_input_tokens, *cache_creation_input_tokens)),
            _ => None,
        });
        assert_eq!(cache, Some((Some(800), Some(50))));
        // CacheUsage travels immediately before Done, and the Done
        // prompt count stays the uncached subset (100), disjoint from
        // the cache counts — the basis of the cache-rate denominator.
        let cache_pos = out
            .iter()
            .position(|e| matches!(e, Ok(ProviderEvent::CacheUsage { .. })));
        let done_pos = out
            .iter()
            .position(|e| matches!(e, Ok(ProviderEvent::Done { .. })));
        assert_eq!(cache_pos.map(|p| p + 1), done_pos);
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done {
                prompt_tokens: Some(100),
                completion_tokens: Some(9),
                ..
            })
        )));
    }

    #[test]
    fn cache_usage_delta_only_partial_fields_stay_none() {
        let mut st = AnthropicState::default();
        let mut out = Vec::new();
        out.extend(parse_event(
            &frame("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":12,"output_tokens":1}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3,"cache_creation_input_tokens":40}}"#),
            &mut st,
        ));
        let cache = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::CacheUsage {
                cache_read_input_tokens,
                cache_creation_input_tokens,
            }) => Some((*cache_read_input_tokens, *cache_creation_input_tokens)),
            _ => None,
        });
        // Only creation was reported: read stays honest None.
        assert_eq!(cache, Some((None, Some(40))));
    }

    #[test]
    fn missing_cache_fields_emit_no_cache_event() {
        let mut st = AnthropicState::default();
        let mut out = Vec::new();
        out.extend(parse_event(
            &frame("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":21,"output_tokens":1}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#),
            &mut st,
        ));
        assert!(
            !out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::CacheUsage { .. }))),
            "absent wire fields must not fabricate a cache event: {out:?}"
        );
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done {
                prompt_tokens: Some(21),
                completion_tokens: Some(9),
                ..
            })
        )));
    }

    #[test]
    fn error_event_surfaces_as_provider_error() {
        let mut st = AnthropicState::default();
        let evts = parse_event(
            &frame(
                "error",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
            ),
            &mut st,
        );
        assert_eq!(evts.len(), 1);
        assert!(matches!(
            &evts[0],
            Err(PrimeCortexError::ProviderDetailed { message, .. }) if message.contains("busy")
        ));
    }

    #[test]
    fn thinking_budget_scales_with_effort() {
        assert_eq!(thinking_budget("minimal"), 1024);
        assert_eq!(thinking_budget("max"), 16384);
        assert_eq!(thinking_budget("anything"), 2048);
    }
}
