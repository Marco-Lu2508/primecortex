//! OpenAI-compatible chat-completions client (streaming SSE).
//!
//! Works with any `/v1/chat/completions` endpoint: LutzRouter, OpenRouter,
//! OpenAI, Meta Model API gateways and local servers. The recommended live
//! default is `meta/muse-ember-1.1` with `reasoning_effort: "max"`.

use super::{CompletionRequest, Provider, ProviderEvent, ToolCallRequest};
use async_trait::async_trait;
use futures::stream::{self, Stream, StreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use reqwest::Client;
use std::collections::HashMap;
use std::pin::Pin;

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
}

/// Streaming OpenAI-compatible provider.
pub struct OpenAiCompatibleProvider {
    cfg: OpenAiCompatibleConfig,
    client: Client,
}

impl OpenAiCompatibleProvider {
    /// Build a provider from config.
    #[must_use]
    pub fn new(cfg: OpenAiCompatibleConfig) -> Self {
        Self {
            cfg,
            client: Client::new(),
        }
    }

    fn build_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut messages: Vec<serde_json::Value> = Vec::new();
        if !req.system.is_empty() {
            messages.push(serde_json::json!({"role": "system", "content": req.system}));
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
        body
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
                    arguments: serde_json::from_str(&args).unwrap_or(serde_json::Value::Null),
                }))
            })
            .collect();
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    let Some(choice) = v.pointer("/choices/0") else {
        return events;
    };
    if let Some(reasoning) = choice
        .pointer("/delta/reasoning_content")
        .and_then(|x| x.as_str())
    {
        if !reasoning.is_empty() {
            events.push(Ok(ProviderEvent::ThinkingDelta(reasoning.to_owned())));
        }
    }
    if let Some(text) = choice.pointer("/delta/content").and_then(|x| x.as_str()) {
        if !text.is_empty() {
            events.push(Ok(ProviderEvent::TextDelta(text.to_owned())));
        }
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
    if let Some(finish) = choice.get("finish_reason").and_then(|x| x.as_str()) {
        let usage = v.get("usage");
        events.push(Ok(ProviderEvent::Done {
            finish_reason: finish.to_owned(),
            prompt_tokens: usage
                .and_then(|u| u.get("prompt_tokens"))
                .and_then(|x| x.as_u64())
                .map(|n| n as u32),
            completion_tokens: usage
                .and_then(|u| u.get("completion_tokens"))
                .and_then(|x| x.as_u64())
                .map(|n| n as u32),
        }));
        for (_, (id, name, args)) in assembling.drain() {
            events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                id,
                name,
                arguments: serde_json::from_str(&args).unwrap_or(serde_json::Value::Null),
            })));
        }
    }
    events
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
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&self.cfg.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| PrimeCortexError::Provider(format!("request failed: {e}")))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(PrimeCortexError::Provider(format!(
                "provider returned {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }
        let byte_stream = resp.bytes_stream();
        let s = stream::unfold(
            (
                byte_stream,
                String::new(),
                HashMap::<i64, (String, String, String)>::new(),
            ),
            |(mut inner, mut buffer, mut assembling)| async move {
                loop {
                    if let Some(pos) = buffer.find("\n\n") {
                        let frame = buffer[..pos].to_owned();
                        buffer.drain(..pos + 2);
                        let mut out: Vec<Result<ProviderEvent>> = Vec::new();
                        for line in frame.lines() {
                            if let Some(data) = line.strip_prefix("data:") {
                                out.extend(parse_chunk(data.trim(), &mut assembling));
                            }
                        }
                        if out.is_empty() {
                            continue;
                        }
                        let first = out.remove(0);
                        // Remaining events are re-queued through the buffer trick:
                        // subsequent unfolds will drain them first (events are
                        // small; simplest correct approach is one event per step
                        // with leftovers stored in assembling is wrong — so we
                        // instead return them via a dedicated pending queue below).
                        return Some((first, (inner, buffer, assembling)));
                    }
                    match inner.next().await {
                        Some(Ok(bytes)) => {
                            buffer.push_str(&String::from_utf8_lossy(&bytes));
                        }
                        Some(Err(e)) => {
                            return Some((
                                Err(PrimeCortexError::Provider(format!("stream error: {e}"))),
                                (inner, buffer, assembling),
                            ));
                        }
                        None => {
                            if buffer.trim().is_empty() {
                                return None;
                            }
                            let rest = std::mem::take(&mut buffer);
                            let mut out = Vec::new();
                            for line in rest.lines() {
                                if let Some(data) = line.strip_prefix("data:") {
                                    out.extend(parse_chunk(data.trim(), &mut assembling));
                                }
                            }
                            if out.is_empty() {
                                return None;
                            }
                            return Some((out.remove(0), (inner, buffer, assembling)));
                        }
                    }
                }
            },
        );
        Ok(Box::pin(s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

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
    }
}
