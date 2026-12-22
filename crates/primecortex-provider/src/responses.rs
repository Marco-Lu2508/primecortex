//! OpenAI Responses API transport (`POST /responses`, SSE streaming).
//!
//! Same [`Provider`] trait as the chat-completions transport, different
//! wire: input items instead of messages, named stream events
//! (`response.output_text.delta`, `response.reasoning_summary_text.delta`,
//! `response.function_call_arguments.delta`, ...) instead of
//! choice/delta chunks, and usage on `response.completed`.
//!
//! Hardening mirrors the chat transport: the initial request is retried
//! with backoff for 429/5xx (never mid-stream), per-request timeouts apply,
//! and non-2xx maps to `ProviderDetailed` with the status. Function calls
//! are assembled per `output_index` from `response.output_item.added` +
//! `...arguments.delta` and emitted once `response.output_item.done`
//! arrives; text and reasoning deltas stream immediately.

use super::effort::{parse_effort, responses_effort_for};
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

/// Config for a Responses-API endpoint.
#[derive(Clone)]
pub struct ResponsesConfig {
    /// Base URL without trailing slash, e.g. `https://api.openai.com/v1`.
    pub base_url: String,
    /// API key (from env; never logged).
    pub api_key: String,
    /// Model id to call.
    pub model: String,
    /// Provider slug for telemetry.
    pub slug: String,
    /// Retry + timeout policy.
    pub retry: RetryConfig,
}

impl Default for ResponsesConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: String::new(),
            model: "gpt-4o".to_owned(),
            slug: "responses".to_owned(),
            retry: RetryConfig::default(),
        }
    }
}

impl std::fmt::Debug for ResponsesConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &super::redacted_debug(&self.api_key))
            .field("model", &self.model)
            .field("slug", &self.slug)
            .field("retry", &self.retry)
            .finish()
    }
}

/// Streaming Responses-API provider.
pub struct ResponsesProvider {
    cfg: ResponsesConfig,
    client: ClientSlot,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn JitterSource>,
    /// `PRIMECORTEX_PROMPT_CACHE_KEY` captured at construction (`None`
    /// = no `prompt_cache_key` field is ever written).
    prompt_cache_key: Option<String>,
}

impl ResponsesProvider {
    /// Build a provider from config (tokio sleeper + clock jitter).
    #[must_use]
    pub fn new(cfg: ResponsesConfig) -> Self {
        Self::with_seams(cfg, Arc::new(TokioSleeper), Arc::new(ClockJitter))
    }

    /// Build with injected sleeper/jitter seams (tests: no real sleeps).
    #[must_use]
    pub fn with_seams(
        cfg: ResponsesConfig,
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
        self.build_body_with_summary(req, Self::summary_accepted(&self.cfg))
    }

    /// Endpoints (base_url + model) that rejected `reasoning.summary`
    /// with HTTP 400 once: remembered for the process lifetime so
    /// every later turn does not pay a failed request first.
    fn summary_rejected() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
        static REJECTED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        REJECTED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
    }

    fn summary_key(cfg: &ResponsesConfig) -> String {
        format!("{}#{}", cfg.base_url.trim_end_matches('/'), cfg.model)
    }

    /// Whether this endpoint+model should be sent `summary: "auto"`.
    fn summary_accepted(cfg: &ResponsesConfig) -> bool {
        let set = Self::summary_rejected()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !set.contains(&Self::summary_key(cfg))
    }

    /// Remember a summary rejection for `cfg`'s endpoint+model.
    fn remember_summary_rejection(cfg: &ResponsesConfig) {
        let mut set = Self::summary_rejected()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set.insert(Self::summary_key(cfg));
    }

    /// True only for an HTTP 400 whose message concerns the
    /// `reasoning.summary` field — every other 400 (model, tools,
    /// sampling) must NOT trigger the summary-less retry.
    pub(crate) fn is_summary_rejection(status: Option<u16>, message: &str) -> bool {
        if status != Some(400) {
            return false;
        }
        let m = message.to_ascii_lowercase();
        m.contains("reasoning.summary")
            || m.contains("reasoning summary")
            || (m.contains("summary") && m.contains("reasoning"))
    }

    fn build_body_with_summary(
        &self,
        req: &CompletionRequest,
        include_summary: bool,
    ) -> Result<serde_json::Value> {
        let mut input: Vec<serde_json::Value> = Vec::new();
        for m in &req.messages {
            input.extend(message_to_input(m));
        }
        let tools: Vec<serde_json::Value> = req
            .tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })
            })
            .collect();
        let mut body = serde_json::json!({
            "model": self.cfg.model,
            "input": input,
            "stream": true,
        });
        if !req.system.is_empty() {
            body["instructions"] = serde_json::json!(req.system);
        }
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }
        if let Some(level) = parse_effort(&req.reasoning_effort)? {
            // `summary: "auto"` opts into visible reasoning summaries
            // (`response.reasoning_summary_text.delta`); without it
            // summary-capable models (e.g. Azure gpt-6.2-sol) stream
            // no thinking text at all. Endpoints that reject the
            // field with HTTP 400 are retried once without it and
            // remembered (see `stream`).
            let effort = responses_effort_for(&self.cfg.model, level);
            body["reasoning"] = if include_summary {
                serde_json::json!({ "effort": effort, "summary": "auto" })
            } else {
                serde_json::json!({ "effort": effort })
            };
        }
        if let Some(max) = req.max_tokens {
            body["max_output_tokens"] = serde_json::json!(max);
        }
        // Structured outputs: the Responses API takes the format under
        // `text.format`; pass the caller's value through verbatim.
        if let Some(format) = &req.response_format {
            body["text"] = serde_json::json!({ "format": format });
        }
        // Prompt caching: only when the operator opted in via
        // PRIMECORTEX_PROMPT_CACHE_KEY at construction. Unset writes
        // no field at all, keeping the body bit-identical.
        if let Some(key) = &self.prompt_cache_key {
            body["prompt_cache_key"] = serde_json::json!(key);
        }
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
        crate::check_env_outbound_policy("openai-responses", url)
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

fn message_to_input(m: &Message) -> Vec<serde_json::Value> {
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut items = Vec::new();
    let mut text = String::new();
    let mut media_blocks: Vec<serde_json::Value> = Vec::new();
    for part in &m.content {
        match part {
            ContentPart::Text { text: t } => text.push_str(t),
            ContentPart::Media {
                mime_type,
                data_base64,
                filename,
            } => {
                if mime_type.starts_with("image/") {
                    media_blocks.push(serde_json::json!({
                        "type": "input_image",
                        "image_url": format!("data:{mime_type};base64,{data_base64}"),
                    }));
                } else if mime_type == "application/pdf" {
                    media_blocks.push(serde_json::json!({
                        "type": "input_file",
                        "filename": filename.as_deref().unwrap_or("document.pdf"),
                        "file_data": format!("data:application/pdf;base64,{data_base64}"),
                    }));
                }
            }
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                if !text.is_empty() {
                    items.push(item_for(role, &text));
                    text.clear();
                }
                items.push(serde_json::json!({
                    "type": "function_call",
                    "call_id": id,
                    "name": name,
                    "arguments": arguments.to_string(),
                }));
            }
            ContentPart::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                if !text.is_empty() {
                    items.push(item_for(role, &text));
                    text.clear();
                }
                items.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": tool_call_id,
                    "output": content.to_string(),
                }));
            }
            ContentPart::Thinking { .. } | ContentPart::ThoughtSignature { .. } => {}
        }
    }
    if !media_blocks.is_empty() {
        let mut content = Vec::with_capacity(media_blocks.len() + 1);
        if !text.is_empty() {
            content.push(serde_json::json!({ "type": "input_text", "text": text }));
        }
        content.extend(media_blocks);
        items.push(serde_json::json!({ "role": role, "content": content }));
    } else if !text.is_empty() || items.is_empty() {
        items.push(item_for(role, &text));
    }
    items
}

fn item_for(role: &str, text: &str) -> serde_json::Value {
    serde_json::json!({
        "role": role,
        "content": [{ "type": "input_text", "text": text }],
    })
}

/// Partial function-call assembly, keyed by streaming `output_index`.
#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

/// BTreeMap (D20 residual): calls drain in deterministic index order.
type CallTable = BTreeMap<i64, PartialCall>;

/// Map one decoded SSE payload (its `type` field drives dispatch) into
/// provider events. Unknown event types are ignored, never fatal.
fn parse_payload(payload: &serde_json::Value, calls: &mut CallTable) -> Vec<Result<ProviderEvent>> {
    let ty = payload.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match ty {
        "response.output_text.delta" => str_delta(payload, "/delta"),
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            str_delta(payload, "/delta")
                .into_iter()
                .map(|e| {
                    e.map(|ev| match ev {
                        ProviderEvent::TextDelta(t) => ProviderEvent::ThinkingDelta(t),
                        other => other,
                    })
                })
                .collect()
        }
        "response.output_item.added" => {
            if payload.pointer("/item/type").and_then(|t| t.as_str()) == Some("function_call") {
                let idx = payload
                    .get("output_index")
                    .and_then(|i| i.as_i64())
                    .unwrap_or(0);
                let entry = calls.entry(idx).or_default();
                entry.id = payload
                    .pointer("/item/call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                entry.name = payload
                    .pointer("/item/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                entry.arguments = payload
                    .pointer("/item/arguments")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
            }
            Vec::new()
        }
        "response.function_call_arguments.delta" => {
            let idx = payload
                .get("output_index")
                .and_then(|i| i.as_i64())
                .unwrap_or(0);
            if let Some(delta) = payload.get("delta").and_then(|d| d.as_str()) {
                calls.entry(idx).or_default().arguments.push_str(delta);
            }
            Vec::new()
        }
        "response.output_item.done" => {
            if payload.pointer("/item/type").and_then(|t| t.as_str()) == Some("function_call") {
                let idx = payload
                    .get("output_index")
                    .and_then(|i| i.as_i64())
                    .unwrap_or(0);
                // Prefer the finished item's fields over the fragments.
                let item = payload.get("item");
                let mut partial = calls.remove(&idx).unwrap_or_default();
                if let Some(id) = item.and_then(|i| i.get("call_id")).and_then(|v| v.as_str()) {
                    partial.id = id.to_owned();
                }
                if let Some(name) = item.and_then(|i| i.get("name")).and_then(|v| v.as_str()) {
                    partial.name = name.to_owned();
                }
                if let Some(args) = item
                    .and_then(|i| i.get("arguments"))
                    .and_then(|v| v.as_str())
                {
                    partial.arguments = args.to_owned();
                }
                if partial.id.is_empty() && partial.name.is_empty() {
                    return Vec::new();
                }
                return vec![Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id: partial.id,
                    name: partial.name,
                    arguments: parse_tool_arguments(&partial.arguments),
                }))];
            }
            Vec::new()
        }
        "response.completed" | "response.incomplete" => {
            let response = payload.get("response");
            let usage = response.and_then(|r| r.get("usage"));
            // W5 T33: an incomplete cut by max_output_tokens is a
            // length finish so callers run truncation recovery;
            // other incomplete reasons keep the passthrough label.
            let finish = if ty == "response.incomplete"
                && response
                    .and_then(|r| r.pointer("/incomplete_details/reason"))
                    .and_then(|x| x.as_str())
                    == Some("max_output_tokens")
            {
                "length".to_owned()
            } else {
                response
                    .and_then(|r| r.get("status"))
                    .and_then(|s| s.as_str())
                    .unwrap_or(if ty == "response.incomplete" {
                        "incomplete"
                    } else {
                        "stop"
                    })
                    .to_owned()
            };
            let mut events = vec![Ok(ProviderEvent::Done {
                finish_reason: canonical_finish_reason(&finish),
                prompt_tokens: usage_u32(usage, "input_tokens"),
                completion_tokens: usage_u32(usage, "output_tokens"),
            })];
            // Reasoning tokens are a subset of output_tokens (never
            // added on top): report them beside Done so encrypted-
            // only reasoning still shows an honest count.
            if let Some(reasoning_tokens) = usage
                .and_then(|u| u.pointer("/output_tokens_details/reasoning_tokens"))
                .and_then(|v| v.as_u64())
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
            {
                events.insert(
                    0,
                    Ok(ProviderEvent::ReasoningUsage {
                        reasoning_tokens: Some(reasoning_tokens),
                    }),
                );
            }
            events
        }
        "response.failed" | "error" => {
            let message = payload
                .pointer("/response/error/message")
                .or_else(|| payload.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("response failed");
            vec![Err(PrimeCortexError::ProviderDetailed {
                status: None,
                message: format!("responses stream error: {message}"),
            })]
        }
        _ => Vec::new(),
    }
}

fn usage_u32(usage: Option<&serde_json::Value>, key: &str) -> Option<u32> {
    usage
        .and_then(|u| u.get(key))
        .and_then(|v| v.as_u64())
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

fn str_delta(payload: &serde_json::Value, pointer: &str) -> Vec<Result<ProviderEvent>> {
    match payload.pointer(pointer).and_then(|v| v.as_str()) {
        Some(text) if !text.is_empty() => vec![Ok(ProviderEvent::TextDelta(text.to_owned()))],
        _ => Vec::new(),
    }
}

fn events_stream(
    frames: impl Stream<Item = std::result::Result<SseFrame, String>> + Send + 'static,
) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> {
    Box::pin(stream::unfold(
        (
            Box::pin(frames),
            CallTable::new(),
            Vec::<Result<ProviderEvent>>::new(),
        ),
        |(mut inner, mut calls, mut pending)| async move {
            loop {
                if !pending.is_empty() {
                    let ev = pending.remove(0);
                    return Some((ev, (inner, calls, pending)));
                }
                match inner.next().await {
                    Some(Ok(frame)) => {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&frame.data) {
                            pending.extend(parse_payload(&value, &mut calls));
                        }
                    }
                    Some(Err(e)) => {
                        return Some((
                            Err(PrimeCortexError::ProviderDetailed {
                                status: None,
                                message: e,
                            }),
                            (inner, calls, pending),
                        ));
                    }
                    None => {
                        if pending.is_empty() {
                            // Flush still-open calls so a stream that ended
                            // without output_item.done does not lose them.
                            for (_, partial) in std::mem::take(&mut calls) {
                                if !partial.id.is_empty() || !partial.name.is_empty() {
                                    pending.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                                        id: partial.id,
                                        name: partial.name,
                                        arguments: parse_tool_arguments(&partial.arguments),
                                    })));
                                }
                            }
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

#[async_trait]
impl Provider for ResponsesProvider {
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
        let url = format!("{}/responses", self.cfg.base_url.trim_end_matches('/'));
        let names = crate::wire_names::WireNames::apply(&mut req);
        let body = self.build_body(&req)?;
        // D6: one idempotency key per logical call, reused on retries.
        let idempotency_key = crate::idempotency::generate_idempotency_key();
        let post = |body: serde_json::Value, key: String| {
            let url = url.clone();
            async move { self.post_once(&url, &body, Some(&key)).await }
        };
        let resp = match retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            post(body.clone(), idempotency_key.clone())
        })
        .await
        {
            Ok(resp) => resp,
            Err(err) => {
                // `summary` rejected (HTTP 400 about the field):
                // remember endpoint+model, retry ONCE without it.
                // Any other error keeps its original meaning.
                let (status, message) = match &err {
                    PrimeCortexError::ProviderDetailed { status, message } => {
                        (*status, message.clone())
                    }
                    _ => (None, String::new()),
                };
                if body.pointer("/reasoning/summary").is_some()
                    && Self::is_summary_rejection(status, &message)
                {
                    Self::remember_summary_rejection(&self.cfg);
                    let bare = self.build_body_with_summary(&req, false)?;
                    retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
                        post(bare.clone(), idempotency_key.clone())
                    })
                    .await?
                } else {
                    return Err(err);
                }
            }
        };
        Ok(names.decode(events_stream(sse_frames(with_idle_timeout(
            resp.bytes_stream(),
            self.cfg.retry.idle_timeout,
        )))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_calls() -> CallTable {
        BTreeMap::new()
    }

    #[test]
    fn parses_text_and_reasoning_deltas() {
        let mut calls = no_calls();
        let v: serde_json::Value =
            serde_json::from_str(r#"{"type":"response.output_text.delta","delta":"hel"}"#)
                .expect("json");
        let evts = parse_payload(&v, &mut calls);
        assert_eq!(evts.len(), 1);
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::TextDelta(t)) if t == "hel"
        ));
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.reasoning_summary_text.delta","delta":"why"}"#,
        )
        .expect("json");
        let evts = parse_payload(&v, &mut calls);
        assert_eq!(evts.len(), 1);
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::ThinkingDelta(t)) if t == "why"
        ));
    }

    #[test]
    fn assembles_function_call_from_fragments() {
        let mut calls = no_calls();
        let added: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"c1","name":"fs.read","arguments":""}}"#,
        )
        .expect("json");
        assert!(parse_payload(&added, &mut calls).is_empty());
        let delta: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":"}"#,
        )
        .expect("json");
        assert!(parse_payload(&delta, &mut calls).is_empty());
        let delta2: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"a.txt\"}"}"#,
        )
        .expect("json");
        assert!(parse_payload(&delta2, &mut calls).is_empty());
        let done: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"c1","name":"fs.read","arguments":"{\"path\":\"a.txt\"}"}}"#,
        )
        .expect("json");
        let evts = parse_payload(&done, &mut calls);
        assert_eq!(evts.len(), 1);
        match &evts[0] {
            Ok(ProviderEvent::ToolCall(c)) => {
                assert_eq!(c.id, "c1");
                assert_eq!(c.name, "fs.read");
                assert_eq!(c.arguments["path"], serde_json::json!("a.txt"));
            }
            other => panic!("expected tool call, got {other:?}"),
        }
    }

    #[test]
    fn completed_carries_usage_and_unknown_events_are_ignored() {
        let mut calls = no_calls();
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":11,"output_tokens":7,"output_tokens_details":{"reasoning_tokens":5}}}}"#,
        )
        .expect("json");
        let evts = parse_payload(&v, &mut calls);
        // ReasoningUsage rides immediately before Done; the count
        // stays a subset of completion (7), never added on top.
        assert_eq!(evts.len(), 2, "{evts:?}");
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::ReasoningUsage {
                reasoning_tokens: Some(5)
            })
        ));
        assert!(matches!(
            &evts[1],
            Ok(ProviderEvent::Done { finish_reason, prompt_tokens: Some(11), completion_tokens: Some(7) })
            if finish_reason == "stop"
        ));
        let unknown: serde_json::Value =
            serde_json::from_str(r#"{"type":"response.in_progress"}"#).expect("json");
        assert!(parse_payload(&unknown, &mut calls).is_empty());
        // Incomplete is terminal but NOT clean: Done with the
        // passthrough reason, never a silent no-event and never stop.
        let incomplete: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.incomplete","response":{"status":"incomplete","usage":{"input_tokens":5,"output_tokens":2}}}"#,
        )
        .expect("json");
        let evts = parse_payload(&incomplete, &mut calls);
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::Done { finish_reason, .. }) if finish_reason == "incomplete"
        ));
        // W5 T33: max_output_tokens incomplete maps to length so
        // the agent runs truncation recovery instead of a plain stop.
        let cut: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":5,"output_tokens":2}}}"#,
        )
        .expect("json");
        let evts = parse_payload(&cut, &mut calls);
        assert!(matches!(
            &evts[0],
            Ok(ProviderEvent::Done { finish_reason, .. }) if finish_reason == "length"
        ));
    }

    #[test]
    fn truncated_function_call_arguments_are_marked_not_null() {
        let mut calls = no_calls();
        let done_item: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c9","name":"fs.read","arguments":"{\"path\":"}}"#,
        )
        .expect("json");
        let evts = parse_payload(&done_item, &mut calls);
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
    fn build_body_maps_tools_reasoning_and_instructions() {
        let p = ResponsesProvider::new(ResponsesConfig::default());
        let req = CompletionRequest {
            system: "SYS".into(),
            messages: vec![Message::user("hi")],
            tools: vec![primecortex_types::ToolDefinition {
                name: "fs.read".into(),
                description: "read".into(),
                parameters: serde_json::json!({"type": "object"}),
                requires_approval: false,
                mutates: false,
            }],
            reasoning_effort: "max".into(),
            max_tokens: Some(99),
            response_format: None,
        };
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["instructions"], serde_json::json!("SYS"));
        assert_eq!(body["tools"][0]["name"], serde_json::json!("fs.read"));
        // `summary: "auto"` opts into visible reasoning summaries.
        assert_eq!(body["reasoning"]["summary"], serde_json::json!("auto"));
        // D4: default model gpt-4o caps "max" at the xhigh ceiling.
        assert_eq!(body["reasoning"]["effort"], serde_json::json!("xhigh"));
        // GPT-6 generation accepts native `max` on Responses
        // (OpenAI reasoning guide); the summary fallback body drops
        // only the summary field.
        let mut p6 = ResponsesProvider::new(ResponsesConfig {
            model: "gpt-6.2-sol".into(),
            ..ResponsesConfig::default()
        });
        p6.prompt_cache_key = None;
        let body6 = p6.build_body(&req).expect("body6");
        assert_eq!(body6["reasoning"]["effort"], serde_json::json!("max"));
        assert_eq!(body6["reasoning"]["summary"], serde_json::json!("auto"));
        let bare6 = p6.build_body_with_summary(&req, false).expect("bare6");
        assert_eq!(bare6["reasoning"]["effort"], serde_json::json!("max"));
        assert!(bare6["reasoning"].get("summary").is_none());
        assert_eq!(body["max_output_tokens"], serde_json::json!(99));
        assert_eq!(body["input"][0]["role"], serde_json::json!("user"));
    }

    #[test]
    fn build_body_passes_response_format_as_text_format_and_cache_key() {
        let mut p = ResponsesProvider::new(ResponsesConfig::default());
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
            reasoning_effort: "max".into(),
            max_tokens: None,
            response_format: Some(format.clone()),
        };
        p.prompt_cache_key = None;
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["text"]["format"], format);
        assert!(body.get("prompt_cache_key").is_none());
        assert!(body.get("response_format").is_none());
        p.prompt_cache_key = Some("route-a".to_owned());
        let body = p.build_body(&req).expect("body");
        assert_eq!(body["text"]["format"], format);
        assert_eq!(body["prompt_cache_key"], serde_json::json!("route-a"));
        let bare = CompletionRequest {
            response_format: None,
            ..req
        };
        let body = p.build_body(&bare).expect("body");
        assert!(body.get("text").is_none());
    }

    #[test]
    fn unknown_effort_errors_and_debug_redacts_key() {
        let p = ResponsesProvider::new(ResponsesConfig::default());
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "ludicrous".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        assert!(p.build_body(&req).is_err());
        let secret = "sk-resp-secret-777";
        let cfg = ResponsesConfig {
            api_key: secret.to_owned(),
            ..ResponsesConfig::default()
        };
        assert!(!format!("{cfg:?}").contains(secret));
    }

    #[test]
    fn failed_response_is_an_error_event() {
        let mut calls = no_calls();
        let v: serde_json::Value = serde_json::from_str(
            r#"{"type":"response.failed","response":{"error":{"message":"boom"}}}"#,
        )
        .expect("json");
        let evts = parse_payload(&v, &mut calls);
        assert_eq!(evts.len(), 1);
        assert!(matches!(
            &evts[0],
            Err(PrimeCortexError::ProviderDetailed { message, .. }) if message.contains("boom")
        ));
    }
    #[test]
    fn summary_rejection_only_for_400_about_summary() {
        assert!(ResponsesProvider::is_summary_rejection(
            Some(400),
            "unknown field reasoning.summary"
        ));
        assert!(ResponsesProvider::is_summary_rejection(
            Some(400),
            "reasoning summary is not supported for this model"
        ));
        // Other 400s and other statuses never trigger the retry.
        assert!(!ResponsesProvider::is_summary_rejection(
            Some(400),
            "model not found"
        ));
        assert!(!ResponsesProvider::is_summary_rejection(
            Some(400),
            "invalid `effort` value"
        ));
        assert!(!ResponsesProvider::is_summary_rejection(
            Some(500),
            "reasoning.summary failed"
        ));
        assert!(!ResponsesProvider::is_summary_rejection(
            None,
            "reasoning.summary failed"
        ));
    }
}
