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

use super::effort::{
    anthropic_effort, anthropic_thinking, anthropic_uses_adaptive_thinking, parse_effort,
};
use super::http_client::{ClientSlot, with_idle_timeout};
use super::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper};
use super::sse::{SseFrame, sse_frames};
use super::wire_error::{ProviderHttpError, retry_http, status_error_internal};
use super::{
    CompletionRequest, Provider, ProviderEvent, ToolCallRequest, canonical_finish_reason,
    parse_tool_arguments,
};
use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

/// `anthropic-version` header value sent with every request.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// `max_tokens` sent when the caller gave no hint (Messages API requires it).
pub const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Config for an Anthropic-Messages endpoint.
#[derive(Clone)]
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

impl std::fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &super::redacted_debug(&self.api_key))
            .field("model", &self.model)
            .field("slug", &self.slug)
            .field("retry", &self.retry)
            .finish()
    }
}

/// Streaming Anthropic Messages provider.
pub struct AnthropicProvider {
    cfg: AnthropicConfig,
    client: ClientSlot,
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
        let client = ClientSlot::from_retry_config(&cfg.retry);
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

    fn build_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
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
        // D1: `max_tokens` must strictly exceed `budget_tokens`.
        // No caller max -> raised above the budget; caller max ->
        // budget clamped (or thinking omitted when it cannot fit).
        // Unknown effort words error here (D4), never downgrade.
        let effort = parse_effort(&req.reasoning_effort)?;
        let use_adaptive = anthropic_uses_adaptive_thinking(&self.cfg.model);
        let thinking = if use_adaptive {
            None
        } else {
            effort.and_then(|level| anthropic_thinking(level, req.max_tokens, DEFAULT_MAX_TOKENS))
        };
        let effective_max = thinking.map_or_else(
            || req.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            |(max, _budget)| max,
        );
        let mut body = serde_json::json!({
            "model": self.cfg.model,
            "messages": messages,
            "max_tokens": effective_max,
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
        if use_adaptive {
            if let Some(level) = effort {
                body["thinking"] = crate::effort::anthropic_adaptive_thinking();
                body["output_config"] = serde_json::json!({
                    "effort": anthropic_effort(level),
                });
            }
        } else if let Some((_max, budget)) = thinking {
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget,
            });
        }
        // `req.response_format` is deliberately NOT sent: the Messages
        // API has no such field (unsupported, ignored — see module docs).
        Ok(body)
    }

    async fn post_once(
        &self,
        url: &str,
        body: &serde_json::Value,
        idempotency_key: Option<&str>,
    ) -> std::result::Result<reqwest::Response, ProviderHttpError> {
        let client = self
            .client
            .clone_client()
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        // D6: one key per logical call, reused on retries (this
        // wire documents Idempotency-Key dedupe).
        crate::check_env_outbound_policy("anthropic", url)
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        let builder = crate::idempotency::apply_idempotency_header(
            client
                .post(url)
                .header("x-api-key", &self.cfg.api_key)
                .header("anthropic-version", ANTHROPIC_VERSION),
            idempotency_key,
        );
        let send = builder.json(body).send();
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
            Err(status_error_internal(resp, "anthropic").await)
        }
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
            // Indices of thinking blocks still awaiting a signature.
            // Anthropic rejects unsigned thinking blocks on replay
            // (signature_delta, D9): signed ones carry `signature`,
            // unsigned placeholders are dropped at the end.
            let mut unsigned_thinking: Vec<usize> = Vec::new();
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
                            unsigned_thinking.push(blocks.len());
                            blocks
                                .push(serde_json::json!({ "type": "thinking", "thinking": text }));
                        }
                    }
                    ContentPart::ThoughtSignature {
                        signature,
                        tool_call_id,
                    } => {
                        // Skip empty and tool-call-bound signatures (e.g. Gemini
                        // `functionCall` thoughtSignatures). Never fabricate a
                        // standalone empty `thinking` block for an unpaired foreign
                        // signature when switching providers mid-session (HTTP 400).
                        if signature.is_empty() || tool_call_id.is_some() {
                            continue;
                        }
                        if let Some(pos) = unsigned_thinking.pop() {
                            blocks[pos]["signature"] = serde_json::json!(signature);
                        }
                    }
                    ContentPart::ToolResult { .. } | ContentPart::Media { .. } => {}
                }
            }
            if !unsigned_thinking.is_empty() {
                let drop: std::collections::HashSet<usize> =
                    unsigned_thinking.iter().copied().collect();
                blocks = blocks
                    .into_iter()
                    .enumerate()
                    .filter(|(idx, _)| !drop.contains(idx))
                    .map(|(_, block)| block)
                    .collect();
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

/// BTreeMap (D20 residual): deterministic block-index order when
/// partial tools drain, never HashMap iteration order.
type ToolTable = BTreeMap<i64, PartialTool>;

/// Streaming state: which block index is a text/thinking/tool block, the
/// tool fragments, and the usage reported by `message_start`/`message_delta`.
#[derive(Debug, Default)]
struct AnthropicState {
    tools: ToolTable,
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    /// `cache_read_input_tokens` as last reported on the wire.
    cache_read_input_tokens: Option<u32>,
    /// `cache_creation_input_tokens` as last reported on the wire.
    cache_creation_input_tokens: Option<u32>,
    /// `output_tokens_details.thinking_tokens` (subset of output).
    thinking_tokens: Option<u32>,
    /// Exactly one `Done` (and its `CacheUsage`) per stream (PROV-9).
    done_emitted: bool,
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
                // PROV-9: message_start's output_tokens is a
                // placeholder (typically 1) reported before any
                // output exists. Retaining it would fabricate
                // completion=Some(1) when the final delta omits
                // output usage; completion stays None until a
                // message_delta actually reports it.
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
                // D9: thinking-block signatures must round-trip so
                // replayed thinking+tool_use turns validate.
                "signature_delta" => match delta
                    .and_then(|d| d.get("signature"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    Some(signature) => vec![Ok(ProviderEvent::ThoughtSignature {
                        signature: signature.to_owned(),
                        tool_call_id: None,
                    })],
                    None => Vec::new(),
                },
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
                if let Some(n) = usage
                    .pointer("/output_tokens_details/thinking_tokens")
                    .and_then(|x| x.as_u64())
                    .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
                {
                    state.thinking_tokens = Some(n);
                }
            }
            // PROV-9: only a real (non-null) stop_reason terminates
            // the turn. Usage-only deltas (compat gateways send
            // `stop_reason: null` mid-stream) fold usage silently;
            // a missing/null reason is never defaulted to
            // "end_turn", and exactly one Done is emitted.
            let Some(finish) = payload
                .pointer("/delta/stop_reason")
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
            else {
                return Vec::new();
            };
            if state.done_emitted {
                return Vec::new();
            }
            state.done_emitted = true;
            let finish = finish.to_owned();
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
            if let Some(thinking_tokens) = state.thinking_tokens {
                events.push(Ok(ProviderEvent::ReasoningUsage {
                    reasoning_tokens: Some(thinking_tokens),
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
        mut req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = format!("{}/messages", self.cfg.base_url.trim_end_matches('/'));
        let names = crate::wire_names::WireNames::apply(&mut req);
        let body = self.build_body(&req)?;
        // D6: one idempotency key per logical call, reused on retries.
        let idempotency_key = crate::idempotency::generate_idempotency_key();
        let resp = retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let body = body.clone();
            let url = url.clone();
            let idempotency_key = idempotency_key.clone();
            async move { self.post_once(&url, &body, Some(&idempotency_key)).await }
        })
        .await?;
        Ok(names.decode(events_stream(sse_frames(with_idle_timeout(
            resp.bytes_stream(),
            self.cfg.retry.idle_timeout,
        )))))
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
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["system"], serde_json::json!("SYS"));
        // D1 regression: effort max with no caller max_tokens must
        // RAISE max_tokens above the 16384 budget (was 8192 -> 400).
        assert_eq!(body["max_tokens"], serde_json::json!(17408));
        assert!(
            body["max_tokens"].as_u64().expect("max") > 16384,
            "max_tokens must exceed budget_tokens: {body}"
        );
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
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["system"], serde_json::json!("SYS"));
        assert!(body["tools"][0].get("cache_control").is_none());
        assert!(body.get("response_format").is_none());
        // Caching on: ephemeral markers on the system block, the LAST
        // tool definition (not the first), and the last history block;
        // response_format still not faked. At most 3 breakpoints
        // (Anthropic allows 4).
        p.prompt_cache_enabled = true;
        let body = p.build_body(&req).expect("body");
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
        let body_1h = p.build_body(&req).expect("body");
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
    fn usage_only_and_duplicate_deltas_emit_exactly_one_done() {
        // PROV-9 regression: a usage-only message_delta
        // (stop_reason null) must not terminate; the real final
        // delta emits exactly one Done+CacheUsage.
        let mut st = AnthropicState::default();
        let mut out = Vec::new();
        out.extend(parse_event(
            &frame("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":1,"cache_read_input_tokens":800}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":null},"usage":{"output_tokens":4,"cache_read_input_tokens":800}}"#),
            &mut st,
        ));
        assert!(
            out.is_empty(),
            "usage-only delta must not emit Done/CacheUsage: {out:?}"
        );
        out.extend(parse_event(
            &frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9,"cache_read_input_tokens":800}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame("message_delta", r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9,"cache_read_input_tokens":800}}"#),
            &mut st,
        ));
        let dones = out
            .iter()
            .filter(|e| matches!(e, Ok(ProviderEvent::Done { .. })))
            .count();
        let caches = out
            .iter()
            .filter(|e| matches!(e, Ok(ProviderEvent::CacheUsage { .. })))
            .count();
        assert_eq!(dones, 1, "exactly one Done: {out:?}");
        assert_eq!(caches, 1, "exactly one CacheUsage: {out:?}");
    }

    #[test]
    fn final_delta_without_output_usage_reports_none_not_placeholder() {
        // PROV-9 regression: message_start's placeholder
        // output_tokens=1 must not fabricate completion usage.
        let mut st = AnthropicState::default();
        let mut out = Vec::new();
        out.extend(parse_event(
            &frame("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":50,"output_tokens":1}}}"#),
            &mut st,
        ));
        out.extend(parse_event(
            &frame(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{}}"#,
            ),
            &mut st,
        ));
        assert!(
            out.iter().any(|e| matches!(
                e,
                Ok(ProviderEvent::Done {
                    prompt_tokens: Some(50),
                    completion_tokens: None,
                    ..
                })
            )),
            "completion must stay None when never reported: {out:?}"
        );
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
    fn thinking_body_shapes_for_max_high_medium() {
        let p = AnthropicProvider::new(AnthropicConfig::default());
        let req = |effort: &str, max_tokens: Option<u32>| CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            reasoning_effort: effort.to_owned(),
            max_tokens,
            response_format: None,
        };
        // max, no caller max: raised above budget.
        let body = p.build_body(&req("max", None)).expect("body");
        assert_eq!(body["thinking"]["budget_tokens"], serde_json::json!(16384));
        assert!(body["max_tokens"].as_u64().expect("max") > 16384);
        // high, caller max 8192: budget clamped below max (D1).
        let body = p.build_body(&req("high", Some(8192))).expect("body");
        assert_eq!(body["max_tokens"], serde_json::json!(8192));
        assert_eq!(body["thinking"]["budget_tokens"], serde_json::json!(7168));
        // medium, caller max 8192: budget 4096 fits untouched.
        let body = p.build_body(&req("medium", Some(8192))).expect("body");
        assert_eq!(body["thinking"]["budget_tokens"], serde_json::json!(4096));
        assert_eq!(body["max_tokens"], serde_json::json!(8192));
        // Unknown effort word: builder errors, never downgrades (D4).
        let err = p
            .build_body(&req("turbo", None))
            .expect_err("unknown effort");
        assert!(matches!(err, PrimeCortexError::InvalidInput(_)));
    }

    #[test]
    fn signature_delta_parses_and_replays_signed_thinking_only() {
        // Stream side: signature_delta becomes ThoughtSignature (D9).
        let mut st = AnthropicState::default();
        let evts = parse_event(
            &frame(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-abc"}}"#,
            ),
            &mut st,
        );
        assert!(evts.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ThoughtSignature { signature, .. }) if signature == "sig-abc"
        )));
        // Replay side: signed thinking carries its signature;
        // unsigned thinking is omitted (Anthropic rejects it).
        let signed = Message {
            role: Role::Assistant,
            content: vec![
                ContentPart::Thinking {
                    text: "plan".into(),
                },
                ContentPart::ThoughtSignature {
                    signature: "sig-abc".into(),
                    tool_call_id: None,
                },
                ContentPart::Text {
                    text: "answer".into(),
                },
            ],
        };
        let wire = message_to_wire(&signed).expect("wire");
        assert_eq!(wire["content"][0]["type"], serde_json::json!("thinking"));
        assert_eq!(
            wire["content"][0]["signature"],
            serde_json::json!("sig-abc")
        );
        let unsigned = Message {
            role: Role::Assistant,
            content: vec![
                ContentPart::Thinking {
                    text: "plan".into(),
                },
                ContentPart::Text {
                    text: "answer".into(),
                },
            ],
        };
        let wire = message_to_wire(&unsigned).expect("wire");
        assert_eq!(wire["content"].as_array().expect("blocks").len(), 1);
        assert_eq!(wire["content"][0]["type"], serde_json::json!("text"));
    }

    #[test]
    fn config_debug_redacts_api_key() {
        let secret = "sk-ant-test-secret-12345";
        let cfg = AnthropicConfig {
            api_key: secret.to_owned(),
            ..AnthropicConfig::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains(secret), "debug leaks secret: {dbg}");
        assert!(dbg.contains("<redacted>"));
    }
}
