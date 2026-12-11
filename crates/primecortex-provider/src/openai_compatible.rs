//! OpenAI-compatible chat-completions client (streaming SSE).
//!
//! Works with any `/v1/chat/completions` endpoint: LutzRouter, OpenRouter,
//! OpenAI, Meta Model API gateways and local servers. The recommended live
//! default is `meta/muse-ember-1.1` with `reasoning_effort: "max"`.
//!
//! Hardening: requests and `GET /models` go through [`retry`] with
//! exponential backoff + jitter for 429/5xx, honour a per-request timeout,
//! and map HTTP failures to `PrimeCortexError::ProviderDetailed` carrying
//! the status code. Only the initial request is retried — once a stream
//! has started, mid-stream failures surface as stream errors (no replay),
//! so a turn is never silently duplicated.

use super::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper, retry};
use super::{
    CompletionRequest, ModelInfo, Provider, ProviderEvent, ToolCallRequest,
    canonical_finish_reason, parse_tool_arguments,
};
use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use reqwest::{Client, StatusCode};
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

/// Config for an OpenAI-compatible endpoint.
#[derive(Debug, Clone)]
pub struct OpenAiCompatibleConfig {
    /// Base URL without trailing slash, e.g. `https://router.example/v1`.
    pub base_url: String,
    /// API key (from env; never logged).
    pub api_key: String,
    /// Model id to call.
    pub model: String,
    /// Provider slug for telemetry, e.g. `lutzrouter`.
    pub slug: String,
    /// Retry + timeout policy (`Default::default()` = sensible backoff).
    pub retry: RetryConfig,
}

impl Default for OpenAiCompatibleConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:11434/v1".to_owned(),
            api_key: String::new(),
            model: "meta/muse-ember-1.1".to_owned(),
            slug: "openai-compatible".to_owned(),
            retry: RetryConfig::default(),
        }
    }
}

/// Streaming OpenAI-compatible provider.
pub struct OpenAiCompatibleProvider {
    cfg: OpenAiCompatibleConfig,
    client: Client,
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
        let mut builder = Client::builder();
        if let Some(timeout) = cfg.retry.request_timeout {
            builder = builder.timeout(timeout);
        }
        // Supplemental CA bundle: when SSL_CERT_FILE names a PEM
        // bundle, trust it in addition to the bundled roots (rustls
        // does not read SSL_CERT_FILE by itself). This is the
        // standard environment variable every operator knows; the
        // path is never hardcoded. Unreadable/invalid files are
        // ignored — the request then fails honestly at TLS time
        // instead of silently disabling verification.
        if let Ok(ca) = std::env::var("SSL_CERT_FILE")
            && !ca.trim().is_empty()
            && let Ok(pem) = std::fs::read(&ca)
            && let Ok(cert) = reqwest::Certificate::from_pem(&pem)
        {
            builder = builder.add_root_certificate(cert);
        }
        let client = builder.build().unwrap_or_else(|_| Client::new());
        Self {
            cfg,
            client,
            sleeper,
            jitter,
            prompt_cache_key: super::prompt_cache_key_from_env(),
        }
    }

    fn build_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut messages: Vec<serde_json::Value> = Vec::new();
        if !req.system.is_empty() {
            messages.push(serde_json::json!({ "role": "system", "content": req.system }));
        }
        for m in &req.messages {
            messages.push(message_to_wire(m));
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
        let mut body = serde_json::json!({
            "model": self.cfg.model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::json!(tools);
        }
        if !req.reasoning_effort.is_empty() && req.reasoning_effort != "none" {
            body["reasoning_effort"] = serde_json::json!(req.reasoning_effort);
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
        body
    }

    /// One HTTP attempt for `POST /chat/completions`; returns the response
    /// on 2xx, `ProviderDetailed` (with status) otherwise.
    async fn post_once(&self, url: &str, body: &serde_json::Value) -> Result<reqwest::Response> {
        let send = self
            .client
            .post(url)
            .bearer_auth(&self.cfg.api_key)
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

fn message_to_wire(m: &Message) -> serde_json::Value {
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut tool_calls: Vec<serde_json::Value> = Vec::new();
    let mut text = String::new();
    let mut tool_call_id: Option<String> = None;
    for part in &m.content {
        match part {
            ContentPart::Text { text: t } => text.push_str(t),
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
            ContentPart::Thinking { .. } => {}
        }
    }
    if role == "tool" {
        return serde_json::json!({
            "role": "tool",
            "tool_call_id": tool_call_id.unwrap_or_default(),
            "content": text,
        });
    }
    let mut v = serde_json::json!({"role": role, "content": text});
    if !tool_calls.is_empty() {
        v["tool_calls"] = serde_json::json!(tool_calls);
    }
    v
}

/// Parse one SSE `data:` payload into provider events, updating the
/// partial-tool-call assembly table keyed by streaming index.
fn parse_chunk(
    payload: &str,
    assembling: &mut HashMap<i64, (String, String, String)>,
) -> Vec<Result<ProviderEvent>> {
    if payload.trim() == "[DONE]" {
        return assembling
            .drain()
            .map(|(_, (id, name, args))| {
                Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id,
                    name,
                    arguments: parse_tool_arguments(&args),
                }))
            })
            .collect();
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    // Usage-only chunks (stream_options.include_usage) may carry no choice.
    if let Some(finish) = v
        .pointer("/choices/0/finish_reason")
        .and_then(|x| x.as_str())
    {
        let usage = v.get("usage");
        // Assembled tool calls go out BEFORE `Done`: `Done` means the
        // model turn is finished, so consumers that stop at `Done`
        // must already hold every call of this step.
        for (_, (id, name, args)) in assembling.drain() {
            events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                id,
                name,
                arguments: parse_tool_arguments(&args),
            })));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: canonical_finish_reason(finish),
            prompt_tokens: usage
                .and_then(|u| u.get("prompt_tokens"))
                .and_then(|x| x.as_u64())
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
            completion_tokens: usage
                .and_then(|u| u.get("completion_tokens"))
                .and_then(|x| x.as_u64())
                .map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
        }));
        return events;
    }
    let Some(choice) = v.pointer("/choices/0") else {
        return events;
    };
    if let Some(reasoning) = choice
        .pointer("/delta/reasoning_content")
        .and_then(|x| x.as_str())
        && !reasoning.is_empty()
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
            let entry = assembling
                .entry(idx)
                .or_insert_with(|| (String::new(), String::new(), String::new()));
            if let Some(id) = call.pointer("/id").and_then(|x| x.as_str()) {
                entry.0.push_str(id);
            }
            if let Some(name) = call.pointer("/function/name").and_then(|x| x.as_str()) {
                entry.1.push_str(name);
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

type ByteStreamItem = std::result::Result<bytes::Bytes, reqwest::Error>;

type SseState = (
    Pin<Box<dyn Stream<Item = ByteStreamItem> + Send>>,
    String,
    HashMap<i64, (String, String, String)>,
    std::collections::VecDeque<Result<ProviderEvent>>,
);

fn sse_stream(
    byte_stream: impl Stream<Item = ByteStreamItem> + Send + 'static,
) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> {
    Box::pin(stream::unfold(
        (
            Box::pin(byte_stream) as Pin<Box<dyn Stream<Item = ByteStreamItem> + Send>>,
            String::new(),
            HashMap::<i64, (String, String, String)>::new(),
            std::collections::VecDeque::new(),
        ),
        |(mut inner, mut buffer, mut assembling, mut pending): SseState| async move {
            loop {
                if let Some(ev) = pending.pop_front() {
                    return Some((ev, (inner, buffer, assembling, pending)));
                }
                if let Some(pos) = buffer.find("\n\n") {
                    let frame = buffer[..pos].to_owned();
                    buffer.drain(..pos + 2);
                    for line in frame.lines() {
                        if let Some(data) = line.strip_prefix("data:") {
                            pending.extend(parse_chunk(data.trim(), &mut assembling));
                        }
                    }
                    continue;
                }
                match inner.next().await {
                    Some(Ok(bytes)) => {
                        buffer.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    Some(Err(e)) => {
                        return Some((
                            Err(PrimeCortexError::ProviderDetailed {
                                status: None,
                                message: format!("stream error: {e}"),
                            }),
                            (inner, buffer, assembling, pending),
                        ));
                    }
                    None => {
                        if !buffer.trim().is_empty() {
                            let rest = std::mem::take(&mut buffer);
                            for line in rest.lines() {
                                if let Some(data) = line.strip_prefix("data:") {
                                    pending.extend(parse_chunk(data.trim(), &mut assembling));
                                }
                            }
                            continue;
                        }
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
impl Provider for OpenAiCompatibleProvider {
    fn slug(&self) -> &str {
        &self.cfg.slug
    }

    fn default_model(&self) -> &str {
        &self.cfg.model
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = format!(
            "{}/chat/completions",
            self.cfg.base_url.trim_end_matches('/')
        );
        let body = self.build_body(&req);
        let resp = retry(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let body = body.clone();
            let url = url.clone();
            async move { self.post_once(&url, &body).await }
        })
        .await?;
        Ok(sse_stream(resp.bytes_stream()))
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        let url = format!("{}/models", self.cfg.base_url.trim_end_matches('/'));
        let client = self.client.clone();
        let api_key = self.cfg.api_key.clone();
        let timeout = self.cfg.retry.request_timeout;
        let resp = retry(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let client = client.clone();
            let api_key = api_key.clone();
            let url = url.clone();
            async move {
                let send = client.get(&url).bearer_auth(&api_key).send();
                let resp = match timeout {
                    Some(t) => match tokio::time::timeout(t, send).await {
                        Ok(r) => r,
                        Err(_) => {
                            return Err(PrimeCortexError::ProviderDetailed {
                                status: None,
                                message: format!("request timed out after {t:?}"),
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
        })
        .await?;
        let body: serde_json::Value =
            resp.json()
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
    fn parses_text_and_done_chunks() {
        let mut asm = HashMap::new();
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#,
            &mut asm,
        );
        assert_eq!(evts.len(), 1);
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
            &mut asm,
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
    fn assembles_tool_call_fragments() {
        let mut asm = HashMap::new();
        parse_chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs.read","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
            &mut asm,
        );
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.txt\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            &mut asm,
        );
        assert!(
            evts.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::ToolCall(_))))
        );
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
        let mut asm = HashMap::new();
        parse_chunk(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"fs.read","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
            &mut asm,
        );
        let evts = parse_chunk(
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            &mut asm,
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
        let body = p.build_body(&req);
        assert_eq!(body["response_format"], format);
        assert!(body.get("prompt_cache_key").is_none());
        // Cache key on: written verbatim, format untouched.
        p.prompt_cache_key = Some("route-a".to_owned());
        let body = p.build_body(&req);
        assert_eq!(body["response_format"], format);
        assert_eq!(body["prompt_cache_key"], serde_json::json!("route-a"));
        // No format requested: field stays absent.
        let bare = CompletionRequest {
            response_format: None,
            ..req
        };
        let body = p.build_body(&bare);
        assert!(body.get("response_format").is_none());
    }

    #[test]
    fn parses_models_body() {
        let body = serde_json::json!({
            "data": [
                {"id": "meta/muse-ember-1.1", "owned_by": "lutzrouter"},
                {"id": "other-model"},
                {"no_id": true}
            ]
        });
        let models = parse_models(&body);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "meta/muse-ember-1.1");
        assert_eq!(models[0].owned_by.as_deref(), Some("lutzrouter"));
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
            "{\"data\":[{\"id\":\"meta/muse-ember-1.1\",\"owned_by\":\"lutzrouter\"}]}",
            "application/json",
        )
        .await;
        let p = test_provider(base);
        let models = p.list_models().await.expect("models");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "meta/muse-ember-1.1");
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
}
