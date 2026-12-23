//! Google Gemini transport (`POST /v1beta/models/{model}:streamGenerateContent?alt=sse`).
//!
//! Same [`Provider`] trait, Gemini wire: `contents` with `user`/`model`
//! roles, function calls as `functionCall` parts (tool results back as
//! `functionResponse` parts), a top-level `systemInstruction`, and
//! SSE `data:` frames carrying one `candidates` chunk each. Auth is the
//! `x-goog-api-key` header. Text parts map to
//! [`ProviderEvent::TextDelta`], `thought` parts to
//! [`ProviderEvent::ThinkingDelta`], function-call parts to assembled
//! [`ProviderEvent::ToolCall`]s, and a chunk's `finishReason` to
//! [`ProviderEvent::Done`] with usage from `usageMetadata`.
//!
//! Hardening mirrors the other transports: initial-request retry for
//! 429/5xx only, per-request timeouts, and `ProviderDetailed` on
//! non-2xx. Honest boundaries (see `docs/PROVIDER-MATRIX.md`): this
//! wire is **fixture-tested only — no live verification has happened**;
//! `CompletionRequest::response_format` and prompt-cache env settings
//! are not sent (Gemini has no wire field mapping here; structured
//! output would travel as `generationConfig.responseMimeType`/schema,
//! which this transport deliberately does not invent). `reasoning_effort`
//! IS translated to a thinking config via the shared effort map
//! (`effort.rs`): Gemini 3/4 `thinkingLevel`, Gemini 2.5
//! `thinkingBudget`; unknown words error instead of downgrading. Function
//! calls are emitted per streamed `functionCall` part; a server that
//! splits one call's arguments across chunks would surface multiple
//! partial calls rather than a merged one.

use super::bedrock::percent_encode_path_segment;
use super::effort::{gemini_thinking_budget as effort_budget, parse_effort};
use super::http_client::{ClientSlot, with_idle_timeout};
use super::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper};
use super::sse::{SseFrame, sse_frames};
use super::wire_error::{ProviderHttpError, retry_http, status_error_internal};
use super::{
    CompletionRequest, Provider, ProviderEvent, ToolCallRequest, canonical_finish_reason,
    env_nonempty,
};
use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use std::pin::Pin;
use std::sync::Arc;

/// Default Gemini API base (v1beta is where `streamGenerateContent` lives).
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
/// Default model when a config names none.
pub const DEFAULT_MODEL: &str = "gemini-3.5-flash";

/// Config for a Gemini endpoint.
#[derive(Clone)]
pub struct GeminiConfig {
    /// Base URL without trailing slash
    /// (default [`DEFAULT_BASE_URL`]).
    pub base_url: String,
    /// API key sent as `x-goog-api-key` (from env; never logged).
    pub api_key: String,
    /// Model id in the URL path (`models/{model}:streamGenerateContent`).
    pub model: String,
    /// Provider slug for telemetry.
    pub slug: String,
    /// Retry + timeout policy.
    pub retry: RetryConfig,
}

impl Default for GeminiConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_key: String::new(),
            model: DEFAULT_MODEL.to_owned(),
            slug: "gemini".to_owned(),
            retry: RetryConfig::default(),
        }
    }
}

impl std::fmt::Debug for GeminiConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &super::redacted_debug(&self.api_key))
            .field("model", &self.model)
            .field("slug", &self.slug)
            .field("retry", &self.retry)
            .finish()
    }
}

impl GeminiConfig {
    /// Build from the environment: key from `GEMINI_API_KEY`, falling
    /// back to `PRIMECORTEX_GEMINI_API_KEY`; base URL from
    /// `GEMINI_BASE_URL` when set. Missing keys stay empty here; the
    /// provider fails loudly at first use naming the missing vars
    /// instead of sending a keyless request (same rule as Bedrock).
    #[must_use]
    pub fn from_env(model: impl Into<String>) -> Self {
        let api_key = api_key_from(
            env_nonempty("GEMINI_API_KEY"),
            env_nonempty("PRIMECORTEX_GEMINI_API_KEY"),
        );
        Self {
            base_url: env_nonempty("GEMINI_BASE_URL")
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned()),
            api_key,
            model: model.into(),
            ..Self::default()
        }
    }

    /// The `streamGenerateContent` SSE URL for this config.
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url.trim_end_matches('/'),
            percent_encode_path_segment(&self.model)
        )
    }
}

/// `GEMINI_API_KEY` wins over the `PRIMECORTEX_`-prefixed fallback;
/// empty when neither is set.
fn api_key_from(primary: Option<String>, fallback: Option<String>) -> String {
    primary.or(fallback).unwrap_or_default()
}

/// Streaming Gemini provider.
pub struct GeminiProvider {
    cfg: GeminiConfig,
    client: ClientSlot,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn JitterSource>,
}

impl GeminiProvider {
    /// Build a provider from config (tokio sleeper + clock jitter).
    #[must_use]
    pub fn new(cfg: GeminiConfig) -> Self {
        Self::with_seams(cfg, Arc::new(TokioSleeper), Arc::new(ClockJitter))
    }

    /// Build with injected sleeper/jitter seams (tests: no real sleeps).
    #[must_use]
    pub fn with_seams(
        cfg: GeminiConfig,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn JitterSource>,
    ) -> Self {
        let client = ClientSlot::from_retry_config(&cfg.retry);
        Self {
            cfg,
            client,
            sleeper,
            jitter,
        }
    }

    fn build_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        let mut contents: Vec<serde_json::Value> = Vec::new();
        let mut system_text = req.system.clone();
        for m in &req.messages {
            if m.role == Role::System {
                for part in &m.content {
                    if let ContentPart::Text { text } = part {
                        if !system_text.is_empty() {
                            system_text.push('\n');
                        }
                        system_text.push_str(text);
                    }
                }
                continue;
            }
            if let Some(wire) = message_to_wire(m) {
                contents.push(wire);
            }
        }
        let mut body = serde_json::json!({ "contents": contents });
        if !system_text.is_empty() {
            body["systemInstruction"] = serde_json::json!({
                "parts": [{ "text": system_text }],
            });
        }
        if !req.tools.is_empty() {
            let decls = crate::gemini_schema::function_declarations(&req.tools);
            body["tools"] = serde_json::json!([{ "functionDeclarations": decls }]);
        }
        let mut gen_cfg = serde_json::Map::new();
        if let Some(max) = req.max_tokens {
            gen_cfg.insert("maxOutputTokens".to_owned(), serde_json::json!(max));
        }
        if let Some(tc) = gemini_thinking_config(&self.cfg.model, &req.reasoning_effort)? {
            gen_cfg.insert("thinkingConfig".to_owned(), tc);
        }
        if !gen_cfg.is_empty() {
            body["generationConfig"] = serde_json::Value::Object(gen_cfg);
        }
        Ok(body)
    }

    async fn post_once(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> std::result::Result<reqwest::Response, ProviderHttpError> {
        let client = self
            .client
            .clone_client()
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        crate::check_env_outbound_policy("google", url)
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        let mut send = client.post(url);
        if !self.cfg.api_key.is_empty() {
            send = send.header("x-goog-api-key", &self.cfg.api_key);
        }
        let send = send.json(body).send();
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

/// Returns `true` when `model` is a Gemini 3.x/4.x+ generation model that expects
/// `thinkingConfig.thinkingLevel` (`minimal` | `low` | `medium` | `high`) instead of `thinkingBudget`.
#[must_use]
pub(crate) fn is_gemini_3_or_newer(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower
        .strip_prefix("publishers/google/models/")
        .or_else(|| lower.strip_prefix("google/"))
        .unwrap_or(&lower);
    if bare.starts_with("gemini-omni") || bare.starts_with("gemini-nano-banana") {
        return true;
    }
    if let Some(rest) = bare.strip_prefix("gemini-") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        // Named models (`gemini-helium`) came after version 3; only the
        // first generation had no number either.
        return match digits.parse::<u32>() {
            Ok(major) => major >= 3,
            Err(_) => !rest.starts_with("pro") && !rest.starts_with("ultra"),
        };
    }
    false
}

/// Build the Gemini `generationConfig.thinkingConfig` object for `model` and `reasoning_effort`.
///
/// - Gemini 3/4+: uses `thinkingLevel` (`minimal` | `low` | `medium` |
///   `high`, plus `xhigh` on the models that accept it — 4-Neon,
///   4-Hydrogen, Helium; see `effort::gemini_thinking_level_for`) +
///   `includeThoughts`.
/// - Gemini 2.5 (fallback): uses `thinkingBudget` tokens.
/// - Empty effort: `Ok(None)` (provider default). Explicit
///   `none`/`off`: thinking disabled (`thinkingBudget: 0` on 2.5,
///   `thinkingLevel: minimal` without thoughts on 3+). Unknown
///   words: `Err` (D4 — never a silent downgrade to medium).
pub(crate) fn gemini_thinking_config(
    model: &str,
    effort: &str,
) -> Result<Option<serde_json::Value>> {
    let word = effort.trim().to_ascii_lowercase();
    if word.is_empty() {
        return Ok(None);
    }
    let newer = is_gemini_3_or_newer(model);
    if word == "none" || word == "off" {
        return Ok(Some(if newer {
            serde_json::json!({ "thinkingLevel": "minimal" })
        } else {
            serde_json::json!({ "thinkingBudget": 0 })
        }));
    }
    let Some(level) = parse_effort(effort)? else {
        return Ok(None);
    };
    if newer {
        let mut tc = serde_json::json!({ "thinkingLevel": crate::effort::gemini_thinking_level_for(model, level) });
        tc["includeThoughts"] = serde_json::json!(true);
        return Ok(Some(tc));
    }
    let budget = effort_budget(level);
    let mut tc = serde_json::json!({ "thinkingBudget": budget });
    if budget > 0 {
        tc["includeThoughts"] = serde_json::json!(true);
    }
    Ok(Some(tc))
}

/// Gemini `args`/tool-result payloads must be JSON objects (Struct);
/// a non-object value is wrapped rather than sent malformed.
fn object_or_wrapped(value: &serde_json::Value) -> serde_json::Value {
    if value.is_object() {
        value.clone()
    } else {
        serde_json::json!({ "value": value })
    }
}

/// Map one internal message to a Gemini `contents` entry. Assistant
/// turns are role `model`; tool results become `user` turns carrying
/// `functionResponse` parts. Gemini 3/4 `thoughtSignature` entries are
/// re-attached to their exact `functionCall` or text/thought part.
pub(crate) fn message_to_wire(m: &Message) -> Option<serde_json::Value> {
    let role = match m.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "model",
        Role::System => return None,
    };
    let mut sig_by_call: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for part in &m.content {
        if let ContentPart::ThoughtSignature {
            signature,
            tool_call_id: Some(cid),
        } = part
        {
            sig_by_call.insert(cid.as_str(), signature.as_str());
        }
    }
    let mut parts: Vec<serde_json::Value> = Vec::new();
    for part in &m.content {
        match part {
            ContentPart::Text { text } => {
                parts.push(serde_json::json!({ "text": text }));
            }
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                let mut fc_part = serde_json::json!({
                    "functionCall": {
                        "name": name,
                        "args": object_or_wrapped(arguments),
                    },
                });
                if let Some(sig) = sig_by_call.get(id.as_str()) {
                    fc_part["thoughtSignature"] = serde_json::json!(sig);
                }
                parts.push(fc_part);
            }
            ContentPart::ToolResult {
                tool_call_id,
                name,
                content,
                ..
            } => {
                let fn_name = if name.is_empty() { tool_call_id } else { name };
                parts.push(serde_json::json!({
                    "functionResponse": {
                        "name": fn_name,
                        "response": object_or_wrapped(content),
                    },
                }));
            }
            ContentPart::Media {
                mime_type,
                data_base64,
                ..
            } => {
                parts.push(serde_json::json!({
                    "inlineData": {
                        "mimeType": mime_type,
                        "data": data_base64,
                    }
                }));
            }
            ContentPart::Thinking { .. } => {}
            ContentPart::ThoughtSignature {
                signature,
                tool_call_id: None,
            } => {
                if let Some(last) = parts.last_mut()
                    && last.get("text").is_some()
                    && last.get("thoughtSignature").is_none()
                {
                    last["thoughtSignature"] = serde_json::json!(signature);
                } else {
                    parts.push(serde_json::json!({
                        "thought": true,
                        "text": "",
                        "thoughtSignature": signature,
                    }));
                }
            }
            ContentPart::ThoughtSignature {
                tool_call_id: Some(_),
                ..
            } => {}
        }
    }
    if parts.is_empty() {
        parts.push(serde_json::json!({ "text": "" }));
    }
    Some(serde_json::json!({ "role": role, "parts": parts }))
}

/// Streaming state: synthesized function-call ids (Gemini parts may
/// carry no `id`), and whether `Done` already fired.
#[derive(Debug, Default)]
struct GeminiState {
    next_call_id: u64,
    done_sent: bool,
}

/// Map one SSE chunk payload into provider events.
fn parse_chunk(payload: &serde_json::Value, state: &mut GeminiState) -> Vec<Result<ProviderEvent>> {
    if let Some(err) = payload.get("error") {
        let status = err
            .get("code")
            .and_then(|c| c.as_u64())
            .map(|n| u16::try_from(n).unwrap_or(u16::MAX));
        let message = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("stream error");
        return vec![Err(PrimeCortexError::ProviderDetailed {
            status,
            message: format!("gemini stream error: {message}"),
        })];
    }
    let mut events = Vec::new();
    let candidate = payload
        .get("candidates")
        .and_then(|c| c.as_array())
        .and_then(|cs| cs.first());
    if let Some(parts) = candidate
        .and_then(|c| c.get("content"))
        .and_then(|ct| ct.get("parts"))
        .and_then(|p| p.as_array())
    {
        for part in parts {
            let part_sig = part
                .get("thoughtSignature")
                .or_else(|| part.get("thought_signature"))
                .and_then(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if let Some(call) = part.get("functionCall") {
                let id = match call.get("id").and_then(|i| i.as_str()) {
                    Some(id) if !id.is_empty() => id.to_owned(),
                    _ => {
                        state.next_call_id += 1;
                        format!("gemini-call-{}", state.next_call_id)
                    }
                };
                let name = call
                    .get("name")
                    .and_then(|n| n.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let arguments = match call.get("args") {
                    Some(v) if !v.is_null() => v.clone(),
                    _ => serde_json::json!({}),
                };
                if !name.is_empty() {
                    events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                        id: id.clone(),
                        name,
                        arguments,
                    })));
                    if let Some(signature) = part_sig {
                        events.push(Ok(ProviderEvent::ThoughtSignature {
                            signature,
                            tool_call_id: Some(id),
                        }));
                    }
                }
                continue;
            }
            if let Some(text) = part.get("text").and_then(|t| t.as_str())
                && !text.is_empty()
            {
                if part.get("thought").and_then(|t| t.as_bool()) == Some(true) {
                    events.push(Ok(ProviderEvent::ThinkingDelta(text.to_owned())));
                } else {
                    events.push(Ok(ProviderEvent::TextDelta(text.to_owned())));
                }
            }
            if let Some(signature) = part_sig {
                events.push(Ok(ProviderEvent::ThoughtSignature {
                    signature,
                    tool_call_id: None,
                }));
            }
        }
    }
    if !state.done_sent
        && let Some(finish) = candidate
            .and_then(|c| c.get("finishReason"))
            .and_then(|f| f.as_str())
    {
        state.done_sent = true;
        let usage = payload.get("usageMetadata");
        let cached = usage_u32(usage, "cachedContentTokenCount");
        if let Some(cached) = cached {
            events.push(Ok(ProviderEvent::CacheUsage {
                cache_read_input_tokens: Some(cached),
                cache_creation_input_tokens: None,
            }));
        }
        // thoughtsTokenCount is already counted inside completion
        // below (D10) — reported beside Done, never added again.
        if let Some(thoughts) = usage_u32(usage, "thoughtsTokenCount") {
            events.push(Ok(ProviderEvent::ReasoningUsage {
                reasoning_tokens: Some(thoughts),
            }));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: canonical_finish_reason(finish),
            // PROV-10: promptTokenCount INCLUDES the cached subset
            // (also emitted as CacheUsage above). Normalize to the
            // uncached subset — the one contract every wire uses —
            // so cache_rate/pricing never double-count cached tokens.
            prompt_tokens: usage_u32(usage, "promptTokenCount")
                .map(|p| p.saturating_sub(cached.unwrap_or(0))),
            // D10: thought tokens are output tokens too; ignoring
            // thoughtsTokenCount undercounts completion usage.
            completion_tokens: match (
                usage_u32(usage, "candidatesTokenCount"),
                usage_u32(usage, "thoughtsTokenCount"),
            ) {
                (Some(c), Some(t)) => Some(c.saturating_add(t)),
                (Some(c), None) => Some(c),
                (None, Some(t)) => Some(t),
                (None, None) => None,
            },
        }));
    }
    events
}

fn usage_u32(usage: Option<&serde_json::Value>, key: &str) -> Option<u32> {
    usage
        .and_then(|u| u.get(key))
        .and_then(|v| v.as_u64())
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

fn events_stream(
    frames: impl Stream<Item = std::result::Result<SseFrame, String>> + Send + 'static,
) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> {
    Box::pin(stream::unfold(
        (
            Box::pin(frames),
            GeminiState::default(),
            Vec::<Result<ProviderEvent>>::new(),
        ),
        |(mut inner, mut state, mut pending)| async move {
            loop {
                if !pending.is_empty() {
                    let ev = pending.remove(0);
                    return Some((ev, (inner, state, pending)));
                }
                match inner.next().await {
                    Some(Ok(frame)) => {
                        if !frame.data.trim().is_empty()
                            && frame.data.trim() != "[DONE]"
                            && let Ok(value) =
                                serde_json::from_str::<serde_json::Value>(&frame.data)
                        {
                            pending.extend(parse_chunk(&value, &mut state));
                        }
                    }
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
impl Provider for GeminiProvider {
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
        if self.cfg.api_key.is_empty() {
            return Err(PrimeCortexError::Provider(
                "gemini api key missing: set GEMINI_API_KEY or PRIMECORTEX_GEMINI_API_KEY"
                    .to_owned(),
            ));
        }
        let url = self.cfg.endpoint_url();
        let body = self.build_body(&req)?;
        let resp = retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let body = body.clone();
            let url = url.clone();
            async move { self.post_once(&url, &body).await }
        })
        .await?;
        Ok(events_stream(sse_frames(with_idle_timeout(
            resp.bytes_stream(),
            self.cfg.retry.idle_timeout,
        ))))
    }

    /// Live discovery of all models available to the configured Gemini API key (`GET /models`).
    async fn list_models(&self) -> Result<Vec<crate::ModelInfo>> {
        if self.cfg.api_key.is_empty() {
            return Err(PrimeCortexError::Provider(
                "gemini api key missing for live discovery".to_owned(),
            ));
        }
        let client = self.client.clone_client()?;
        let base = self.cfg.base_url.trim_end_matches('/').to_owned();
        let mut out = Vec::new();
        // D19: follow nextPageToken pagination (bounded so a
        // looping server cannot spin discovery forever).
        let mut page_token: Option<String> = None;
        for _page in 0..20 {
            let url = match &page_token {
                Some(token) => format!(
                    "{base}/models?pageSize=200&pageToken={}",
                    percent_encode_path_segment(token)
                ),
                None => format!("{base}/models?pageSize=200"),
            };
            let resp = client
                .get(&url)
                .header("x-goog-api-key", &self.cfg.api_key)
                .send()
                .await
                .map_err(|e| PrimeCortexError::Provider(format!("gemini list_models: {e}")))?;
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                return Err(PrimeCortexError::Provider(format!(
                    "gemini list_models HTTP {status}"
                )));
            }
            let body: serde_json::Value = crate::http_client::read_json_capped(resp)
                .await
                .map_err(|e| PrimeCortexError::Provider(format!("gemini list_models json: {e}")))?;
            for item in body
                .get("models")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let raw = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let id = raw.strip_prefix("models/").unwrap_or(raw).trim().to_owned();
                if id.is_empty() {
                    continue;
                }
                out.push(crate::ModelInfo {
                    id,
                    owned_by: Some("google".to_owned()),
                });
            }
            page_token = body
                .get("nextPageToken")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if page_token.is_none() {
                break;
            }
        }
        Ok(out)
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

    fn test_provider(base_url: String) -> GeminiProvider {
        let retry_cfg = RetryConfig {
            max_attempts: 3,
            base_delay: StdDuration::from_millis(1),
            request_timeout: Some(StdDuration::from_secs(5)),
            ..RetryConfig::default()
        };
        GeminiProvider::with_seams(
            GeminiConfig {
                base_url,
                api_key: "test-key".to_owned(),
                model: "gemini-test-model".to_owned(),
                slug: "gemini-test".to_owned(),
                retry: retry_cfg,
            },
            Arc::new(NoopSleeper),
            Arc::new(FixedJitter(0.5)),
        )
    }

    fn sample_req() -> CompletionRequest {
        CompletionRequest {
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
            max_tokens: Some(42),
            response_format: None,
        }
    }

    #[test]
    fn helium_gets_a_thinking_level_not_a_budget() {
        let config = |model: &str, effort: &str| {
            gemini_thinking_config(model, effort)
                .expect("effort")
                .expect("config")
        };
        for model in ["gemini-helium", "google/gemini-helium"] {
            assert_eq!(
                config(model, "high"),
                serde_json::json!({ "thinkingLevel": "high", "includeThoughts": true })
            );
        }
        assert_eq!(config("gemini-helium", "max")["thinkingLevel"], "xhigh");
        assert!(config("gemini-2.5-pro", "high")["thinkingBudget"].is_number());
        assert!(!is_gemini_3_or_newer("gemini-pro"));
    }

    #[test]
    fn api_key_fallback_order() {
        assert_eq!(
            api_key_from(Some("primary".into()), Some("fallback".into())),
            "primary"
        );
        assert_eq!(api_key_from(None, Some("fallback".into())), "fallback");
        assert_eq!(api_key_from(None, None), "");
    }

    #[test]
    fn endpoint_url_is_stream_generate_content_sse() {
        let cfg = GeminiConfig {
            model: "gemini-2.0-flash".into(),
            ..GeminiConfig::default()
        };
        assert_eq!(
            cfg.endpoint_url(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.0-flash:streamGenerateContent?alt=sse"
        );
    }

    #[test]
    fn build_body_uses_gemini_shape() {
        let p = test_provider("http://127.0.0.1:9/v1beta".into());
        let body = p.build_body(&sample_req()).expect("body");
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            serde_json::json!("SYS")
        );
        assert_eq!(body["contents"][0]["role"], serde_json::json!("user"));
        assert_eq!(body["contents"][1]["role"], serde_json::json!("model"));
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            serde_json::json!("fs.read")
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["args"]["path"],
            serde_json::json!("a.txt")
        );
        assert_eq!(body["contents"][2]["role"], serde_json::json!("user"));
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            serde_json::json!("fs.read")
        );
        // Non-object tool result is wrapped into a Struct.
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["value"],
            serde_json::json!("contents")
        );
        assert_eq!(
            body["tools"][0]["functionDeclarations"][0]["name"],
            serde_json::json!("fs.read")
        );
        assert_eq!(
            body["generationConfig"]["maxOutputTokens"],
            serde_json::json!(42)
        );
    }

    #[test]
    fn parses_text_thought_tool_and_done_chunks() {
        let mut st = GeminiState::default();
        let mut out = Vec::new();
        for src in [
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"plan "}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"hel"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"fs.read","args":{"path":"a.txt"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7}}"#,
        ] {
            let v: serde_json::Value = serde_json::from_str(src).expect("json");
            out.extend(parse_chunk(&v, &mut st));
        }
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::ThinkingDelta(t)) if t == "plan "))
        );
        assert!(
            out.iter()
                .any(|e| matches!(e, Ok(ProviderEvent::TextDelta(t)) if t == "hel"))
        );
        let tool = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::ToolCall(c)) => Some(c.clone()),
            _ => None,
        });
        let tool = tool.expect("tool call");
        assert_eq!(tool.id, "gemini-call-1");
        assert_eq!(tool.name, "fs.read");
        assert_eq!(tool.arguments["path"], serde_json::json!("a.txt"));
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done { finish_reason, prompt_tokens: Some(11), completion_tokens: Some(7) })
            if finish_reason == "stop"
        )));
    }

    #[test]
    fn function_call_without_args_is_empty_object_not_null() {
        let mut st = GeminiState::default();
        let v: serde_json::Value = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"fs.list"}}]},"finishReason":"STOP"}]}"#,
        )
        .expect("json");
        let out = parse_chunk(&v, &mut st);
        let tool = out.iter().find_map(|e| match e {
            Ok(ProviderEvent::ToolCall(c)) => Some(c.clone()),
            _ => None,
        });
        let tool = tool.expect("tool call");
        assert_eq!(tool.arguments, serde_json::json!({}));
        assert!(out.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done { finish_reason, .. }) if finish_reason == "stop"
        )));
    }

    #[test]
    fn error_chunk_surfaces_as_provider_error() {
        let mut st = GeminiState::default();
        let v: serde_json::Value = serde_json::from_str(
            r#"{"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}"#,
        )
        .expect("json");
        let evts = parse_chunk(&v, &mut st);
        assert_eq!(evts.len(), 1);
        assert!(matches!(
            &evts[0],
            Err(PrimeCortexError::ProviderDetailed { status: Some(429), message }) if message.contains("quota")
        ));
    }

    /// Loopback fixture: captures the request line + headers, answers
    /// with a synthetic Gemini SSE body. 127.0.0.1 only, no live call.
    async fn serve_gemini_fixture(captured: Arc<Mutex<Vec<String>>>) -> String {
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
                    let mut buf = vec![0u8; 16384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    captured.lock().expect("lock").push(text);
                    let body = concat!(
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]}}]}\n\n",
                        "data: {\"candidates\":[{\"content\":{\"parts\":[]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2}}\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/v1beta")
    }

    #[tokio::test]
    async fn streams_loopback_fixture_with_api_key_header() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let base = serve_gemini_fixture(Arc::clone(&captured)).await;
        let p = test_provider(base);
        let mut s = p.stream(sample_req()).await.expect("stream");
        let mut events = Vec::new();
        while let Some(ev) = s.next().await {
            events.push(ev.expect("event"));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "hi"))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            ProviderEvent::Done { finish_reason, prompt_tokens: Some(3), completion_tokens: Some(2) }
            if finish_reason == "stop"
        )));
        let seen = captured.lock().expect("lock");
        assert_eq!(seen.len(), 1);
        let head = seen[0].to_lowercase();
        assert!(
            head.contains("gemini-test-model:streamgeneratecontent?alt=sse"),
            "request line must carry the SSE endpoint: {}",
            primecortex_types::text::truncate_bytes(&seen[0], 200)
        );
        assert!(
            head.contains("x-goog-api-key: test-key"),
            "auth header sent"
        );
        assert!(seen[0].contains("\"systemInstruction\""), "system on wire");
    }

    #[tokio::test]
    async fn missing_key_fails_loudly_without_network() {
        let cfg = GeminiConfig {
            api_key: String::new(),
            ..GeminiConfig::default()
        };
        let p = GeminiProvider::new(cfg);
        let err = match p.stream(sample_req()).await {
            Ok(_) => panic!("missing key must fail"),
            Err(e) => e,
        };
        assert!(
            matches!(&err, PrimeCortexError::Provider(m) if m.contains("GEMINI_API_KEY")),
            "got {err:?}"
        );
    }

    #[test]
    fn thoughts_tokens_count_toward_completion() {
        // D10 regression: candidatesTokenCount 10 + thoughts 5 = 15.
        let mut state = GeminiState::default();
        let payload: serde_json::Value = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":10,"thoughtsTokenCount":5}}"#,
        )
        .expect("json");
        let evts = parse_chunk(&payload, &mut state);
        assert!(evts.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::Done {
                completion_tokens: Some(15),
                prompt_tokens: Some(7),
                ..
            })
        )));
        assert!(evts.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::ReasoningUsage {
                reasoning_tokens: Some(5)
            })
        )));
    }

    #[test]
    fn cached_subset_is_subtracted_from_prompt_tokens() {
        // PROV-10 regression: promptTokenCount includes the cached
        // subset; Done.prompt_tokens is the uncached subset.
        let mut state = GeminiState::default();
        let payload: serde_json::Value = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10000,"candidatesTokenCount":10,"cachedContentTokenCount":8000}}"#,
        )
        .expect("json");
        let evts = parse_chunk(&payload, &mut state);
        assert!(evts.iter().any(|e| matches!(
            e,
            Ok(ProviderEvent::CacheUsage {
                cache_read_input_tokens: Some(8000),
                ..
            })
        )));
        assert!(
            evts.iter().any(|e| matches!(
                e,
                Ok(ProviderEvent::Done {
                    prompt_tokens: Some(2000),
                    completion_tokens: Some(10),
                    ..
                })
            )),
            "prompt must exclude cached subset: {evts:?}"
        );
    }

    #[test]
    fn unknown_effort_errors_and_debug_redacts_key() {
        assert!(gemini_thinking_config("gemini-2.5-pro", "ludicrous").is_err());
        assert!(gemini_thinking_config("gemini-4-flash", "ludicrous").is_err());
        let secret = "gemini-secret-key-4242";
        let cfg = GeminiConfig {
            api_key: secret.to_owned(),
            ..GeminiConfig::default()
        };
        assert!(!format!("{cfg:?}").contains(secret));
    }
}
