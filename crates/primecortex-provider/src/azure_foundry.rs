//! Native Pure-Rust Azure AI Foundry provider.
//!
//! Supports:
//! - Both `api-key` header authentication AND Microsoft Entra ID `Authorization: Bearer` tokens.
//! - Clean deployment mapping (`endpoint` + `deployment` + `api_version`).
//! - Both Azure OpenAI wires:
//!   - `AzureFoundryWire::ChatCompletions` (`/openai/deployments/{deployment}/chat/completions?api-version=...`)
//!   - `AzureFoundryWire::Responses` (`/openai/v1/responses` or `/openai/deployments/{deployment}/responses?api-version=...`)

use crate::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper, retry};
use crate::sse::{SseFrame, sse_frames};
use crate::{CompletionRequest, Provider, ProviderEvent};
use async_trait::async_trait;
use futures::stream::Stream;
use futures::{StreamExt, TryStreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;

/// Default Azure OpenAI API version used when none is specified.
pub const DEFAULT_AZURE_API_VERSION: &str = "2025-03-01-preview";

/// Authentication method for Azure AI Foundry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AzureAuth {
    /// Static Azure Foundry / OpenAI key sent via `api-key: <key>`.
    ApiKey(String),
    /// Microsoft Entra ID OAuth2 token sent via `Authorization: Bearer <token>`.
    EntraBearer(String),
}

/// Wire format spoken by the Azure AI Foundry deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AzureFoundryWire {
    /// Classic Azure OpenAI Chat Completions wire.
    #[default]
    ChatCompletions,
    /// Azure OpenAI Responses API wire (supports native `input_image` and `input_file` PDFs).
    Responses,
}

/// Configuration for [`AzureFoundryProvider`].
#[derive(Debug, Clone)]
pub struct AzureFoundryConfig {
    /// Base resource endpoint (e.g. `https://my-resource.services.ai.azure.com` or `https://my-res.openai.azure.com`).
    pub endpoint: String,
    /// Azure deployment name (also used as `model` on the Responses wire).
    pub deployment: String,
    /// Azure API version query parameter (default [`DEFAULT_AZURE_API_VERSION`]).
    pub api_version: String,
    /// Authentication mode (`api-key` or Entra Bearer).
    pub auth: AzureAuth,
    /// Wire protocol (Chat Completions or Responses).
    pub wire: AzureFoundryWire,
    /// Retry / timeout settings.
    pub retry: RetryConfig,
}

impl AzureFoundryConfig {
    /// Compute the exact request URL for this deployment + wire.
    #[must_use]
    pub fn request_url(&self) -> String {
        let base = self.endpoint.trim().trim_end_matches('/');
        let dep = self.deployment.trim();
        let ver = if self.api_version.trim().is_empty() {
            DEFAULT_AZURE_API_VERSION
        } else {
            self.api_version.trim()
        };
        match self.wire {
            AzureFoundryWire::ChatCompletions => {
                format!("{base}/openai/deployments/{dep}/chat/completions?api-version={ver}")
            }
            AzureFoundryWire::Responses => {
                if base.ends_with("/openai/v1") {
                    format!("{base}/responses")
                } else {
                    format!("{base}/openai/v1/responses?api-version={ver}")
                }
            }
        }
    }
}

/// Native Azure AI Foundry streaming provider.
pub struct AzureFoundryProvider {
    cfg: AzureFoundryConfig,
    client: Client,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn JitterSource>,
}

impl AzureFoundryProvider {
    #[must_use]
    pub fn new(cfg: AzureFoundryConfig) -> Self {
        Self::with_seams(cfg, Arc::new(TokioSleeper), Arc::new(ClockJitter))
    }

    #[must_use]
    pub fn with_seams(
        cfg: AzureFoundryConfig,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn JitterSource>,
    ) -> Self {
        let mut b = Client::builder();
        if let Some(t) = cfg.retry.request_timeout {
            b = b.timeout(t);
        }
        Self {
            cfg,
            client: b.build().unwrap_or_else(|_| Client::new()),
            sleeper,
            jitter,
        }
    }

    #[must_use]
    pub fn build_body(&self, req: &CompletionRequest) -> serde_json::Value {
        match self.cfg.wire {
            AzureFoundryWire::ChatCompletions => self.build_chat_body(req),
            AzureFoundryWire::Responses => self.build_responses_body(req),
        }
    }

    fn build_chat_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut messages = Vec::new();
        if !req.system.is_empty() {
            messages.push(serde_json::json!({ "role": "system", "content": req.system }));
        }
        for m in &req.messages {
            if let Some(w) = msg_to_chat(m) {
                messages.push(w);
            }
        }
        let mut body = serde_json::json!({
            "model": self.cfg.deployment,
            "messages": messages,
            "stream": true,
        });
        if !req.tools.is_empty() {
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
            body["tools"] = serde_json::json!(tools);
        }
        if !req.reasoning_effort.is_empty() && req.reasoning_effort != "none" {
            body["reasoning_effort"] = serde_json::json!(req.reasoning_effort);
        }
        if let Some(max) = req.max_tokens {
            body["max_completion_tokens"] = serde_json::json!(max);
        }
        body
    }

    fn build_responses_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut input = Vec::new();
        for m in &req.messages {
            if let Some(w) = msg_to_responses_input(m) {
                input.push(w);
            }
        }
        let mut body = serde_json::json!({
            "model": self.cfg.deployment,
            "input": input,
            "stream": true,
        });
        if !req.system.is_empty() {
            body["instructions"] = serde_json::json!(req.system);
        }
        if !req.tools.is_empty() {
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
            body["tools"] = serde_json::json!(tools);
        }
        if !req.reasoning_effort.is_empty() && req.reasoning_effort != "none" {
            body["reasoning"] = serde_json::json!({ "effort": req.reasoning_effort });
        }
        if let Some(max) = req.max_tokens {
            body["max_output_tokens"] = serde_json::json!(max);
        }
        body
    }
}

#[async_trait]
impl Provider for AzureFoundryProvider {
    fn slug(&self) -> &str {
        "azure-foundry"
    }

    fn default_model(&self) -> &str {
        &self.cfg.deployment
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = self.cfg.request_url();
        let body = self.build_body(&req);
        let client = self.client.clone();
        let auth = self.cfg.auth.clone();
        let wire = self.cfg.wire;

        let resp = retry(&self.cfg.retry, &self.sleeper, &self.jitter, |_| {
            let client = client.clone();
            let url = url.clone();
            let body = body.clone();
            let auth = auth.clone();
            async move {
                let mut rb = client
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .json(&body);
                rb = match auth {
                    AzureAuth::ApiKey(k) => rb.header("api-key", k),
                    AzureAuth::EntraBearer(tok) => rb.bearer_auth(tok),
                };
                let r = rb
                    .send()
                    .await
                    .map_err(|e| PrimeCortexError::Provider(format!("Azure Foundry: {e}")))?;
                let status = r.status();
                if !status.is_success() {
                    let snippet = r.text().await.unwrap_or_default();
                    return Err(PrimeCortexError::ProviderDetailed {
                        status: Some(status.as_u16()),
                        message: format!(
                            "azure-foundry HTTP {}: {}",
                            status.as_u16(),
                            snippet.chars().take(400).collect::<String>()
                        ),
                    });
                }
                Ok(r)
            }
        })
        .await?;

        let bytes = resp
            .bytes_stream()
            .map_err(|e| format!("Azure stream: {e}"));
        let frames = sse_frames(bytes);
        let stream = futures::stream::unfold(
            (frames, wire, VecDeque::<ProviderEvent>::new(), false),
            |(mut frames, wire, mut buf, done)| async move {
                loop {
                    if let Some(ev) = buf.pop_front() {
                        return Some((Ok(ev), (frames, wire, buf, done)));
                    }
                    if done {
                        return None;
                    }
                    match frames.next().await {
                        Some(Ok(frame)) => parse_azure_frame(wire, &frame, &mut buf),
                        Some(Err(e)) => {
                            return Some((
                                Err(PrimeCortexError::Provider(e)),
                                (frames, wire, buf, true),
                            ));
                        }
                        None => {
                            return Some((
                                Ok(ProviderEvent::Done {
                                    finish_reason: "stop".to_owned(),
                                    prompt_tokens: None,
                                    completion_tokens: None,
                                }),
                                (frames, wire, buf, true),
                            ));
                        }
                    }
                }
            },
        );
        Ok(Box::pin(stream))
    }
}

fn parse_azure_frame(wire: AzureFoundryWire, frame: &SseFrame, out: &mut VecDeque<ProviderEvent>) {
    let data = frame.data.trim();
    if data.is_empty() || data == "[DONE]" {
        return;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
        return;
    };
    match wire {
        AzureFoundryWire::ChatCompletions => {
            if let Some(txt) = v
                .pointer("/choices/0/delta/content")
                .and_then(|x| x.as_str())
                && !txt.is_empty()
            {
                out.push_back(ProviderEvent::TextDelta(txt.to_owned()));
            }
        }
        AzureFoundryWire::Responses => {
            if v.get("type").and_then(|x| x.as_str()) == Some("response.output_text.delta")
                && let Some(delta) = v.get("delta").and_then(|x| x.as_str())
            {
                out.push_back(ProviderEvent::TextDelta(delta.to_owned()));
            }
        }
    }
}

fn msg_to_chat(m: &Message) -> Option<serde_json::Value> {
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let has_media = m
        .content
        .iter()
        .any(|p| matches!(p, ContentPart::Media { .. }));
    if !has_media {
        let t = m.plain_text();
        return (!t.is_empty()).then(|| serde_json::json!({ "role": role, "content": t }));
    }
    let mut parts = Vec::new();
    for p in &m.content {
        match p {
            ContentPart::Text { text } if !text.is_empty() => {
                parts.push(serde_json::json!({ "type": "text", "text": text }));
            }
            ContentPart::Media {
                mime_type,
                data_base64,
                ..
            } if mime_type.starts_with("image/") => {
                parts.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{mime_type};base64,{data_base64}") }
                }));
            }
            _ => {}
        }
    }
    (!parts.is_empty()).then(|| serde_json::json!({ "role": role, "content": parts }))
}

fn msg_to_responses_input(m: &Message) -> Option<serde_json::Value> {
    let role = match m.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
        Role::System => return None,
    };
    let mut parts = Vec::new();
    for p in &m.content {
        match p {
            ContentPart::Text { text } if !text.is_empty() => {
                let kind = if role == "assistant" {
                    "output_text"
                } else {
                    "input_text"
                };
                parts.push(serde_json::json!({ "type": kind, "text": text }));
            }
            ContentPart::Media {
                mime_type,
                data_base64,
                filename,
            } => {
                if mime_type.starts_with("image/") {
                    parts.push(serde_json::json!({
                        "type": "input_image",
                        "image_url": format!("data:{mime_type};base64,{data_base64}"),
                    }));
                } else if mime_type == "application/pdf" {
                    parts.push(serde_json::json!({
                        "type": "input_file",
                        "filename": filename.as_deref().unwrap_or("document.pdf"),
                        "file_data": format!("data:application/pdf;base64,{data_base64}"),
                    }));
                }
            }
            _ => {}
        }
    }
    (!parts.is_empty()).then(|| serde_json::json!({ "role": role, "content": parts }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn azure_foundry_supports_api_key_entra_bearer_and_both_wires() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for i in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let low = req.to_ascii_lowercase();
                let body = if i == 0 {
                    assert!(req.contains("/openai/deployments/gpt-4o-prod/chat/completions?api-version=2025-03-01-preview"));
                    assert!(low.contains("api-key: az-key-123"));
                    "data: {\"choices\":[{\"delta\":{\"content\":\"azure-chat-ok\"}}]}\n\ndata: [DONE]\n\n"
                } else {
                    assert!(req.contains("/openai/v1/responses?api-version=2025-03-01-preview"));
                    assert!(low.contains("authorization: bearer entra-tok-999"));
                    assert!(req.contains("input_file"));
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"azure-resp-ok\"}\n\n"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let endpoint = format!("http://{addr}");
        let chat = AzureFoundryProvider::new(AzureFoundryConfig {
            endpoint: endpoint.clone(),
            deployment: "gpt-4o-prod".into(),
            api_version: DEFAULT_AZURE_API_VERSION.into(),
            auth: AzureAuth::ApiKey("az-key-123".into()),
            wire: AzureFoundryWire::ChatCompletions,
            retry: RetryConfig::default(),
        });
        let req_chat = CompletionRequest {
            system: "sys".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: String::new(),
            max_tokens: Some(64),
            response_format: None,
        };
        let mut s1 = chat.stream(req_chat).await.expect("chat stream");
        let mut out1 = String::new();
        while let Some(Ok(ev)) = s1.next().await {
            if let ProviderEvent::TextDelta(t) = ev {
                out1.push_str(&t);
            }
        }
        assert_eq!(out1, "azure-chat-ok");

        let resp_prov = AzureFoundryProvider::new(AzureFoundryConfig {
            endpoint,
            deployment: "o4-mini-prod".into(),
            api_version: DEFAULT_AZURE_API_VERSION.into(),
            auth: AzureAuth::EntraBearer("entra-tok-999".into()),
            wire: AzureFoundryWire::Responses,
            retry: RetryConfig::default(),
        });
        let req_pdf = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user_with_parts(vec![
                ContentPart::Text {
                    text: "Read PDF".into(),
                },
                ContentPart::Media {
                    mime_type: "application/pdf".into(),
                    data_base64: "JVBERi0xLjQ=".into(),
                    filename: Some("spec.pdf".into()),
                },
            ])],
            tools: vec![],
            reasoning_effort: "medium".into(),
            max_tokens: Some(128),
            response_format: None,
        };
        let mut s2 = resp_prov.stream(req_pdf).await.expect("responses stream");
        let mut out2 = String::new();
        while let Some(Ok(ev)) = s2.next().await {
            if let ProviderEvent::TextDelta(t) = ev {
                out2.push_str(&t);
            }
        }
        assert_eq!(out2, "azure-resp-ok");

        server.await.unwrap();
    }
}
