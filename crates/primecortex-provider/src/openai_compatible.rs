//! OpenAI-compatible chat-completions client (streaming SSE).
//!
//! Works with any `/v1/chat/completions` endpoint: OpenRouter, OpenAI,
//! vLLM, Ollama, LiteLLM and custom gateways. The default model ID is
//! `anthropic/claude-sonnet-4` with `reasoning_effort: "max"`.
//!
//! Hardening: requests and `GET /models` go through [`retry`] with
//! exponential backoff + jitter for 429/5xx, honour a per-request timeout,
//! and map HTTP failures to `PrimeCortexError::ProviderDetailed` carrying
//! the status code. Only the initial request is retried — once a stream
//! has started, mid-stream failures surface as stream errors (no replay),
//! so a turn is never silently duplicated.

use super::effort::{openai_effort, parse_effort};
use super::http_client::{ClientSlot, with_idle_timeout};
use super::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper};
use super::sse::sse_frames;
use super::wire_error::{ProviderHttpError, retry_http, status_error_internal};
use super::{
    CompletionRequest, ModelInfo, Provider, ProviderEvent, ToolCallRequest,
    canonical_finish_reason, parse_tool_arguments,
};
use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

/// Config for an OpenAI-compatible endpoint.
#[derive(Clone)]
pub struct OpenAiCompatibleConfig {
    /// Base URL without trailing slash, e.g. `https://router.example/v1`.
    pub base_url: String,
    /// API key (from env; never logged).
    pub api_key: String,
    /// Model id to call.
    pub model: String,
    /// Provider slug for telemetry, e.g. `openrouter`.
    pub slug: String,
    /// Retry + timeout policy (`Default::default()` = sensible backoff).
    pub retry: RetryConfig,
}

impl Default for OpenAiCompatibleConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:11434/v1".to_owned(),
            api_key: String::new(),
            model: "anthropic/claude-sonnet-4".to_owned(),
            slug: "openai-compatible".to_owned(),
            retry: RetryConfig::default(),
        }
    }
}

impl std::fmt::Debug for OpenAiCompatibleConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatibleConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &super::redacted_debug(&self.api_key))
            .field("model", &self.model)
            .field("slug", &self.slug)
            .field("retry", &self.retry)
            .finish()
    }
}

/// Streaming OpenAI-compatible provider.
pub struct OpenAiCompatibleProvider {
    cfg: OpenAiCompatibleConfig,
    client: ClientSlot,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn JitterSource>,
    /// `PRIMECORTEX_PROMPT_CACHE_KEY` captured at construction (`None`
    /// = no `prompt_cache_key` field is ever written).
    prompt_cache_key: Option<String>,
}

impl OpenAiCompatibleProvider {
    /// Build a provider from config (tokio sleeper + clock jitter).
    #[must_use]
    pub fn new(cfg: OpenAiCompatibleConfig) -> Self {
        Self::with_seams(cfg, Arc::new(TokioSleeper), Arc::new(ClockJitter))
    }

    /// Build with injected sleeper/jitter seams (tests: no real sleeps).
    #[must_use]
    pub fn with_seams(
        cfg: OpenAiCompatibleConfig,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn JitterSource>,
    ) -> Self {
        let client = ClientSlot::from_retry_config(&cfg.retry);
        Self {
            cfg,
            client,
            sleeper,
            jitter,
            prompt_cache_key: super::prompt_cache_key_from_env(),
        }
    }

    fn build_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        let mut messages: Vec<serde_json::Value> = Vec::new();
        if !req.system.is_empty() {
            messages.push(serde_json::json!({ "role": "system", "content": req.system }));
        }
        // Keep only the single newest tool-attached vision screenshot (at high detail)
        // so multi-step browser sessions stay fast, cheap, and crisp.
        let vision_indices: Vec<usize> = req
            .messages
            .iter()
            .enumerate()
            .filter_map(|(idx, m)| extract_tool_vision_url(m).map(|_| idx))
            .collect();
        let keep_from = vision_indices.len().saturating_sub(1);
        let kept_vision: std::collections::HashSet<usize> =
            vision_indices[keep_from..].iter().copied().collect();

        let mut pending_images: Vec<String> = Vec::new();
        for (idx, m) in req.messages.iter().enumerate() {
            if m.role != Role::Tool && !pending_images.is_empty() {
                messages.push(build_vision_user_message(&pending_images));
                pending_images.clear();
            }
            if m.role == Role::Tool
                && let Some(data_url) = extract_tool_vision_url(m)
            {
                messages.push(message_to_wire_stripped_vision(m));
                if kept_vision.contains(&idx) {
                    pending_images.push(data_url);
                }
            } else {
                messages.push(message_to_wire(m));
            }
        }
        if !pending_images.is_empty() {
            messages.push(build_vision_user_message(&pending_images));
        }
        let tools: Vec<serde_json::Value> = req
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        // `stream_options.include_usage` is load-bearing, not
        // decoration: without it the wire emits no usage at all in
        // streaming mode and every downstream token counter stays
        // honestly `None`. With it, usage arrives on a final chunk
        // with an empty `choices` array (parsed in `parse_chunk`).
        // This body always streams (`"stream": true`), so the option
        // always belongs here; there is no non-streaming variant.
        let mut body = serde_json::json!({
            "model": self.cfg.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }
        if let Some(level) = parse_effort(&req.reasoning_effort)? {
            body["reasoning_effort"] = serde_json::json!(openai_effort(level));
        }
        if let Some(max) = req.max_tokens {
            body["max_tokens"] = serde_json::json!(max);
        }
        // Structured outputs: pass the caller's format through
        // verbatim (a strict `json_schema` object is never reshaped).
        if let Some(format) = &req.response_format {
            body["response_format"] = format.clone();
        }
        // Prompt caching: only when the operator opted in via
        // PRIMECORTEX_PROMPT_CACHE_KEY at construction. Unset writes
        // no field at all, keeping the body bit-identical.
        if let Some(key) = &self.prompt_cache_key {
            body["prompt_cache_key"] = serde_json::json!(key);
        }
        Ok(body)
    }

    /// One HTTP attempt for `POST /chat/completions`; returns the response
    /// on 2xx, `ProviderDetailed` (with status) otherwise.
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
        crate::check_env_outbound_policy("openai-compatible", url)
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        let builder = crate::idempotency::apply_idempotency_header(
            client.post(url).bearer_auth(&self.cfg.api_key),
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
            Err(status_error_internal(resp, "provider").await)
        }
    }
}

/// Extract an attached multimodal vision data URL (`_vision_image_data_url`) from a tool result.
fn extract_tool_vision_url(m: &Message) -> Option<String> {
    if m.role != Role::Tool {
        return None;
    }
    for part in &m.content {
        if let ContentPart::ToolResult { content, .. } = part
            && let Some(url) = content
                .get("_vision_image_data_url")
                .and_then(|v| v.as_str())
                .filter(|s| s.starts_with("data:image/"))
        {
            return Some(url.to_owned());
        }
    }
    None
}

/// Serialize a `Role::Tool` message with `_vision_image_data_url` replaced by `"vision_attached": true`
/// so megabytes of base64 text never pollute the text token stream.
fn message_to_wire_stripped_vision(m: &Message) -> serde_json::Value {
    let mut tool_call_id = String::new();
    let mut text = String::new();
    for part in &m.content {
        if let ContentPart::ToolResult {
            tool_call_id: tid,
            content,
            ..
        } = part
        {
            tool_call_id = tid.clone();
            let mut cloned = content.clone();
            if let Some(obj) = cloned.as_object_mut() {
                obj.remove("_vision_image_data_url");
                obj.insert("vision_attached".to_owned(), serde_json::json!(true));
            }
            text = cloned.to_string();
        }
    }
    serde_json::json!({
        "role": "tool",
        "tool_call_id": tool_call_id,
        "content": text,
    })
}

/// Build an OpenAI-compatible multimodal `role: "user"` message carrying browser screenshot(s).
fn build_vision_user_message(data_urls: &[String]) -> serde_json::Value {
    let mut parts: Vec<serde_json::Value> = vec![serde_json::json!({
        "type": "text",
        "text": "[Browser screenshot attached from the preceding tool result — inspect it visually for graphs, diagrams, images, or page layout.]"
    })];
    for u in data_urls {
        parts.push(serde_json::json!({
            "type": "image_url",
            "image_url": { "url": u, "detail": "high" }
        }));
    }
    serde_json::json!({ "role": "user", "content": parts })
}

fn message_to_wire(m: &Message) -> serde_json::Value {
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut tool_calls: Vec<serde_json::Value> = Vec::new();
    let mut text = String::new();
    let mut media_parts: Vec<serde_json::Value> = Vec::new();
    let mut tool_call_id: Option<String> = None;
    for part in &m.content {
        match part {
            ContentPart::Text { text: t } => text.push_str(t),
            ContentPart::Media {
                mime_type,
                data_base64,
                ..
            } => {
                if mime_type.starts_with("image/") {
                    media_parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{mime_type};base64,{data_base64}"),
                            "detail": "high"
                        }
                    }));
                } else if mime_type == "audio/wav"
                    || mime_type == "audio/mpeg"
                    || mime_type == "audio/mp3"
                {
                    let fmt = if mime_type.contains("wav") {
                        "wav"
                    } else {
                        "mp3"
                    };
                    media_parts.push(serde_json::json!({
                        "type": "input_audio",
                        "input_audio": {
                            "data": data_base64,
                            "format": fmt
                        }
                    }));
                }
            }
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                tool_calls.push(serde_json::json!({
                    "id": id, "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()}
                }));
            }
            ContentPart::ToolResult {
                tool_call_id: tid,
                content,
                ..
            } => {
                tool_call_id = Some(tid.clone());
                text = content.to_string();
            }
            ContentPart::Thinking { .. } | ContentPart::ThoughtSignature { .. } => {}
        }
    }
    if role == "tool" {
        return serde_json::json!({
            "role": "tool",
            "tool_call_id": tool_call_id.unwrap_or_default(),
            "content": text,
        });
    }
    let mut v = if media_parts.is_empty() {
        serde_json::json!({"role": role, "content": text})
    } else {
        let mut parts = Vec::with_capacity(media_parts.len() + 1);
        if !text.is_empty() {
            parts.push(serde_json::json!({"type": "text", "text": text}));
        }
        parts.extend(media_parts);
        serde_json::json!({"role": role, "content": parts})
    };
    if !tool_calls.is_empty() {
        v["tool_calls"] = serde_json::json!(tool_calls);
    }
    v
}

/// Token counts carried by one chunk's `usage` object, when
/// present. `(None, None)` when the chunk has no usage object (or
/// it is `null`, as on the finish chunk of an `include_usage`
/// stream) — absent usage stays honest `None` downstream, never a
/// fabricated zero.
fn usage_tokens(usage: Option<&serde_json::Value>) -> (Option<u32>, Option<u32>) {
    let token = |key: &str| {
        usage
            .and_then(|u| u.get(key))
            .and_then(|x| x.as_u64())
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
    };
    (token("prompt_tokens"), usage.and_then(output_tokens_of))
}

/// Everything the model generated. OpenAI counts reasoning inside
/// `completion_tokens`; xAI reports it next to them, which only the total
/// gives away.
pub(crate) fn output_tokens_of(usage: &serde_json::Value) -> Option<u32> {
    let get = |path: &str| usage.pointer(path).and_then(|x| x.as_u64());
    let completion = get("/completion_tokens")?;
    let reasoning = get("/completion_tokens_details/reasoning_tokens").unwrap_or(0);
    let separate =
        get("/prompt_tokens")
            .zip(get("/total_tokens"))
            .is_some_and(|(prompt, total)| {
                total == prompt.saturating_add(completion).saturating_add(reasoning)
            });
    let output = completion.saturating_add(if separate { reasoning } else { 0 });
    Some(u32::try_from(output).unwrap_or(u32::MAX))
}

/// Reasoning subset of a chunk's usage object
/// (`completion_tokens_details.reasoning_tokens`, OpenAI/Azure
/// chat shape), when reported.
fn reasoning_tokens_of(usage: Option<&serde_json::Value>) -> Option<u32> {
    usage
        .and_then(|u| u.pointer("/completion_tokens_details/reasoning_tokens"))
        .and_then(|x| x.as_u64())
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// A `Done` whose emission is deferred until its usage is known.
///
/// With `stream_options.include_usage` the wire sends the finish
/// chunk (usage `null`) and then a *separate* final chunk with an
/// empty `choices` array carrying the usage. Emitting `Done` at the
/// finish chunk would lose that usage forever — consumers stop at
/// the first `Done` — so the finish is remembered here and emitted
/// once the usage chunk (or `[DONE]` / EOF, for wires that strip
/// usage despite the request) settles it. `finish_reason` is `""`
/// when only a usage chunk has been seen so far: unknown stays
/// unknown, never upgraded to a fabricated `"stop"`.
#[derive(Debug)]
struct PendingDone {
    finish_reason: String,
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    reasoning_tokens: Option<u32>,
}

impl PendingDone {
    fn into_event(self) -> ProviderEvent {
        ProviderEvent::Done {
            finish_reason: self.finish_reason,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
        }
    }
}

/// Per-stream chunk-parser state: partial tool-call assembly plus
/// the deferred-`Done` slot described on [`PendingDone`]. Exactly
/// one `Done` is ever emitted per stream (`done_emitted` guards
/// duplicate terminal/usage chunks from double-counting).
#[derive(Debug, Default)]
struct ChunkParserState {
    // BTreeMap (D20): tool calls drain in deterministic index
    // order, never HashMap iteration order.
    assembling: BTreeMap<i64, (String, String, String)>,
    pending_done: Option<PendingDone>,
    done_emitted: bool,
}

impl ChunkParserState {
    fn drain_tool_calls(&mut self) -> Vec<Result<ProviderEvent>> {
        std::mem::take(&mut self.assembling)
            .into_iter()
            .map(|(_, (id, name, args))| {
                Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id,
                    name,
                    arguments: parse_tool_arguments(&args),
                }))
            })
            .collect()
    }

    /// Flush at `[DONE]` / EOF: any unflushed tool calls first
    /// (they must precede `Done`), then the deferred `Done` if one
    /// is pending. A pending `Done` without usage keeps its honest
    /// `None` counts — a router that strips usage despite
    /// `include_usage` leaves `None`, never an estimate.
    fn flush_pending_done(&mut self) -> Vec<Result<ProviderEvent>> {
        let mut events = self.drain_tool_calls();
        if !self.done_emitted
            && let Some(pending) = self.pending_done.take()
        {
            self.done_emitted = true;
            if let Some(reasoning_tokens) = pending.reasoning_tokens {
                events.push(Ok(ProviderEvent::ReasoningUsage {
                    reasoning_tokens: Some(reasoning_tokens),
                }));
            }
            events.push(Ok(pending.into_event()));
        }
        events
    }
}

/// Parse one SSE `data:` payload into provider events, updating
/// the partial-tool-call assembly table keyed by streaming index
/// and the deferred-`Done` state.
fn parse_chunk(payload: &str, state: &mut ChunkParserState) -> Vec<Result<ProviderEvent>> {
    if payload.trim() == "[DONE]" {
        return state.flush_pending_done();
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return Vec::new();
    };
    let (prompt_tokens, completion_tokens) = usage_tokens(v.get("usage"));
    let has_usage = prompt_tokens.is_some() || completion_tokens.is_some();
    // First, because the finish chunk may carry content too: servers
    // that do not stream send the whole answer in it.
    let mut events = v
        .pointer("/choices/0")
        .map(|choice| parse_delta(choice, state))
        .unwrap_or_default();
    if let Some(finish) = v
        .pointer("/choices/0/finish_reason")
        .and_then(|x| x.as_str())
    {
        // Assembled tool calls go out BEFORE `Done`: `Done` means the
        // model turn is finished, so consumers that stop at `Done`
        // must already hold every call of this step.
        events.extend(state.drain_tool_calls());
        if state.done_emitted {
            return events;
        }
        let finish_reason = canonical_finish_reason(finish);
        // A usage-only chunk seen earlier (non-spec order) may
        // already have supplied (part of) the usage.
        let prior = state.pending_done.take();
        let prompt_tokens = prompt_tokens.or_else(|| prior.as_ref().and_then(|p| p.prompt_tokens));
        let completion_tokens =
            completion_tokens.or_else(|| prior.as_ref().and_then(|p| p.completion_tokens));
        let reasoning_tokens = reasoning_tokens_of(v.get("usage"))
            .or_else(|| prior.as_ref().and_then(|p| p.reasoning_tokens));
        if prompt_tokens.is_some() && completion_tokens.is_some() {
            // Usage rode along on the finish chunk itself: emit now.
            state.done_emitted = true;
            if let Some(reasoning_tokens) = reasoning_tokens {
                events.push(Ok(ProviderEvent::ReasoningUsage {
                    reasoning_tokens: Some(reasoning_tokens),
                }));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason,
                prompt_tokens,
                completion_tokens,
            }));
        } else {
            // No (complete) usage yet — defer `Done` until the
            // final usage chunk, `[DONE]`, or EOF settles it.
            state.pending_done = Some(PendingDone {
                finish_reason,
                prompt_tokens,
                completion_tokens,
                reasoning_tokens,
            });
        }
        return events;
    }
    // Usage-only final chunk (`stream_options.include_usage`): no
    // choice, but a usage object. This is the chunk the old parser
    // silently skipped, losing all token accounting on streams
    // where the finish chunk carries `usage: null`.
    if v.pointer("/choices/0").is_none() && has_usage {
        if state.done_emitted {
            // Duplicate final usage after `Done` already went out:
            // absorb it so the stream still yields exactly one
            // `Done` (no double-counting downstream).
            return Vec::new();
        }
        return match state.pending_done.take() {
            Some(mut pending) => {
                pending.prompt_tokens = prompt_tokens.or(pending.prompt_tokens);
                pending.completion_tokens = completion_tokens.or(pending.completion_tokens);
                pending.reasoning_tokens =
                    reasoning_tokens_of(v.get("usage")).or(pending.reasoning_tokens);
                let mut events = state.drain_tool_calls();
                state.done_emitted = true;
                if let Some(reasoning_tokens) = pending.reasoning_tokens {
                    events.push(Ok(ProviderEvent::ReasoningUsage {
                        reasoning_tokens: Some(reasoning_tokens),
                    }));
                }
                events.push(Ok(pending.into_event()));
                events
            }
            None => {
                // Usage before any finish chunk (non-spec order) or
                // a lone usage chunk: remember it and let the later
                // finish / `[DONE]` / EOF flush emit the single
                // `Done`. The finish stays `""` (unknown) until a
                // real finish chunk replaces it — never `"stop"`.
                state.pending_done = Some(PendingDone {
                    finish_reason: String::new(),
                    prompt_tokens,
                    completion_tokens,
                    reasoning_tokens: reasoning_tokens_of(v.get("usage")),
                });
                Vec::new()
            }
        };
    }
    events
}

/// Text, thinking and tool-call fragments of one choice.
fn parse_delta(
    choice: &serde_json::Value,
    state: &mut ChunkParserState,
) -> Vec<Result<ProviderEvent>> {
    let mut events = Vec::new();
    // D11: read BOTH `reasoning_content` (DeepSeek-style) and
    // `reasoning` (OpenRouter-style); content on either key is
    // thinking, never dropped.
    if let Some(reasoning) = choice
        .pointer("/delta/reasoning_content")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            choice
                .pointer("/delta/reasoning")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
        })
    {
        events.push(Ok(ProviderEvent::ThinkingDelta(reasoning.to_owned())));
    }
    if let Some(text) = choice.pointer("/delta/content").and_then(|x| x.as_str())
        && !text.is_empty()
    {
        events.push(Ok(ProviderEvent::TextDelta(text.to_owned())));
    }
    if let Some(calls) = choice
        .pointer("/delta/tool_calls")
        .and_then(|x| x.as_array())
    {
        for call in calls {
            let idx = call.get("index").and_then(|i| i.as_i64()).unwrap_or(0);
            let entry = state
                .assembling
                .entry(idx)
                .or_insert_with(|| (String::new(), String::new(), String::new()));
            // id/name are SET, not appended (D20): repeated
            // fragments carrying the full id/name must not glue
            // copies together. Arguments are the only fragment
            // stream that appends.
            if let Some(id) = call.pointer("/id").and_then(|x| x.as_str()) {
                entry.0 = id.to_owned();
            }
            if let Some(name) = call.pointer("/function/name").and_then(|x| x.as_str()) {
                entry.1 = name.to_owned();
            }
            if let Some(args) = call.pointer("/function/arguments").and_then(|x| x.as_str()) {
                entry.2.push_str(args);
            }
        }
    }
    events
}

/// Parse a `GET /models` body (`{"data": [{"id": ..., "owned_by": ...}]}`).
fn parse_models(body: &serde_json::Value) -> Vec<ModelInfo> {
    let Some(data) = body.get("data").and_then(|d| d.as_array()) else {
        return Vec::new();
    };
    data.iter()
        .filter_map(|m| {
            Some(ModelInfo {
                id: m.get("id")?.as_str()?.to_owned(),
                owned_by: m
                    .get("owned_by")
                    .and_then(|o| o.as_str())
                    .map(ToOwned::to_owned),
            })
        })
        .collect()
}

/// Event stream over the shared byte-buffered SSE parser (D3):
/// CRLF frames, split multi-byte characters and multi-line data
/// all behave exactly as on every other wire. `parse_chunk`
/// keeps the deferred-`Done` semantics; EOF flushes it.
fn sse_stream(
    byte_stream: impl Stream<Item = std::result::Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
    idle: std::time::Duration,
) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> {
    let frames = sse_frames(with_idle_timeout(byte_stream, idle));
    Box::pin(stream::unfold(
        (
            frames,
            ChunkParserState::default(),
            std::collections::VecDeque::<Result<ProviderEvent>>::new(),
        ),
        |(mut inner, mut parser, mut pending)| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((ev, (inner, parser, pending)));
                }
                match inner.next().await {
                    Some(Ok(frame)) => {
                        if !frame.data.is_empty() {
                            pending.extend(parse_chunk(frame.data.trim(), &mut parser));
                        }
                    }
                    Some(Err(e)) => {
                        return Some((
                            Err(PrimeCortexError::ProviderDetailed {
                                status: None,
                                message: e,
                            }),
                            (inner, parser, pending),
                        ));
                    }
                    None => {
                        if pending.is_empty() {
                            // EOF flush: a stream that ends without
                            // `[DONE]` (or without the usage chunk)
                            // must still yield its deferred `Done`
                            // and any unflushed tool calls instead
                            // of silently dropping them.
                            let flushed = parser.flush_pending_done();
                            if flushed.is_empty() {
                                return None;
                            }
                            pending.extend(flushed);
                        }
                    }
                }
            }
        },
    ))
}

#[async_trait]
impl Provider for OpenAiCompatibleProvider {
    fn slug(&self) -> &str {
        &self.cfg.slug
    }

    fn default_model(&self) -> &str {
        &self.cfg.model
    }

    async fn stream(
        &self,
        mut req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        );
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
        Ok(names.decode(sse_stream(resp.bytes_stream(), self.cfg.retry.idle_timeout)))
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let url = format!("{}/models", self.cfg.base_url.trim_end_matches('/'));
        crate::check_env_outbound_policy("openai-compatible", &url)?;
        let client = self.client.clone_client()?;
        let api_key = self.cfg.api_key.clone();
        let timeout = self.cfg.retry.request_timeout;
        let resp = retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let client = client.clone();
            let api_key = api_key.clone();
            let url = url.clone();
            async move {
                let send = client.get(&url).bearer_auth(&api_key).send();
                let resp = match timeout {
                    Some(t) => match tokio::time::timeout(t, send).await {
                        Ok(r) => r,
                        Err(_) => {
                            return Err(ProviderHttpError::new(
                                None,
                                format!("request timed out after {t:?}"),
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
        })
        .await?;
        let body: serde_json::Value =
            crate::http_client::read_json_capped(resp)
                .await
                .map_err(|e| PrimeCortexError::ProviderDetailed {
                    status: Some(200),
                    message: format!("invalid /models response: {e}"),
                })?;
        Ok(parse_models(&body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retry::{RetryConfig, Sleeper};
    use std::sync::Mutex;
    use std::time::Duration as StdDuration;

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

    fn test_provider(base_url: String) -> OpenAiCompatibleProvider {
        let retry_cfg = RetryConfig {
            max_attempts: 3,
            base_delay: StdDuration::from_millis(1),
            request_timeout: Some(StdDuration::from_secs(5)),
            ..RetryConfig::default()
        };
        OpenAiCompatibleProvider::with_seams(
            OpenAiCompatibleConfig {
                base_url,
                api_key: "test-key".to_owned(),
                model: "test-model".to_owned(),
                slug: "test".to_owned(),
                retry: retry_cfg,
            },
            Arc::new(NoopSleeper),
            Arc::new(FixedJitter(0.5)),
        )
    }

    #[test]
    fn reasoning_reported_next_to_the_answer_is_counted() {
        let usage = |completion: u32, total: u32| {
            serde_json::json!({
                "prompt_tokens": 100, "completion_tokens": completion, "total_tokens": total,
                "completion_tokens_details": { "reasoning_tokens": 530 },
            })
        };
        assert_eq!(output_tokens_of(&usage(48, 678)), Some(578), "xAI");
        assert_eq!(output_tokens_of(&usage(578, 678)), Some(578), "OpenAI");
        let bare = serde_json::json!({ "completion_tokens": 7 });
        assert_eq!(output_tokens_of(&bare), Some(7));
    }

    #[test]
    fn content_of_the_finish_chunk_is_not_lost() {
        let mut state = ChunkParserState::default();
        let mut events = parse_chunk(
            r#"{"choices":[{"delta":{"content":"ok","tool_calls":[{"index":0,"id":"c1","function":{"name":"x","arguments":"{\"a\":1}"}}]},"finish_reason":"tool_calls"}]}"#,
            &mut state,
        );
        events.extend(parse_chunk("[DONE]", &mut state));
        let events: Vec<ProviderEvent> = events.into_iter().map(|e| e.expect("event")).collect();
        assert_eq!(events[0], ProviderEvent::TextDelta("ok".into()));
        assert!(matches!(&events[1], ProviderEvent::ToolCall(c) if c.arguments["a"] == 1));
        assert!(matches!(&events[2], ProviderEvent::Done { .. }));
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn parses_text_and_done_chunks() {
        let mut state = ChunkParserState::default();
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
            &mut state,
        );
        assert_eq!(evts.len(), 1);
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
            &mut state,
        );
        assert_eq!(evts.len(), 1);
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::Done {
                prompt_tokens: Some(3),
                completion_tokens: Some(2),
                ..
            })
        ));
    }

    #[test]
    fn build_body_requests_streaming_usage() {
        // Pins the request side of the token fix: without
        // `stream_options.include_usage` a streaming wire sends no
        // usage at all, so removing the field must fail here.
        let p = test_provider("http://127.0.0.1:9/v1".to_owned());
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["stream"], serde_json::json!(true));
        // D4 regression: effort "max" must NOT reach the wire
        // verbatim (no `max` value there); it maps to `xhigh`.
        assert_eq!(body["reasoning_effort"], serde_json::json!("xhigh"));
        assert_eq!(
            body["stream_options"],
            serde_json::json!({ "include_usage": true })
        );
    }

    #[test]
    fn final_empty_choices_usage_chunk_supplies_done_usage() {
        // The `include_usage` wire shape: finish chunk with
        // `usage: null`, then a final chunk with empty `choices`
        // carrying the usage. The old parser skipped the second
        // chunk (and had already emitted a usage-less `Done`).
        let mut state = ChunkParserState::default();
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}],"usage":null}"#,
            &mut state,
        );
        assert_eq!(evts.len(), 1);
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":null}"#,
            &mut state,
        );
        assert!(
            evts.is_empty(),
            "Done deferred until usage settles: {evts:?}"
        );
        let evts = parse_chunk(
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7}}"#,
            &mut state,
        );
        assert_eq!(evts.len(), 1, "{evts:?}");
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::Done {
                finish_reason,
                prompt_tokens: Some(11),
                completion_tokens: Some(7),
            }) if finish_reason == "stop"
        ));
        // `[DONE]` after the usage chunk must not emit a second Done.
        let evts = parse_chunk("[DONE]", &mut state);
        assert!(evts.is_empty(), "exactly one Done per stream: {evts:?}");
    }

    #[test]
    fn finish_without_usage_stays_honest_none_at_done_sentinel() {
        // A router that strips usage despite `include_usage`: the
        // deferred Done flushes at `[DONE]` with honest `None`
        // counts — never estimated, never zero-filled.
        let mut state = ChunkParserState::default();
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            &mut state,
        );
        assert!(evts.is_empty(), "Done deferred: {evts:?}");
        let evts = parse_chunk("[DONE]", &mut state);
        assert_eq!(evts.len(), 1, "{evts:?}");
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::Done {
                finish_reason,
                prompt_tokens: None,
                completion_tokens: None,
            }) if finish_reason == "stop"
        ));
    }

    #[test]
    fn lone_usage_chunk_is_never_upgraded_to_stop() {
        // A usage chunk with no preceding finish chunk carries no
        // finish information: it is remembered, and the flushed
        // Done keeps finish_reason "" (unknown), never "stop".
        let mut state = ChunkParserState::default();
        let evts = parse_chunk(
            r#"{"usage":{"prompt_tokens":5,"completion_tokens":2}}"#,
            &mut state,
        );
        assert!(evts.is_empty(), "no finish seen yet: {evts:?}");
        let evts = parse_chunk("[DONE]", &mut state);
        assert_eq!(evts.len(), 1, "{evts:?}");
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::Done {
                finish_reason,
                prompt_tokens: Some(5),
                completion_tokens: Some(2),
            }) if finish_reason.is_empty()
        ));
    }

    #[test]
    fn assembles_tool_call_fragments() {
        let mut state = ChunkParserState::default();
        parse_chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs.read","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
            &mut state,
        );
        let mut evts = parse_chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.txt\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            &mut state,
        );
        assert!(
            evts.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::ToolCall(_))))
        );
        // The finish chunk carried no usage, so `Done` is deferred
        // until the `[DONE]` sentinel flushes it.
        assert!(
            !evts
                .iter()
                .any(|e| matches!(e, Ok(ProviderEvent::Done { .. }))),
            "Done must wait for the usage settle: {evts:?}"
        );
        evts.extend(parse_chunk("[DONE]", &mut state));
        // ToolCall precedes Done (Done = turn finished), with the
        // canonical tool-terminal reason.
        let call_pos = evts
            .iter()
            .position(|e| matches!(e, Ok(ProviderEvent::ToolCall(_))))
            .expect("tool call");
        let done_pos = evts
            .iter()
            .position(|e| matches!(e, Ok(ProviderEvent::Done { .. })))
            .expect("done");
        assert!(call_pos < done_pos, "tool call must precede Done: {evts:?}");
        assert!(matches!(
            &evts[done_pos],
            Ok(ProviderEvent::Done { finish_reason, .. }) if finish_reason == "tool_calls"
        ));
    }

    #[test]
    fn truncated_tool_arguments_are_marked_not_null() {
        let mut state = ChunkParserState::default();
        parse_chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs.read","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
            &mut state,
        );
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            &mut state,
        );
        let call = evts.iter().find_map(|e| match e {
            Ok(ProviderEvent::ToolCall(c)) => Some(c.clone()),
            _ => None,
        });
        let call = call.expect("tool call");
        assert_eq!(
            call.arguments,
            serde_json::json!({ crate::MALFORMED_ARGUMENTS_KEY: "{\"path\":" })
        );
    }

    #[test]
    fn build_body_passes_response_format_and_cache_key_verbatim() {
        let mut p = test_provider("http://127.0.0.1:9/v1".to_owned());
        let format = serde_json::json!({
            "type": "json_schema",
            "json_schema": {
                "name": "answer",
                "strict": true,
                "schema": {"type": "object", "required": ["x"]}
            }
        });
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: Some(format.clone()),
        };
        // Opt-ins off: no fields at all (bit-stable default body).
        p.prompt_cache_key = None;
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["response_format"], format);
        assert!(body.get("prompt_cache_key").is_none());
        // Cache key on: written verbatim, format untouched.
        p.prompt_cache_key = Some("route-a".to_owned());
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["response_format"], format);
        assert_eq!(body["prompt_cache_key"], serde_json::json!("route-a"));
        // No format requested: field stays absent.
        let bare = CompletionRequest {
            response_format: None,
            ..req
        };
        let body = p.build_body(&bare).expect("body");
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn parses_models_body() {
        let body = serde_json::json!({
            "data": [
                {"id": "anthropic/claude-sonnet-4", "owned_by": "openrouter"},
                {"id": "other-model"},
                {"no_id": true}
            ]
        });
        let models = parse_models(&body);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "anthropic/claude-sonnet-4");
        assert_eq!(models[0].owned_by.as_deref(), Some("openrouter"));
    }

    // --- loopback HTTP fixtures (127.0.0.1 only, synthetic bodies) ---

    async fn serve_once(
        hits: Arc<Mutex<u32>>,
        fail_times: u32,
        fail_status: u16,
        ok_body: &'static str,
        ok_content_type: &'static str,
    ) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&hits);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let _ = n;
                    let hit = {
                        let mut count = hits.lock().expect("lock");
                        *count += 1;
                        *count
                    };
                    let (status, reason, ctype, body) = if hit <= fail_times {
                        (
                            fail_status,
                            if fail_status == 429 {
                                "Too Many Requests"
                            } else {
                                "Error"
                            },
                            "application/json",
                            "{\"error\":\"boom\"}".to_owned(),
                        )
                    } else {
                        (200, "OK", ok_content_type, ok_body.to_owned())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn stream_retries_429_then_succeeds() {
        let hits = Arc::new(Mutex::new(0u32));
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
        let base = serve_once(Arc::clone(&hits), 1, 429, sse, "text/event-stream").await;
        let p = test_provider(base);
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        let mut s = p.stream(req).await.expect("stream after retry");
        let mut events = Vec::new();
        while let Some(ev) = s.next().await {
            events.push(ev.expect("event"));
        }
        assert_eq!(*hits.lock().expect("lock"), 2, "one 429 then success");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "hi"))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderEvent::Done {
                prompt_tokens: Some(3),
                completion_tokens: Some(2),
                ..
            }
        )));
    }

    #[tokio::test]
    async fn stream_final_usage_chunk_reaches_done() {
        // `include_usage` wire shape over real SSE framing: finish
        // chunk with `usage: null`, final empty-`choices` chunk
        // carrying usage, then `[DONE]`. Exactly one `Done` must
        // carry the final chunk's usage.
        let hits = Arc::new(Mutex::new(0u32));
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";
        let base = serve_once(Arc::clone(&hits), 0, 500, sse, "text/event-stream").await;
        let p = test_provider(base);
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        let mut s = p.stream(req).await.expect("stream");
        let mut events = Vec::new();
        while let Some(ev) = s.next().await {
            events.push(ev.expect("event"));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "hi"))
        );
        let dones: Vec<&ProviderEvent> = events
            .iter()
            .filter(|e| matches!(e, ProviderEvent::Done { .. }))
            .collect();
        assert_eq!(dones.len(), 1, "exactly one Done: {events:?}");
        assert!(matches!(
            dones[0],
            ProviderEvent::Done {
                finish_reason,
                prompt_tokens: Some(11),
                completion_tokens: Some(7),
            } if finish_reason == "stop"
        ));
    }

    #[tokio::test]
    async fn stream_does_not_retry_401() {
        let hits = Arc::new(Mutex::new(0u32));
        let base = serve_once(Arc::clone(&hits), 99, 401, "", "application/json").await;
        let p = test_provider(base);
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        let err = match p.stream(req).await {
            Ok(_) => panic!("401 must fail"),
            Err(e) => e,
        };
        assert!(
            matches!(
                &err,
                PrimeCortexError::ProviderDetailed {
                    status: Some(401),
                    ..
                }
            ),
            "got {err:?}"
        );
        assert_eq!(*hits.lock().expect("lock"), 1);
    }

    #[tokio::test]
    async fn list_models_parses_loopback() {
        let hits = Arc::new(Mutex::new(0u32));
        let base = serve_once(
            Arc::clone(&hits),
            0,
            500,
            "{\"data\":[{\"id\":\"anthropic/claude-sonnet-4\",\"owned_by\":\"openrouter\"}]}",
            "application/json",
        )
        .await;
        let p = test_provider(base);
        let models = p.list_models().await.expect("models");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "anthropic/claude-sonnet-4");
    }

    #[tokio::test]
    async fn list_models_retries_503() {
        let hits = Arc::new(Mutex::new(0u32));
        let base = serve_once(
            Arc::clone(&hits),
            1,
            503,
            "{\"data\":[{\"id\":\"m1\"}]}",
            "application/json",
        )
        .await;
        let p = test_provider(base);
        let models = p.list_models().await.expect("models after retry");
        assert_eq!(models[0].id, "m1");
        assert_eq!(*hits.lock().expect("lock"), 2);
    }

    #[test]
    fn reasoning_delta_key_is_read_as_thinking() {
        // D11 regression: OpenRouter sends delta.reasoning (not
        // reasoning_content); it must surface as ThinkingDelta.
        let mut state = ChunkParserState::default();
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{"reasoning":"think-or"},"finish_reason":null}]}"#,
            &mut state,
        );
        assert!(evts.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ThinkingDelta(t)) if t == "think-or"
        )));
    }

    #[test]
    fn tool_id_and_name_are_set_not_appended_and_order_is_deterministic() {
        // D20 regression: repeated id/name fragments must not glue
        // (`call_1call_1`); BTreeMap drains in index order.
        let mut state = ChunkParserState::default();
        for payload in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","function":{"name":"b.tool","arguments":"{}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"a.tool","arguments":"{}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"a.tool","arguments":""}}]},"finish_reason":null}]}"#,
        ] {
            parse_chunk(payload, &mut state);
        }
        let evts = parse_chunk("[DONE]", &mut state);
        let calls: Vec<&ToolCallRequest> = evts
            .iter()
            .filter_map(|e| match e {
                Ok(ProviderEvent::ToolCall(c)) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a", "index order, not arrival order");
        assert_eq!(calls[0].name, "a.tool", "name set, not appended twice");
        assert_eq!(calls[1].id, "call_b");
    }

    #[tokio::test]
    async fn crlf_frames_and_split_utf8_stream_through_sse_stream() {
        // D3 regression at this wire: CRLF-separated frames with a
        // multi-byte character split across byte chunks used to
        // stall (LF-only split) or corrupt (lossy per-chunk).
        use futures::StreamExt;
        let payload = "data: {\"choices\":[{\"delta\":{\"content\":\"ä\"},\"finish_reason\":null}]}\r\n\r\ndata: [DONE]\r\n\r\n";
        let chunks: Vec<std::result::Result<bytes::Bytes, reqwest::Error>> = payload
            .as_bytes()
            .chunks(3)
            .map(|c| Ok(bytes::Bytes::copy_from_slice(c)))
            .collect();
        let mut stream = sse_stream(futures::stream::iter(chunks), StdDuration::from_secs(5));
        let mut texts = Vec::new();
        while let Some(ev) = stream.next().await {
            if let Ok(ProviderEvent::TextDelta(t)) = ev {
                texts.push(t);
            }
        }
        assert_eq!(texts, vec!["ä".to_owned()]);
    }

    #[test]
    fn unknown_effort_errors_and_debug_redacts_key() {
        let p = test_provider("http://127.0.0.1:9/v1".to_owned());
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "ludicrous".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        assert!(p.build_body(&req).is_err(), "unknown effort must error");
        let secret = "sk-test-secret-999";
        let cfg = OpenAiCompatibleConfig {
            api_key: secret.to_owned(),
            ..OpenAiCompatibleConfig::default()
        };
        assert!(!format!("{cfg:?}").contains(secret));
    }
}
