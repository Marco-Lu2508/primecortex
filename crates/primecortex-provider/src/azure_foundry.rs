//! Native Pure-Rust Azure AI Foundry provider — full multi-model support.
//!
//! Supports ALL model families hosted on Azure AI Foundry:
//! - **OpenAI Chat Completions** (`gpt-4o`, `gpt-4.1`, `gpt-4.5`) via
//!   `/openai/deployments/{deployment}/chat/completions?api-version=...`
//! - **OpenAI Responses API** (`o1`, `o3`, `o4-mini`, `gpt-5`, `codex`) via
//!   `/openai/v1/responses` (native `input_image`, `input_file` PDFs, reasoning summary, tools)
//! - **Anthropic Claude on Azure AI Foundry** (`claude-*`) via
//!   `/anthropic/v1/messages` (`x-api-key` or Entra Bearer, extended thinking, PDFs, images, tools)
//! - **Azure AI Model Inference / MaaS** (`DeepSeek-*`, `Llama-*`, `Mistral-*`, `Grok-*`, `Phi-*`,
//!   `Cohere-*`, `Qwen-*`) via `/models/chat/completions?api-version=2024-05-01-preview`

use crate::effort::{
    anthropic_effort, anthropic_thinking, anthropic_uses_adaptive_thinking, openai_effort,
    parse_effort, responses_effort_for,
};
use crate::http_client::{ClientSlot, with_idle_timeout};
use crate::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper};
use crate::sse::{SseFrame, sse_frames};
use crate::wire_error::{ProviderHttpError, retry_http, status_error_internal};
use crate::{CompletionRequest, Provider, ProviderEvent, ToolCallRequest};
use async_trait::async_trait;
use futures::stream::Stream;
use futures::{StreamExt, TryStreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;

/// Default Azure OpenAI API version used when none is specified.
pub const DEFAULT_AZURE_API_VERSION: &str = "2025-03-01-preview";

/// Default Azure AI Model Inference API version for serverless MaaS models.
pub const DEFAULT_AZURE_INFERENCE_API_VERSION: &str = "2024-05-01-preview";

const AZURE_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Authentication method for Azure AI Foundry.
#[derive(Clone, PartialEq, Eq)]
pub enum AzureAuth {
    /// Static Azure Foundry / OpenAI key (`api-key`, or `x-api-key` on Anthropic wire).
    ApiKey(String),
    /// Microsoft Entra ID OAuth2 token (`Authorization: Bearer <token>`).
    EntraBearer(String),
}

impl std::fmt::Debug for AzureAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiKey(key) => f
                .debug_tuple("ApiKey")
                .field(&crate::redacted_debug(key))
                .finish(),
            Self::EntraBearer(token) => f
                .debug_tuple("EntraBearer")
                .field(&crate::redacted_debug(token))
                .finish(),
        }
    }
}

impl AzureAuth {
    /// Auto-detect Entra JWT bearer tokens (`eyJ...` or `Bearer ...`) vs API keys.
    #[must_use]
    pub fn from_secret(raw: String) -> Self {
        let trimmed = raw.trim();
        if let Some(tok) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            return Self::EntraBearer(tok.trim().to_owned());
        }
        if trimmed.starts_with("eyJ") && trimmed.matches('.').count() == 2 {
            return Self::EntraBearer(trimmed.to_owned());
        }
        Self::ApiKey(trimmed.to_owned())
    }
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
    /// Anthropic Claude hosted on Azure AI Foundry (`/anthropic/v1/messages`).
    AnthropicMessages,
    /// Azure AI Model Inference API for MaaS partner models (`/models/chat/completions`).
    ModelInference,
}

impl AzureFoundryWire {
    /// Infer the optimal Azure AI Foundry wire for any model or deployment ID.
    ///
    /// Supports optional explicit prefixes (`responses:`, `chat:`, `anthropic:`, `maas:`)
    /// for arbitrary custom deployment names.
    #[must_use]
    pub fn infer_for_model(model: &str) -> Self {
        let lower = model.trim().to_ascii_lowercase();
        if let Some((prefix, _)) = lower.split_once(':') {
            match prefix {
                "responses" => return Self::Responses,
                "chat" | "chat_completions" => return Self::ChatCompletions,
                "anthropic" | "messages" => return Self::AnthropicMessages,
                "maas" | "inference" | "models" => return Self::ModelInference,
                _ => {}
            }
        }
        if lower.contains("claude") || lower.starts_with("anthropic/") {
            return Self::AnthropicMessages;
        }
        // All modern OpenAI reasoning & next-gen GPT-5+ generations (gpt-5*, gpt-6*, ..., o1..o9, codex*)
        // route to Azure OpenAI Responses API; legacy gpt-3.5 / gpt-4* stay on Chat Completions.
        let bare = lower.strip_prefix("openai/").unwrap_or(&lower);
        if is_nextgen_openai_model(bare) {
            return Self::Responses;
        }
        if lower.contains("kimi")
            || lower.contains("moonshot")
            || lower.contains("deepseek")
            || lower.contains("llama")
            || lower.starts_with("meta/")
            || lower.contains("mistral")
            || lower.contains("mixtral")
            || lower.contains("ministral")
            || lower.contains("codestral")
            || lower.contains("phi-")
            || lower.contains("cohere")
            || lower.contains("command-")
            || lower.contains("grok")
            || lower.contains("qwen")
            || lower.contains("glm-")
            || lower.contains("zhipu")
            || lower.contains("minimax")
            || lower.contains("jais")
            || lower.contains("maas")
        {
            return Self::ModelInference;
        }
        Self::ChatCompletions
    }
}

fn is_nextgen_openai_model(bare: &str) -> bool {
    if bare.contains("codex") {
        return true;
    }
    // o1, o2, ..., o9 reasoning series (e.g. o3, o4-mini, o5)
    if let Some(rest) = bare.strip_prefix('o')
        && rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
    {
        return true;
    }
    // gpt-5*, gpt-6*, gpt-7*, gpt-8*, gpt-9* (and multi-digit gpt-10+); gpt-3*/gpt-4* use ChatCompletions
    if let Some(rest) = bare.strip_prefix("gpt-") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(major) = digits.parse::<u32>()
            && major >= 5
        {
            return true;
        }
    }
    false
}

/// Configuration for [`AzureFoundryProvider`].
#[derive(Clone)]
pub struct AzureFoundryConfig {
    /// Base resource endpoint (e.g. `https://my-resource.services.ai.azure.com` or `https://my-res.openai.azure.com`).
    pub endpoint: String,
    /// Azure deployment name (also used as `model` on Responses / Anthropic / MaaS wires).
    pub deployment: String,
    /// Azure API version query parameter (empty = wire default).
    pub api_version: String,
    /// Authentication mode (`api-key` or Entra Bearer).
    pub auth: AzureAuth,
    /// Wire protocol.
    pub wire: AzureFoundryWire,
    /// Retry / timeout settings.
    pub retry: RetryConfig,
}

impl std::fmt::Debug for AzureFoundryConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AzureFoundryConfig")
            .field("endpoint", &self.endpoint)
            .field("deployment", &self.deployment)
            .field("api_version", &self.api_version)
            .field("auth", &self.auth)
            .field("wire", &self.wire)
            .field("retry", &self.retry)
            .finish()
    }
}

impl AzureFoundryConfig {
    /// Compute the exact request URL for this deployment + wire.
    #[must_use]
    pub fn request_url(&self) -> String {
        let base = self.endpoint.trim().trim_end_matches('/');
        let root = base
            .strip_suffix("/openai/v1")
            .or_else(|| base.strip_suffix("/models"))
            .or_else(|| base.strip_suffix("/anthropic/v1"))
            .unwrap_or(base)
            .trim_end_matches('/');
        let dep_raw = self.deployment.trim();
        let dep = dep_raw
            .split_once(':')
            .and_then(|(p, r)| {
                matches!(
                    p.to_ascii_lowercase().as_str(),
                    "responses"
                        | "chat"
                        | "chat_completions"
                        | "anthropic"
                        | "messages"
                        | "maas"
                        | "inference"
                        | "models"
                )
                .then_some(r.trim())
            })
            .unwrap_or(dep_raw);
        let ver = if self.api_version.trim().is_empty() {
            match self.wire {
                AzureFoundryWire::ModelInference => DEFAULT_AZURE_INFERENCE_API_VERSION,
                _ => DEFAULT_AZURE_API_VERSION,
            }
        } else {
            self.api_version.trim()
        };
        match self.wire {
            AzureFoundryWire::ChatCompletions => {
                format!("{root}/openai/deployments/{dep}/chat/completions?api-version={ver}")
            }
            AzureFoundryWire::Responses => {
                // Azure Foundry v1 Responses (`/openai/v1/responses`) rejects any `?api-version=...`
                // query parameter with HTTP 400 (`API version not supported`), whether base_url
                // ends in `/openai/v1` or is the resource root.
                if base.ends_with("/openai/v1") {
                    format!("{base}/responses")
                } else {
                    format!("{root}/openai/v1/responses")
                }
            }
            AzureFoundryWire::AnthropicMessages => format!("{root}/anthropic/v1/messages"),
            AzureFoundryWire::ModelInference => {
                format!("{root}/models/chat/completions?api-version={ver}")
            }
        }
    }
}

/// Native Azure AI Foundry streaming provider.
pub struct AzureFoundryProvider {
    cfg: AzureFoundryConfig,
    client: ClientSlot,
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
        let client = ClientSlot::from_retry_config(&cfg.retry);
        Self {
            cfg,
            client,
            sleeper,
            jitter,
        }
    }

    /// Endpoints (request URL + deployment) that rejected
    /// `reasoning.summary` with HTTP 400 once: remembered for the
    /// process lifetime so later turns skip the failed request.
    fn summary_rejected_keys() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
        static REJECTED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        REJECTED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
    }

    fn summary_key(&self) -> String {
        format!("{}#{}", self.cfg.request_url(), self.cfg.deployment)
    }

    fn summary_rejected(&self) -> bool {
        let set = Self::summary_rejected_keys()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set.contains(&self.summary_key())
    }

    fn remember_summary_rejection(&self) {
        let mut set = Self::summary_rejected_keys()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set.insert(self.summary_key());
    }

    pub fn build_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        match self.cfg.wire {
            AzureFoundryWire::ChatCompletions | AzureFoundryWire::ModelInference => {
                self.build_chat_body(req)
            }
            AzureFoundryWire::Responses => self.build_responses_body(req),
            AzureFoundryWire::AnthropicMessages => self.build_anthropic_body(req),
        }
    }

    fn build_chat_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        let mut messages = Vec::new();
        if !req.system.is_empty() {
            messages.push(serde_json::json!({ "role": "system", "content": req.system }));
        }
        for m in &req.messages {
            messages.extend(msg_to_chat(m));
        }
        let mut body = serde_json::json!({
            "model": self.cfg.deployment,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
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
        if let Some(level) = parse_effort(&req.reasoning_effort)? {
            body["reasoning_effort"] = serde_json::json!(openai_effort(level));
        }
        if let Some(max) = req.max_tokens {
            if self.cfg.wire == AzureFoundryWire::ModelInference {
                body["max_tokens"] = serde_json::json!(max);
            } else {
                body["max_completion_tokens"] = serde_json::json!(max);
            }
        }
        Ok(body)
    }

    fn build_responses_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        let mut input = Vec::new();
        for m in &req.messages {
            input.extend(msg_to_responses_input(m));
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
        if let Some(level) = parse_effort(&req.reasoning_effort)? {
            // Native `max` only where the Responses ladder has it
            // (GPT-5.6/6 generation per Azure docs); `summary:
            // "auto"` unlocks visible reasoning summaries. The
            // stream() retry drops `summary` once if this
            // endpoint rejects it and remembers that here.
            let effort = responses_effort_for(&self.cfg.deployment, level);
            let mut reasoning = serde_json::json!({ "effort": effort });
            if !self.summary_rejected() {
                reasoning["summary"] = serde_json::json!("auto");
            }
            body["reasoning"] = reasoning;
        }
        if let Some(max) = req.max_tokens {
            body["max_output_tokens"] = serde_json::json!(max);
        }
        Ok(body)
    }

    fn build_anthropic_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        let mut messages = Vec::new();
        for m in &req.messages {
            if let Some(w) = msg_to_anthropic(m) {
                messages.push(w);
            }
        }
        let short_model = self
            .cfg
            .deployment
            .trim()
            .strip_prefix("anthropic/")
            .unwrap_or(self.cfg.deployment.trim());
        // D1/D4: shared anthropic table, max raised/clamped.
        let effort = parse_effort(&req.reasoning_effort)?;
        let use_adaptive = anthropic_uses_adaptive_thinking(short_model);
        let thinking = if use_adaptive {
            None
        } else {
            effort.and_then(|level| anthropic_thinking(level, req.max_tokens, 8192))
        };
        let max_tokens =
            thinking.map_or_else(|| req.max_tokens.unwrap_or(8192), |(max, _budget)| max);
        let mut body = serde_json::json!({
            "model": short_model,
            "messages": messages,
            "max_tokens": max_tokens,
            "stream": true,
        });
        if !req.system.is_empty() {
            body["system"] = serde_json::json!(req.system);
        }
        if !req.tools.is_empty() {
            let tools: Vec<serde_json::Value> = req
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
        Ok(body)
    }

    /// One Azure HTTP attempt with wire-appropriate auth headers;
    /// non-2xx maps to [`ProviderHttpError`] (Retry-After kept, D6).
    async fn post_once(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> std::result::Result<reqwest::Response, ProviderHttpError> {
        let client = self
            .client
            .clone_client()
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        crate::check_env_outbound_policy("azure", url)
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        let wire = self.cfg.wire;
        let mut rb = client
            .post(url)
            .header("Content-Type", "application/json")
            .json(body);
        if wire == AzureFoundryWire::AnthropicMessages {
            rb = rb.header("anthropic-version", AZURE_ANTHROPIC_VERSION);
            rb = match &self.cfg.auth {
                AzureAuth::ApiKey(k) => rb.header("x-api-key", k).header("api-key", k),
                AzureAuth::EntraBearer(tok) => rb.bearer_auth(tok),
            };
        } else {
            rb = match &self.cfg.auth {
                AzureAuth::ApiKey(k) => rb.header("api-key", k),
                AzureAuth::EntraBearer(tok) => rb.bearer_auth(tok),
            };
        }
        let send = rb.send();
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
            message: format!("Azure Foundry: {e}"),
            retry_after: None,
        })?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(status_error_internal(resp, "azure-foundry").await)
        }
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

    async fn list_models(&self) -> Result<Vec<crate::ModelInfo>> {
        let base = self.cfg.endpoint.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(PrimeCortexError::Unsupported(
                "azure-foundry list_models requires an endpoint".into(),
            ));
        }
        // Normalize resource root even if endpoint was configured with `/openai/v1` or `/models`.
        let root = base
            .strip_suffix("/openai/v1")
            .or_else(|| base.strip_suffix("/openai"))
            .or_else(|| base.strip_suffix("/models"))
            .unwrap_or(base)
            .trim_end_matches('/');
        // Query official Azure Foundry / Azure OpenAI live deployment endpoints and
        // preserve exact case-sensitive deployment names (`id` / `name` before `model`).
        let urls = [
            // Later API versions dropped this list from the data plane.
            format!("{root}/openai/deployments?api-version=2023-03-15-preview"),
            format!("{root}/models?api-version=2024-05-01-preview"),
        ];
        let mut found: Vec<crate::ModelInfo> = Vec::new();
        // D19: surface per-endpoint failures instead of swallowing
        // them — if nothing lists, the caller sees WHY (status /
        // transport), not a bare Unsupported.
        let mut last_error: Option<String> = None;
        let client = self.client.clone_client()?;
        for url in &urls {
            let mut req = client.get(url);
            match &self.cfg.auth {
                AzureAuth::ApiKey(k) => req = req.header("api-key", k),
                AzureAuth::EntraBearer(t) => req = req.bearer_auth(t),
            }
            // PROV-6: time-bounded, size-capped fetch per endpoint.
            let page_timeout = self
                .cfg
                .retry
                .request_timeout
                .unwrap_or(std::time::Duration::from_secs(30));
            let attempt = async {
                let resp = req.send().await.map_err(|e| e.to_string())?;
                if !resp.status().is_success() {
                    let status = resp.status();
                    let bytes = crate::http_client::read_body_prefix(resp, 8 * 1024).await;
                    let snippet = String::from_utf8_lossy(&bytes).into_owned();
                    return Err(format!(
                        "{url} returned {status}: {}",
                        snippet.chars().take(200).collect::<String>()
                    ));
                }
                crate::http_client::read_json_capped::<serde_json::Value>(resp)
                    .await
                    .map_err(|e| format!("{url}: invalid json: {e}"))
            };
            let v: serde_json::Value = match tokio::time::timeout(page_timeout, attempt).await {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    last_error = Some(e);
                    continue;
                }
                Err(_) => {
                    last_error = Some(format!("{url}: timed out"));
                    continue;
                }
            };
            {
                let items = v
                    .get("data")
                    .or_else(|| v.get("value"))
                    .and_then(|x| x.as_array())
                    .or_else(|| v.as_array());
                if let Some(arr) = items {
                    for entry in arr {
                        // Preserve exact case-sensitive deployment name
                        let id = entry
                            .get("id")
                            .or_else(|| entry.get("name"))
                            .or_else(|| entry.get("model"))
                            .and_then(|x| x.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(id) = id
                            && !found.iter().any(|existing| existing.id == id)
                        {
                            found.push(crate::ModelInfo {
                                id: id.to_owned(),
                                owned_by: entry
                                    .get("owned_by")
                                    .or_else(|| entry.get("model"))
                                    .and_then(|x| x.as_str())
                                    .map(ToOwned::to_owned),
                            });
                        }
                    }
                }
            }
        }
        if found.is_empty() {
            return Err(match last_error {
                Some(detail) => PrimeCortexError::Provider(format!(
                    "azure-foundry list_models failed: {detail}"
                )),
                None => PrimeCortexError::Unsupported(
                    "no live deployments returned by Azure Foundry endpoint".into(),
                ),
            });
        }
        Ok(found)
    }

    async fn stream(
        &self,
        mut req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = self.cfg.request_url();
        let names = crate::wire_names::WireNames::apply(&mut req);
        let body = self.build_body(&req)?;
        let wire = self.cfg.wire;

        let post = |body: serde_json::Value| {
            let url = url.clone();
            async move { self.post_once(&url, &body).await }
        };
        let resp = match retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            post(body.clone())
        })
        .await
        {
            Ok(resp) => resp,
            Err(err) => {
                // Same one-time summary fallback as responses.rs:
                // HTTP 400 about `reasoning.summary` only, then
                // remembered per endpoint+deployment.
                let (status, message) = match &err {
                    PrimeCortexError::ProviderDetailed { status, message } => {
                        (*status, message.clone())
                    }
                    _ => (None, String::new()),
                };
                if body.pointer("/reasoning/summary").is_some()
                    && crate::responses::ResponsesProvider::is_summary_rejection(status, &message)
                {
                    self.remember_summary_rejection();
                    let mut bare = body.clone();
                    if let Some(reasoning) =
                        bare.get_mut("reasoning").and_then(|r| r.as_object_mut())
                    {
                        reasoning.remove("summary");
                    }
                    retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
                        post(bare.clone())
                    })
                    .await?
                } else {
                    return Err(err);
                }
            }
        };

        let bytes = resp
            .bytes_stream()
            .map_err(|e| format!("Azure stream: {e}"));
        let frames = sse_frames(with_idle_timeout(bytes, self.cfg.retry.idle_timeout));
        let state = AzureStreamState::new(wire);
        let stream = futures::stream::unfold(
            (
                frames,
                state,
                VecDeque::<ProviderEvent>::new(),
                false,
                None::<String>,
            ),
            |(mut frames, mut st, mut buf, done, mut pending_error)| async move {
                loop {
                    if let Some(ev) = buf.pop_front() {
                        return Some((Ok(ev), (frames, st, buf, done, pending_error)));
                    }
                    if done {
                        return None;
                    }
                    if let Some(e) = pending_error.take() {
                        return Some((
                            Err(PrimeCortexError::Provider(e)),
                            (frames, st, buf, true, None),
                        ));
                    }
                    match frames.next().await {
                        Some(Ok(frame)) => st.ingest(&frame, &mut buf),
                        Some(Err(e)) => {
                            // PROV-8: flush assembled tools/usage
                            // before surfacing a post-terminal error.
                            if st.terminal_seen {
                                st.flush(&mut buf);
                            }
                            pending_error = Some(e);
                            continue;
                        }
                        None => {
                            st.flush(&mut buf);
                            if let Some(ev) = buf.pop_front() {
                                return Some((Ok(ev), (frames, st, buf, true, pending_error)));
                            }
                            return None;
                        }
                    }
                }
            },
        );
        Ok(names.decode(Box::pin(stream)))
    }
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    args: String,
}

struct AzureStreamState {
    wire: AzureFoundryWire,
    chat_tools: BTreeMap<usize, PartialToolCall>,
    anthropic_tools: BTreeMap<usize, PartialToolCall>,
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    reasoning_tokens: Option<u32>,
    finish_reason: String,
    /// Explicit wire finish seen (vs the `"stop"` default a bare
    /// `message_stop` must never fabricate, D2 residual).
    finish_reason_known: bool,
    done_emitted: bool,
    /// A wire terminal event was seen; `Done` requires one (D2).
    terminal_seen: bool,
    /// Stream terminator seen ([DONE] / message_stop /
    /// response.completed|incomplete) — prompt flush settled (PROV-8).
    saw_done_marker: bool,
}

impl AzureStreamState {
    fn new(wire: AzureFoundryWire) -> Self {
        Self {
            wire,
            chat_tools: BTreeMap::new(),
            anthropic_tools: BTreeMap::new(),
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            finish_reason: "stop".to_owned(),
            finish_reason_known: false,
            done_emitted: false,
            terminal_seen: false,
            saw_done_marker: false,
        }
    }

    /// Flush promptly once terminal AND usage known (or terminator
    /// seen) — keepalives after the finish chunk must not withhold
    /// tools/Done until EOF/idle timeout (PROV-8).
    fn maybe_flush(&mut self, out: &mut VecDeque<ProviderEvent>) {
        if self.done_emitted || !self.terminal_seen {
            return;
        }
        if self.saw_done_marker
            || (self.prompt_tokens.is_some() && self.completion_tokens.is_some())
        {
            self.flush(out);
        }
    }

    fn ingest(&mut self, frame: &SseFrame, out: &mut VecDeque<ProviderEvent>) {
        let data = frame.data.trim();
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            self.terminal_seen = true;
            self.saw_done_marker = true;
            self.maybe_flush(out);
            return;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
            return;
        };
        match self.wire {
            AzureFoundryWire::ChatCompletions | AzureFoundryWire::ModelInference => {
                if let Some(u) = v.get("usage") {
                    if let Some(p) = u.get("prompt_tokens").and_then(|x| x.as_u64()) {
                        self.prompt_tokens = u32::try_from(p).ok();
                    }
                    if let Some(c) = crate::openai_compatible::output_tokens_of(u) {
                        self.completion_tokens = Some(c);
                    }
                    if let Some(rt) = u
                        .pointer("/completion_tokens_details/reasoning_tokens")
                        .and_then(|x| x.as_u64())
                    {
                        self.reasoning_tokens = u32::try_from(rt).ok();
                    }
                }
                if let Some(fr) = v
                    .pointer("/choices/0/finish_reason")
                    .and_then(|x| x.as_str())
                {
                    self.finish_reason = crate::canonical_finish_reason(fr);
                    self.finish_reason_known = true;
                    self.terminal_seen = true;
                }
                if let Some(delta) = v.pointer("/choices/0/delta") {
                    if let Some(r) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(|x| x.as_str())
                        && !r.is_empty()
                    {
                        out.push_back(ProviderEvent::ThinkingDelta(r.to_owned()));
                    }
                    if let Some(txt) = delta.get("content").and_then(|x| x.as_str())
                        && !txt.is_empty()
                    {
                        out.push_back(ProviderEvent::TextDelta(txt.to_owned()));
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(|x| x.as_array()) {
                        for tc in tcs {
                            let idx =
                                tc.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                            let entry = self.chat_tools.entry(idx).or_default();
                            if let Some(id) = tc.get("id").and_then(|x| x.as_str())
                                && !id.is_empty()
                            {
                                entry.id = id.to_owned();
                            }
                            if let Some(name) =
                                tc.pointer("/function/name").and_then(|x| x.as_str())
                                && !name.is_empty()
                            {
                                entry.name = name.to_owned();
                            }
                            if let Some(frag) =
                                tc.pointer("/function/arguments").and_then(|x| x.as_str())
                            {
                                entry.args.push_str(frag);
                            }
                        }
                    }
                }
            }
            AzureFoundryWire::Responses => match v.get("type").and_then(|x| x.as_str()) {
                Some("response.output_text.delta") => {
                    if let Some(delta) = v.get("delta").and_then(|x| x.as_str()) {
                        out.push_back(ProviderEvent::TextDelta(delta.to_owned()));
                    }
                }
                Some("response.reasoning_summary_text.delta")
                | Some("response.reasoning_text.delta") => {
                    if let Some(delta) = v.get("delta").and_then(|x| x.as_str()) {
                        out.push_back(ProviderEvent::ThinkingDelta(delta.to_owned()));
                    }
                }
                Some("response.output_item.done") => {
                    if let Some(item) = v.get("item")
                        && item.get("type").and_then(|x| x.as_str()) == Some("function_call")
                        && let Some(name) = item.get("name").and_then(|x| x.as_str())
                    {
                        let id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("az_fc")
                            .to_owned();
                        let raw_args = item.get("arguments").and_then(|x| x.as_str()).unwrap_or("");
                        let arguments = crate::parse_tool_arguments(raw_args);
                        out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                            id,
                            name: name.to_owned(),
                            arguments,
                        }));
                    }
                }
                Some("response.completed" | "response.incomplete") => {
                    // PROV-18: incomplete is terminal; keep its usage.
                    self.terminal_seen = true;
                    self.saw_done_marker = true;
                    self.finish_reason_known = true;
                    self.finish_reason =
                        if v.get("type").and_then(|x| x.as_str()) == Some("response.incomplete") {
                            // W5 T33: max_output_tokens cut = length.
                            if v.pointer("/response/incomplete_details/reason")
                                .and_then(|x| x.as_str())
                                == Some("max_output_tokens")
                            {
                                crate::canonical_finish_reason("length")
                            } else {
                                crate::canonical_finish_reason("incomplete")
                            }
                        } else {
                            crate::canonical_finish_reason("completed")
                        };
                    if let Some(u) = v.pointer("/response/usage") {
                        if let Some(p) = u.get("input_tokens").and_then(|x| x.as_u64()) {
                            self.prompt_tokens = u32::try_from(p).ok();
                        }
                        if let Some(c) = u.get("output_tokens").and_then(|x| x.as_u64()) {
                            self.completion_tokens = u32::try_from(c).ok();
                        }
                        if let Some(rt) = u
                            .pointer("/output_tokens_details/reasoning_tokens")
                            .and_then(|x| x.as_u64())
                        {
                            self.reasoning_tokens = u32::try_from(rt).ok();
                        }
                    }
                }
                _ => {}
            },
            AzureFoundryWire::AnthropicMessages => match v.get("type").and_then(|x| x.as_str()) {
                Some("message_start") => {
                    if let Some(p) = v
                        .pointer("/message/usage/input_tokens")
                        .and_then(|x| x.as_u64())
                    {
                        self.prompt_tokens = u32::try_from(p).ok();
                    }
                }
                Some("content_block_start") => {
                    let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                    if let Some(cb) = v.get("content_block")
                        && cb.get("type").and_then(|x| x.as_str()) == Some("tool_use")
                    {
                        let id = cb
                            .get("id")
                            .and_then(|x| x.as_str())
                            .unwrap_or("az_tu")
                            .to_owned();
                        let name = cb
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_owned();
                        self.anthropic_tools.insert(
                            idx,
                            PartialToolCall {
                                id,
                                name,
                                args: String::new(),
                            },
                        );
                    }
                }
                Some("content_block_delta") => {
                    let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                    if let Some(delta) = v.get("delta") {
                        match delta.get("type").and_then(|x| x.as_str()) {
                            Some("text_delta") => {
                                if let Some(t) = delta.get("text").and_then(|x| x.as_str()) {
                                    out.push_back(ProviderEvent::TextDelta(t.to_owned()));
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(t) = delta.get("thinking").and_then(|x| x.as_str()) {
                                    out.push_back(ProviderEvent::ThinkingDelta(t.to_owned()));
                                }
                            }
                            Some("signature_delta") => {
                                if let Some(sig) = delta
                                    .get("signature")
                                    .and_then(|x| x.as_str())
                                    .filter(|s| !s.is_empty())
                                {
                                    out.push_back(ProviderEvent::ThoughtSignature {
                                        signature: sig.to_owned(),
                                        tool_call_id: None,
                                    });
                                }
                            }
                            Some("input_json_delta") => {
                                if let Some(frag) =
                                    delta.get("partial_json").and_then(|x| x.as_str())
                                    && let Some(entry) = self.anthropic_tools.get_mut(&idx)
                                {
                                    entry.args.push_str(frag);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Some("content_block_stop") => {
                    let idx = v.get("index").and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                    if let Some(tc) = self.anthropic_tools.remove(&idx)
                        && !tc.name.is_empty()
                    {
                        let arguments = crate::parse_tool_arguments(&tc.args);
                        out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                            id: tc.id,
                            name: tc.name,
                            arguments,
                        }));
                    }
                }
                Some("message_delta") => {
                    if let Some(fr) = v.pointer("/delta/stop_reason").and_then(|x| x.as_str()) {
                        self.finish_reason = crate::canonical_finish_reason(fr);
                        self.finish_reason_known = true;
                        self.terminal_seen = true;
                    }
                    if let Some(c) = v.pointer("/usage/output_tokens").and_then(|x| x.as_u64()) {
                        self.completion_tokens = u32::try_from(c).ok();
                    }
                    if let Some(n) = v
                        .pointer("/usage/output_tokens_details/thinking_tokens")
                        .and_then(|x| x.as_u64())
                    {
                        self.reasoning_tokens = u32::try_from(n).ok();
                    }
                }
                Some("message_stop") => {
                    self.saw_done_marker = true;
                    // D2 residual: bare message_stop without a known
                    // finish must not fabricate Done{stop}.
                    if self.finish_reason_known {
                        self.terminal_seen = true;
                    }
                }
                _ => {}
            },
        }
        self.maybe_flush(out);
    }

    fn flush(&mut self, out: &mut VecDeque<ProviderEvent>) {
        if self.done_emitted {
            return;
        }
        self.done_emitted = true;
        for (_, tc) in std::mem::take(&mut self.chat_tools) {
            if !tc.name.is_empty() {
                let id = if tc.id.is_empty() {
                    format!("az_tc_{}", tc.name)
                } else {
                    tc.id
                };
                let arguments = crate::parse_tool_arguments(&tc.args);
                out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                    id,
                    name: tc.name,
                    arguments,
                }));
            }
        }
        for (_, tc) in std::mem::take(&mut self.anthropic_tools) {
            if !tc.name.is_empty() {
                let arguments = crate::parse_tool_arguments(&tc.args);
                out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                    id: tc.id,
                    name: tc.name,
                    arguments,
                }));
            }
        }
        // D2: no Done without a terminal event.
        if self.terminal_seen {
            if let Some(reasoning_tokens) = self.reasoning_tokens {
                out.push_back(ProviderEvent::ReasoningUsage {
                    reasoning_tokens: Some(reasoning_tokens),
                });
            }
            out.push_back(ProviderEvent::Done {
                finish_reason: self.finish_reason.clone(),
                prompt_tokens: self.prompt_tokens,
                completion_tokens: self.completion_tokens,
            });
        }
    }
}

fn msg_to_chat(m: &Message) -> Vec<serde_json::Value> {
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    if m.role == Role::Tool {
        return m
            .content
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolResult {
                    tool_call_id,
                    content,
                    ..
                } => Some(serde_json::json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": content.to_string(),
                })),
                _ => None,
            })
            .collect();
    }
    let mut tool_calls = Vec::new();
    let mut media_parts = Vec::new();
    let mut text = String::new();
    for p in &m.content {
        match p {
            ContentPart::Text { text: t } => text.push_str(t),
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                tool_calls.push(serde_json::json!({
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": arguments.to_string() },
                }));
            }
            ContentPart::Media {
                mime_type,
                data_base64,
                ..
            } if mime_type.starts_with("image/") => {
                media_parts.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{mime_type};base64,{data_base64}") }
                }));
            }
            _ => {}
        }
    }
    if text.is_empty() && media_parts.is_empty() && tool_calls.is_empty() {
        return Vec::new();
    }
    let mut v = if media_parts.is_empty() {
        serde_json::json!({ "role": role, "content": text })
    } else {
        let mut parts = Vec::with_capacity(media_parts.len() + 1);
        if !text.is_empty() {
            parts.push(serde_json::json!({ "type": "text", "text": text }));
        }
        parts.extend(media_parts);
        serde_json::json!({ "role": role, "content": parts })
    };
    if !tool_calls.is_empty() {
        v["tool_calls"] = serde_json::json!(tool_calls);
    }
    vec![v]
}

fn msg_to_responses_input(m: &Message) -> Vec<serde_json::Value> {
    let role = match m.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
        Role::System => return Vec::new(),
    };
    let mut items = Vec::new();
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
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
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
                items.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": tool_call_id,
                    "output": content.to_string(),
                }));
            }
            _ => {}
        }
    }
    if !parts.is_empty() {
        items.insert(0, serde_json::json!({ "role": role, "content": parts }));
    }
    items
}

fn msg_to_anthropic(m: &Message) -> Option<serde_json::Value> {
    let role = match m.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
        Role::System => return None,
    };
    let mut blocks = Vec::new();
    let mut unsigned_thinking: Vec<usize> = Vec::new();
    for p in &m.content {
        match p {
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
            ContentPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                blocks.push(serde_json::json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": arguments,
                }));
            }
            ContentPart::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } => {
                blocks.push(serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": tool_call_id,
                    "content": content.to_string(),
                    "is_error": is_error,
                }));
            }
            ContentPart::Thinking { text } => {
                if !text.is_empty() {
                    unsigned_thinking.push(blocks.len());
                    blocks.push(serde_json::json!({ "type": "thinking", "thinking": text }));
                }
            }
            ContentPart::ThoughtSignature {
                signature,
                tool_call_id,
            } => {
                // Skip empty and tool-call-bound signatures (e.g. Gemini
                // `functionCall` thoughtSignatures). Never fabricate a
                // standalone empty `thinking` block for an unpaired foreign
                // signature when switching providers mid-session.
                if signature.is_empty() || tool_call_id.is_some() {
                    continue;
                }
                if let Some(pos) = unsigned_thinking.pop() {
                    blocks[pos]["signature"] = serde_json::json!(signature);
                }
            }
            _ => {}
        }
    }
    if !unsigned_thinking.is_empty() {
        let drop: std::collections::HashSet<usize> = unsigned_thinking.iter().copied().collect();
        blocks = blocks
            .into_iter()
            .enumerate()
            .filter(|(idx, _)| !drop.contains(idx))
            .map(|(_, block)| block)
            .collect();
    }
    (!blocks.is_empty()).then(|| serde_json::json!({ "role": role, "content": blocks }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn infers_all_four_azure_foundry_model_wires() {
        assert_eq!(
            AzureFoundryWire::infer_for_model("claude-sonnet-4-5"),
            AzureFoundryWire::AnthropicMessages
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("gpt-5"),
            AzureFoundryWire::Responses
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("gpt-6"),
            AzureFoundryWire::Responses
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("gpt-6.2-pro"),
            AzureFoundryWire::Responses
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("o4-mini"),
            AzureFoundryWire::Responses
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("Kimi-K2-Thinking"),
            AzureFoundryWire::ModelInference
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("Kimi-K3.1-Pro"),
            AzureFoundryWire::ModelInference
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("responses:my-custom-deploy"),
            AzureFoundryWire::Responses
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("DeepSeek-R1"),
            AzureFoundryWire::ModelInference
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("Llama-4-Maverick-17B-128E-Instruct-FP8"),
            AzureFoundryWire::ModelInference
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("Mistral-Large-2411"),
            AzureFoundryWire::ModelInference
        );
        assert_eq!(
            AzureFoundryWire::infer_for_model("gpt-4.1"),
            AzureFoundryWire::ChatCompletions
        );
    }

    #[tokio::test]
    async fn azure_foundry_streams_all_four_wires_with_thinking_and_tool_calls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for i in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let low = req.to_ascii_lowercase();
                let body = match i {
                    0 => {
                        assert!(req.contains("/openai/deployments/gpt-4o-prod/chat/completions?api-version=2025-03-01-preview"));
                        assert!(low.contains("api-key: az-key-123"));
                        "data: {\"choices\":[{\"delta\":{\"content\":\"azure-chat-ok\"}}]}\n\ndata: [DONE]\n\n"
                    }
                    1 => {
                        assert!(
                            req.contains("POST /openai/v1/responses HTTP"),
                            "expected /openai/v1/responses without api-version, got: {req}"
                        );
                        assert!(
                            !req.contains("api-version"),
                            "Azure v1 responses must not include api-version, got: {req}"
                        );
                        assert!(low.contains("authorization: bearer entra-tok-999"));
                        assert!(req.contains("input_file"));
                        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking-r\"}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"azure-resp-ok\"}\n\n"
                    }
                    2 => {
                        assert!(req.contains("/anthropic/v1/messages"));
                        assert!(low.contains("anthropic-version: 2023-06-01"));
                        assert!(low.contains("x-api-key: az-key-123"));
                        concat!(
                            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"claude-think\"}}\n\n",
                            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"fs.read\"}}\n\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
                            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"claude-foundry-ok\"}}\n\n"
                        )
                    }
                    _ => {
                        assert!(
                            req.contains("/models/chat/completions?api-version=2024-05-01-preview")
                        );
                        concat!(
                            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"ds-think\"}}]}\n\n",
                            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"shell\",\"arguments\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}}]}}]}\n\n",
                            "data: {\"choices\":[{\"delta\":{\"content\":\"maas-ok\"}}]}\n\ndata: [DONE]\n\n"
                        )
                    }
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
        let base_req = CompletionRequest {
            system: "sys".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: "high".into(),
            max_tokens: Some(4096),
            response_format: None,
        };

        let chat = AzureFoundryProvider::new(AzureFoundryConfig {
            endpoint: endpoint.clone(),
            deployment: "gpt-4o-prod".into(),
            api_version: DEFAULT_AZURE_API_VERSION.into(),
            auth: AzureAuth::ApiKey("az-key-123".into()),
            wire: AzureFoundryWire::ChatCompletions,
            retry: RetryConfig::default(),
        });
        let mut s1 = chat.stream(base_req.clone()).await.expect("s1");
        let mut out1 = String::new();
        while let Some(Ok(ev)) = s1.next().await {
            if let ProviderEvent::TextDelta(t) = ev {
                out1.push_str(&t);
            }
        }
        assert_eq!(out1, "azure-chat-ok");

        let resp_prov = AzureFoundryProvider::new(AzureFoundryConfig {
            endpoint: endpoint.clone(),
            deployment: "gpt-5".into(),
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
            max_tokens: Some(256),
            response_format: None,
        };
        let mut s2 = resp_prov.stream(req_pdf).await.expect("s2");
        let (mut out2, mut think2) = (String::new(), String::new());
        while let Some(Ok(ev)) = s2.next().await {
            match ev {
                ProviderEvent::TextDelta(t) => out2.push_str(&t),
                ProviderEvent::ThinkingDelta(t) => think2.push_str(&t),
                _ => {}
            }
        }
        assert_eq!(out2, "azure-resp-ok");
        assert_eq!(think2, "thinking-r");

        let claude = AzureFoundryProvider::new(AzureFoundryConfig {
            endpoint: endpoint.clone(),
            deployment: "claude-sonnet-4-5".into(),
            api_version: String::new(),
            auth: AzureAuth::ApiKey("az-key-123".into()),
            wire: AzureFoundryWire::AnthropicMessages,
            retry: RetryConfig::default(),
        });
        let mut s3 = claude.stream(base_req.clone()).await.expect("s3");
        let (mut out3, mut think3, mut tools3) = (String::new(), String::new(), Vec::new());
        while let Some(Ok(ev)) = s3.next().await {
            match ev {
                ProviderEvent::TextDelta(t) => out3.push_str(&t),
                ProviderEvent::ThinkingDelta(t) => think3.push_str(&t),
                ProviderEvent::ToolCall(tc) => tools3.push(tc),
                _ => {}
            }
        }
        assert_eq!(out3, "claude-foundry-ok");
        assert_eq!(think3, "claude-think");
        assert_eq!(tools3.len(), 1);
        assert_eq!(tools3[0].name, "fs.read");
        assert_eq!(tools3[0].arguments["path"], "a.rs");

        let maas = AzureFoundryProvider::new(AzureFoundryConfig {
            endpoint,
            deployment: "DeepSeek-R1".into(),
            api_version: String::new(),
            auth: AzureAuth::ApiKey("az-key-123".into()),
            wire: AzureFoundryWire::ModelInference,
            retry: RetryConfig::default(),
        });
        let mut s4 = maas.stream(base_req).await.expect("s4");
        let (mut out4, mut think4, mut tools4) = (String::new(), String::new(), Vec::new());
        while let Some(Ok(ev)) = s4.next().await {
            match ev {
                ProviderEvent::TextDelta(t) => out4.push_str(&t),
                ProviderEvent::ThinkingDelta(t) => think4.push_str(&t),
                ProviderEvent::ToolCall(tc) => tools4.push(tc),
                _ => {}
            }
        }
        assert_eq!(out4, "maas-ok");
        assert_eq!(think4, "ds-think");
        assert_eq!(tools4.len(), 1);
        assert_eq!(tools4[0].name, "shell");

        server.await.unwrap();
    }

    #[test]
    fn azure_terminal_with_usage_flushes_promptly_and_incomplete_is_terminal() {
        // PROV-8 + PROV-18: finish+usage emits Done from ingest
        // alone; response.incomplete settles with its usage.
        let mut st = AzureStreamState::new(AzureFoundryWire::ChatCompletions);
        let mut out = VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":3}}"#
                    .to_owned(),
            },
            &mut out,
        );
        assert!(
            out.iter().any(|e| matches!(
                e,
                ProviderEvent::Done {
                    prompt_tokens: Some(10),
                    completion_tokens: Some(3),
                    ..
                }
            )),
            "prompt flush at terminal+usage: {out:?}"
        );

        let mut st2 = AzureStreamState::new(AzureFoundryWire::Responses);
        let mut out2 = VecDeque::new();
        st2.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"response.incomplete","response":{"status":"incomplete","usage":{"input_tokens":11,"output_tokens":7}}}"#
                    .to_owned(),
            },
            &mut out2,
        );
        assert!(out2.iter().any(|e| matches!(
            e,
            ProviderEvent::Done { finish_reason, prompt_tokens: Some(11), completion_tokens: Some(7) }
            if finish_reason == "incomplete"
        )), "incomplete settles Done: {out2:?}");
    }

    #[test]
    fn azure_bare_message_stop_without_delta_emits_no_done() {
        // D2 residual regression (Azure Anthropic wire).
        let mut st = AzureStreamState::new(AzureFoundryWire::AnthropicMessages);
        let mut out = VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"message_stop"}"#.to_owned(),
            },
            &mut out,
        );
        st.flush(&mut out);
        assert!(
            !out.iter().any(|e| matches!(e, ProviderEvent::Done { .. })),
            "bare message_stop must not fabricate Done: {out:?}"
        );
    }

    #[test]
    fn eof_without_terminal_emits_no_done_and_args_are_marked() {
        // D2 + D8 regression on the chat wire.
        let mut st = AzureStreamState::new(AzureFoundryWire::ChatCompletions);
        let mut out = VecDeque::new();
        let payload = serde_json::json!({
            "choices": [{
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "c1",
                    "function": {"name": "shell", "arguments": "{\"cmd\":"}
                }]},
                "finish_reason": null,
            }]
        })
        .to_string();
        st.ingest(
            &SseFrame {
                event: None,
                data: payload,
            },
            &mut out,
        );
        st.flush(&mut out);
        assert!(
            !out.iter().any(|e| matches!(e, ProviderEvent::Done { .. })),
            "no Done without terminal event: {out:?}"
        );
        let call = out.iter().find_map(|e| match e {
            ProviderEvent::ToolCall(c) => Some(c.clone()),
            _ => None,
        });
        let call = call.expect("tool call flushed");
        assert_eq!(
            crate::malformed_arguments_detail(&call.arguments).as_deref(),
            Some("{\"cmd\":")
        );
    }

    #[test]
    fn finish_reason_canonicalized_and_debug_redacts_auth() {
        let mut st = AzureStreamState::new(AzureFoundryWire::ChatCompletions);
        let mut out = VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#.to_owned(),
            },
            &mut out,
        );
        st.flush(&mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            ProviderEvent::Done { finish_reason, .. } if finish_reason == "tool_calls"
        )));
        let secret = "azure-secret-key-31337";
        let dbg = format!("{:?}", AzureAuth::ApiKey(secret.to_owned()));
        assert!(!dbg.contains(secret), "{dbg}");
        let dbg = format!("{:?}", AzureAuth::EntraBearer("entra-secret-222".into()));
        assert!(!dbg.contains("entra-secret-222"), "{dbg}");
    }
}
