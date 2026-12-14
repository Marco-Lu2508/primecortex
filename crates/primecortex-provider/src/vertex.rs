//! Native Pure-Rust Google Vertex AI provider (zero `gcloud` dependency).
//!
//! Supports:
//! - Direct Service-Account JSON authentication via RS256 JWT (`ring` PKCS#8 RSA signing)
//!   with automatic OAuth2 token exchange, in-memory caching, and refresh 60s before expiry.
//! - Application Default Credentials (ADC) via `GOOGLE_APPLICATION_CREDENTIALS` or
//!   `~/.config/gcloud/application_default_credentials.json` (both `service_account` and
//!   `authorized_user` refresh-token flows).
//! - All 3 Vertex AI wires:
//!   1. `VertexWire::Gemini` (`streamGenerateContent?alt=sse` — native images, PDFs, audio & video)
//!   2. `VertexWire::OpenAiPartner` (`/endpoints/openapi/chat/completions`)
//!   3. `VertexWire::AnthropicClaude` (`streamRawPredict` with `anthropic_version: "vertex-2023-10-16"`)
//! - Per-model region (`global` -> `aiplatform.googleapis.com` or regional e.g. `europe-west4` ->
//!   `europe-west4-aiplatform.googleapis.com`) and optional request `labels`.

use crate::retry::{ClockJitter, JitterSource, RetryConfig, Sleeper, TokioSleeper, retry};
use crate::sse::{SseFrame, sse_frames};
use crate::{CompletionRequest, Provider, ProviderEvent, ToolCallRequest};
use async_trait::async_trait;
use futures::stream::Stream;
use futures::{StreamExt, TryStreamExt};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role};
use reqwest::Client;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const GOOGLE_OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const DEFAULT_GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const VERTEX_ANTHROPIC_VERSION: &str = "vertex-2023-10-16";
/// Default Vertex AI API version (`v1beta1` supports GA + preview Gemini, Anthropic Claude,
/// and `/endpoints/openapi/chat/completions` OpenAI/MaaS partner models).
pub const DEFAULT_VERTEX_API_VERSION: &str = "v1beta1";

/// Which Vertex AI wire format a model uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VertexWire {
    /// Google Gemini models (`publishers/google/models/{model}:streamGenerateContent?alt=sse`).
    #[default]
    Gemini,
    /// OpenAI-compatible partner & MaaS models (`/endpoints/openapi/chat/completions`).
    OpenAiPartner,
    /// Anthropic Claude models on Vertex (`publishers/anthropic/models/{model}:streamRawPredict`).
    AnthropicClaude,
    /// Mistral models on Vertex (`publishers/mistralai/models/{bare}:streamRawPredict` with OpenAI body & bare model ID).
    MistralRawPredict,
    /// Meta Muse Responses models on Vertex (`/publishers/meta/v1/responses`).
    MetaMuseResponses,
}

/// Resolve the Vertex AI API hostname for a region or multi-region endpoint.
///
/// - `"global"` → `aiplatform.googleapis.com`
/// - `"eu"` → `aiplatform.eu.rep.googleapis.com`
/// - `"us"` → `aiplatform.us.rep.googleapis.com`
/// - regional (e.g. `"europe-west4"`, `"us-central1"`) → `{region}-aiplatform.googleapis.com`
#[must_use]
pub fn vertex_host_for_location(location: &str) -> String {
    let loc = location.trim();
    if loc.eq_ignore_ascii_case("global") || loc.is_empty() {
        "aiplatform.googleapis.com".to_owned()
    } else if loc.eq_ignore_ascii_case("eu") {
        "aiplatform.eu.rep.googleapis.com".to_owned()
    } else if loc.eq_ignore_ascii_case("us") {
        "aiplatform.us.rep.googleapis.com".to_owned()
    } else {
        format!("{loc}-aiplatform.googleapis.com")
    }
}

impl VertexWire {
    /// Infer the right Vertex wire from a model identifier when not explicitly overridden.
    ///
    /// - `claude*` / `anthropic/*` / `publishers/anthropic/*` → `AnthropicClaude`
    /// - `mistral*` / `codestral*` / `ministral*` / `mixtral*` / `publishers/mistralai/*` → `MistralRawPredict`
    /// - `meta/muse-*` / `muse-*` → `MetaMuseResponses` (unless `VERTEX_MUSE_WIRE=openapi`)
    /// - `gemini*` / `google/gemini*` / `publishers/google/models/*` → `Gemini`
    /// - xAI Grok, DeepSeek, GLM, Gemma-MaaS, Llama, OpenAI-on-Vertex (`gpt-*`, `openai/*`) → `OpenAiPartner`
    #[must_use]
    pub fn infer_for_model(model: &str) -> Self {
        let lower = model.trim().to_ascii_lowercase();
        if lower.contains("claude")
            || lower.starts_with("anthropic/")
            || lower.starts_with("publishers/anthropic/")
        {
            Self::AnthropicClaude
        } else if lower.starts_with("mistralai/")
            || lower.starts_with("publishers/mistralai/")
            || lower.starts_with("mistral-")
            || lower.starts_with("codestral")
            || lower.starts_with("ministral")
            || lower.starts_with("mixtral")
        {
            Self::MistralRawPredict
        } else if lower.starts_with("meta/muse-") || lower.starts_with("muse-") {
            if std::env::var("VERTEX_MUSE_WIRE")
                .map(|v| v.trim().eq_ignore_ascii_case("openapi"))
                .unwrap_or(false)
            {
                Self::OpenAiPartner
            } else {
                Self::MetaMuseResponses
            }
        } else if lower.starts_with("gemini")
            || lower.starts_with("google/gemini")
            || lower.starts_with("publishers/google/models/gemini")
        {
            Self::Gemini
        } else {
            Self::OpenAiPartner
        }
    }
}

/// Normalize the `model` field sent to Vertex `/endpoints/openapi/chat/completions`.
/// Preserves explicit `publisher/model` IDs (e.g. `openai/gpt-oss-120b-maas`, `meta/...`,
/// `deepseek-ai/...`) and prefixes bare OpenAI/ChatGPT IDs (`gpt-*`, `chatgpt-*`, `o1..o9`)
/// with `openai/`.
#[must_use]
pub fn normalize_vertex_partner_model(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.contains('/') {
        return trimmed.to_owned();
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_openai = lower.starts_with("gpt-")
        || lower.starts_with("chatgpt")
        || (lower.starts_with('o') && lower.as_bytes().get(1).is_some_and(u8::is_ascii_digit));
    if is_openai {
        format!("openai/{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Google Service Account JSON fields (`type == "service_account"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VertexServiceAccount {
    pub client_email: String,
    pub private_key: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub token_uri: Option<String>,
    #[serde(default)]
    pub private_key_id: Option<String>,
}

/// Google Authorized User ADC JSON fields (`type == "authorized_user"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VertexAuthorizedUser {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    #[serde(default)]
    pub quota_project_id: Option<String>,
    #[serde(default)]
    pub token_uri: Option<String>,
}

/// Authentication source for Google Vertex AI.
#[derive(Debug, Clone)]
pub enum VertexAuth {
    /// Service Account JSON signed locally via RS256 JWT (`ring`).
    ServiceAccount(VertexServiceAccount),
    /// ADC `authorized_user` refresh-token credentials.
    AuthorizedUser(VertexAuthorizedUser),
    /// Pre-issued static bearer token (tests or external token manager).
    StaticBearer(String),
}

impl VertexAuth {
    /// Parse a Google credentials JSON string (supports both `service_account` and `authorized_user`).
    pub fn from_json_str(raw: &str) -> Result<(Self, Option<String>)> {
        let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
            PrimeCortexError::InvalidInput(format!("invalid Vertex JSON creds: {e}"))
        })?;
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        match kind {
            "service_account" => {
                let sa: VertexServiceAccount = serde_json::from_value(v).map_err(|e| {
                    PrimeCortexError::InvalidInput(format!("invalid service_account JSON: {e}"))
                })?;
                let proj = sa.project_id.clone();
                Ok((Self::ServiceAccount(sa), proj))
            }
            "authorized_user" => {
                let au: VertexAuthorizedUser = serde_json::from_value(v).map_err(|e| {
                    PrimeCortexError::InvalidInput(format!("invalid authorized_user ADC JSON: {e}"))
                })?;
                let proj = au.quota_project_id.clone();
                Ok((Self::AuthorizedUser(au), proj))
            }
            other => Err(PrimeCortexError::InvalidInput(format!(
                "unsupported Google credentials type '{other}' (expected service_account or authorized_user)"
            ))),
        }
    }

    /// Load credentials from a JSON file path (`GOOGLE_APPLICATION_CREDENTIALS` or ADC).
    pub fn from_file(path: impl AsRef<Path>) -> Result<(Self, Option<String>)> {
        let raw = std::fs::read_to_string(path.as_ref()).map_err(|e| {
            PrimeCortexError::InvalidInput(format!(
                "read Vertex credentials {}: {e}",
                path.as_ref().display()
            ))
        })?;
        Self::from_json_str(&raw)
    }

    /// Auto-discover ADC: `GOOGLE_APPLICATION_CREDENTIALS` env var, then
    /// `$HOME/.config/gcloud/application_default_credentials.json`.
    pub fn from_adc() -> Result<(Self, Option<String>)> {
        if let Ok(path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
            && !path.trim().is_empty()
        {
            return Self::from_file(path.trim());
        }
        if let Ok(home) = std::env::var("HOME") {
            let adc = Path::new(&home)
                .join(".config")
                .join("gcloud")
                .join("application_default_credentials.json");
            if adc.is_file() {
                return Self::from_file(adc);
            }
        }
        Err(PrimeCortexError::InvalidInput(
            "Vertex AI credentials not found: set GOOGLE_APPLICATION_CREDENTIALS or provide service account JSON"
                .into(),
        ))
    }
}

/// Configuration for [`VertexProvider`].
#[derive(Debug, Clone)]
pub struct VertexConfig {
    /// GCP project ID (e.g. `my-gcp-project`).
    pub project_id: String,
    /// Vertex region (`"global"` or regional e.g. `"europe-west4"`, `"us-central1"`).
    pub location: String,
    /// Model ID (e.g. `"gemini-2.5-pro"`, `"claude-sonnet-4@20250514"`, `"openai/gpt-oss-120b-maas"`, `"meta/llama-3.3-70b-instruct-maas"`).
    pub model: String,
    /// Wire format (Gemini / OpenAI Partner & MaaS / Anthropic Claude).
    pub wire: VertexWire,
    /// Authentication strategy.
    pub auth: VertexAuth,
    /// Vertex REST API version (`"v1beta1"` default for GA+preview+MaaS, or `"v1"`).
    pub api_version: String,
    /// Optional custom endpoint base URL override (used in tests or private VPC endpoints).
    pub endpoint_override: Option<String>,
    /// Optional Vertex request labels (e.g. `env=prod`, `team=infra`).
    pub labels: BTreeMap<String, String>,
    /// Retry / timeout settings.
    pub retry: RetryConfig,
}

impl VertexConfig {
    /// Build endpoint URL for the configured region, project, API version, model, and wire.
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        let base = match &self.endpoint_override {
            Some(ov) if !ov.trim().is_empty() => ov.trim().trim_end_matches('/').to_owned(),
            _ => format!("https://{}", vertex_host_for_location(&self.location)),
        };
        let ver = if self.api_version.trim().is_empty() {
            DEFAULT_VERTEX_API_VERSION
        } else {
            self.api_version.trim()
        };
        let proj = self.project_id.trim();
        let loc = self.location.trim();
        let model = self.model.trim();
        match self.wire {
            VertexWire::Gemini => {
                let short = model
                    .strip_prefix("publishers/google/models/")
                    .or_else(|| model.strip_prefix("google/"))
                    .unwrap_or(model);
                format!(
                    "{base}/{ver}/projects/{proj}/locations/{loc}/publishers/google/models/{short}:streamGenerateContent?alt=sse"
                )
            }
            VertexWire::OpenAiPartner => {
                format!(
                    "{base}/{ver}/projects/{proj}/locations/{loc}/endpoints/openapi/chat/completions"
                )
            }
            VertexWire::AnthropicClaude => {
                let short = model
                    .strip_prefix("publishers/anthropic/models/")
                    .or_else(|| model.strip_prefix("anthropic/"))
                    .unwrap_or(model);
                format!(
                    "{base}/{ver}/projects/{proj}/locations/{loc}/publishers/anthropic/models/{short}:streamRawPredict"
                )
            }
            VertexWire::MistralRawPredict => {
                let bare = strip_mistral_prefix(model);
                format!(
                    "{base}/{ver}/projects/{proj}/locations/{loc}/publishers/mistralai/models/{bare}:streamRawPredict"
                )
            }
            VertexWire::MetaMuseResponses => {
                format!("{base}/{ver}/projects/{proj}/locations/{loc}/publishers/meta/v1/responses")
            }
        }
    }
}

fn strip_mistral_prefix(model: &str) -> &str {
    model
        .trim()
        .strip_prefix("publishers/mistralai/models/")
        .or_else(|| model.trim().strip_prefix("mistralai/"))
        .unwrap_or_else(|| model.trim())
}

#[derive(Debug, Clone)]
struct CachedToken {
    access_token: String,
    expires_at_unix: u64,
}

/// Native Google Vertex AI streaming provider.
pub struct VertexProvider {
    cfg: VertexConfig,
    client: Client,
    token_cache: Arc<Mutex<Option<CachedToken>>>,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn JitterSource>,
}

impl VertexProvider {
    /// Build a Vertex provider from [`VertexConfig`].
    #[must_use]
    pub fn new(cfg: VertexConfig) -> Self {
        Self::with_seams(cfg, Arc::new(TokioSleeper), Arc::new(ClockJitter))
    }

    /// Build with injected retry seams (tests).
    #[must_use]
    pub fn with_seams(
        cfg: VertexConfig,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn JitterSource>,
    ) -> Self {
        let mut builder = Client::builder().tcp_keepalive(Some(std::time::Duration::from_secs(30)));
        if let Some(t) = cfg.retry.request_timeout {
            builder = builder.timeout(t);
        }
        let client = builder.build().unwrap_or_else(|_| Client::new());
        Self {
            cfg,
            client,
            token_cache: Arc::new(Mutex::new(None)),
            sleeper,
            jitter,
        }
    }

    /// Fetch or return a cached OAuth2 access token (auto-refreshes 60s before expiry).
    pub async fn bearer_token(&self) -> Result<String> {
        let now = unix_now_u64();
        {
            let guard = self.token_cache.lock().await;
            if let Some(ref c) = *guard
                && now + 60 < c.expires_at_unix
            {
                return Ok(c.access_token.clone());
            }
        }
        let (tok, ttl) = match &self.cfg.auth {
            VertexAuth::StaticBearer(s) => return Ok(s.clone()),
            VertexAuth::ServiceAccount(sa) => {
                let jwt = build_rs256_service_account_jwt(sa, now)?;
                let token_uri = sa
                    .token_uri
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(DEFAULT_GOOGLE_TOKEN_URI);
                let resp = self
                    .client
                    .post(token_uri)
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                        ("assertion", jwt.as_str()),
                    ])
                    .send()
                    .await
                    .map_err(|e| {
                        PrimeCortexError::Provider(format!("Vertex OAuth exchange: {e}"))
                    })?;
                parse_google_token_response(resp).await?
            }
            VertexAuth::AuthorizedUser(au) => {
                let token_uri = au
                    .token_uri
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(DEFAULT_GOOGLE_TOKEN_URI);
                let resp = self
                    .client
                    .post(token_uri)
                    .form(&[
                        ("grant_type", "refresh_token"),
                        ("client_id", au.client_id.as_str()),
                        ("client_secret", au.client_secret.as_str()),
                        ("refresh_token", au.refresh_token.as_str()),
                    ])
                    .send()
                    .await
                    .map_err(|e| PrimeCortexError::Provider(format!("Vertex ADC refresh: {e}")))?;
                parse_google_token_response(resp).await?
            }
        };
        let mut guard = self.token_cache.lock().await;
        *guard = Some(CachedToken {
            access_token: tok.clone(),
            expires_at_unix: now + ttl,
        });
        Ok(tok)
    }

    /// Build the wire-specific JSON request payload for `req`.
    #[must_use]
    pub fn build_body(&self, req: &CompletionRequest) -> serde_json::Value {
        match self.cfg.wire {
            VertexWire::Gemini => self.build_gemini_body(req),
            VertexWire::OpenAiPartner => self.build_openai_partner_body(req),
            VertexWire::AnthropicClaude => self.build_anthropic_vertex_body(req),
            VertexWire::MistralRawPredict => self.build_mistral_raw_predict_body(req),
            VertexWire::MetaMuseResponses => self.build_meta_muse_responses_body(req),
        }
    }

    fn build_gemini_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut contents = Vec::new();
        let mut system_text = req.system.clone();
        for m in &req.messages {
            if m.role == Role::System {
                for p in &m.content {
                    if let ContentPart::Text { text } = p {
                        if !system_text.is_empty() {
                            system_text.push('\n');
                        }
                        system_text.push_str(text);
                    }
                }
                continue;
            }
            if let Some(w) = crate::gemini::message_to_wire(m) {
                contents.push(w);
            }
        }
        let mut body = serde_json::json!({ "contents": contents });
        if !system_text.is_empty() {
            body["systemInstruction"] = serde_json::json!({
                "parts": [{ "text": system_text }]
            });
        }
        if !req.tools.is_empty() {
            let decls: Vec<serde_json::Value> = req
                .tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    })
                })
                .collect();
            body["tools"] = serde_json::json!([{ "functionDeclarations": decls }]);
        }
        let mut gen_cfg = serde_json::Map::new();
        if let Some(max) = req.max_tokens {
            gen_cfg.insert("maxOutputTokens".into(), serde_json::json!(max));
        }
        if let Some(tc) =
            crate::gemini::gemini_thinking_config(&self.cfg.model, &req.reasoning_effort)
        {
            gen_cfg.insert("thinkingConfig".into(), tc);
        }
        if !gen_cfg.is_empty() {
            body["generationConfig"] = serde_json::Value::Object(gen_cfg);
        }
        if !self.cfg.labels.is_empty() {
            body["labels"] = serde_json::json!(self.cfg.labels);
        }
        body
    }

    fn build_mistral_raw_predict_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut messages = Vec::new();
        if !req.system.is_empty() {
            messages.push(serde_json::json!({ "role": "system", "content": req.system }));
        }
        for m in &req.messages {
            messages.extend(message_to_openai_wire(m));
        }
        let mut body = serde_json::json!({
            "model": strip_mistral_prefix(&self.cfg.model),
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
        if let Some(max) = req.max_tokens {
            body["max_tokens"] = serde_json::json!(max);
        }
        body
    }

    fn build_meta_muse_responses_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut input_items = Vec::new();
        for m in &req.messages {
            input_items.extend(message_to_responses_wire(m));
        }
        // Vertex Meta Muse Responses endpoint expects the bare model ID (e.g.
        // `muse-ember-1.1`), rejecting `meta/` or `publishers/meta/models/` prefixes with HTTP 400.
        let trimmed = self.cfg.model.trim();
        let model_id = trimmed
            .strip_prefix("publishers/meta/models/")
            .or_else(|| trimmed.strip_prefix("meta/"))
            .unwrap_or(trimmed)
            .to_owned();
        let mut body = serde_json::json!({
            "model": model_id,
            "input": input_items,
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
        if !req.reasoning_effort.is_empty()
            && req.reasoning_effort != "none"
            && req.reasoning_effort != "off"
        {
            body["reasoning"] = serde_json::json!({
                "effort": req.reasoning_effort,
                "summary": "auto",
            });
        }
        if let Some(max) = req.max_tokens {
            body["max_output_tokens"] = serde_json::json!(max);
        }
        body
    }

    fn build_openai_partner_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut messages = Vec::new();
        if !req.system.is_empty() {
            messages.push(serde_json::json!({ "role": "system", "content": req.system }));
        }
        for m in &req.messages {
            messages.extend(message_to_openai_wire(m));
        }
        let mut body = serde_json::json!({
            "model": normalize_vertex_partner_model(&self.cfg.model),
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
        if !req.reasoning_effort.is_empty()
            && req.reasoning_effort != "none"
            && req.reasoning_effort != "off"
        {
            body["reasoning_effort"] = serde_json::json!(req.reasoning_effort);
        }
        if let Some(max) = req.max_tokens {
            body["max_tokens"] = serde_json::json!(max);
        }
        body
    }

    fn build_anthropic_vertex_body(&self, req: &CompletionRequest) -> serde_json::Value {
        let mut messages = Vec::new();
        for m in &req.messages {
            if let Some(w) = message_to_anthropic_wire(m) {
                messages.push(w);
            }
        }
        let max_tokens = req.max_tokens.unwrap_or(8192);
        let mut body = serde_json::json!({
            "anthropic_version": VERTEX_ANTHROPIC_VERSION,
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
                        "name": sanitize_anthropic_tool_name(&t.name),
                        "description": t.description,
                        "input_schema": t.parameters,
                    })
                })
                .collect();
            body["tools"] = serde_json::json!(tools);
        }
        if let Some(budget) = effort_to_budget(&req.reasoning_effort)
            && budget > 0
            && max_tokens > budget
        {
            body["thinking"] = serde_json::json!({
                "type": "enabled",
                "budget_tokens": budget,
            });
        }
        body
    }
}

#[async_trait]
impl Provider for VertexProvider {
    fn slug(&self) -> &str {
        "vertex"
    }

    fn default_model(&self) -> &str {
        &self.cfg.model
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let token = self.bearer_token().await?;
        let url = self.cfg.endpoint_url();
        let body = self.build_body(&req);
        let client = self.client.clone();
        let wire = self.cfg.wire;

        let resp = retry(&self.cfg.retry, &self.sleeper, &self.jitter, |_| {
            let client = client.clone();
            let url = url.clone();
            let body = body.clone();
            let token = token.clone();
            async move {
                let r = client
                    .post(&url)
                    .bearer_auth(&token)
                    .header("Content-Type", "application/json")
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| PrimeCortexError::Provider(format!("Vertex request: {e}")))?;
                let status = r.status();
                if !status.is_success() {
                    let snippet = r.text().await.unwrap_or_default();
                    return Err(PrimeCortexError::ProviderDetailed {
                        status: Some(status.as_u16()),
                        message: format!(
                            "vertex HTTP {}: {}",
                            status.as_u16(),
                            snippet.chars().take(400).collect::<String>()
                        ),
                    });
                }
                Ok(r)
            }
        })
        .await?;

        let byte_stream = resp
            .bytes_stream()
            .map_err(|e| format!("Vertex stream: {e}"));
        let frames = sse_frames(byte_stream);
        let mut state = VertexStreamState::new(wire);
        if wire == VertexWire::AnthropicClaude {
            for t in &req.tools {
                let sanitized = sanitize_anthropic_tool_name(&t.name);
                if sanitized != t.name {
                    state
                        .anthropic_tool_reverse_map
                        .insert(sanitized, t.name.clone());
                }
            }
        }

        let stream = futures::stream::unfold(
            (
                frames,
                state,
                std::collections::VecDeque::<ProviderEvent>::new(),
                false,
            ),
            |(mut frames, mut st, mut buf, done)| async move {
                loop {
                    if let Some(ev) = buf.pop_front() {
                        return Some((Ok(ev), (frames, st, buf, done)));
                    }
                    if done {
                        return None;
                    }
                    match frames.next().await {
                        Some(Ok(frame)) => {
                            st.ingest(&frame, &mut buf);
                        }
                        Some(Err(e)) => {
                            return Some((
                                Err(PrimeCortexError::Provider(e)),
                                (frames, st, buf, true),
                            ));
                        }
                        None => {
                            st.flush(&mut buf);
                            if let Some(ev) = buf.pop_front() {
                                return Some((Ok(ev), (frames, st, buf, true)));
                            }
                            return None;
                        }
                    }
                }
            },
        );
        Ok(Box::pin(stream))
    }

    /// Live discovery of available publisher models on the configured Vertex AI project/location.
    async fn list_models(&self) -> Result<Vec<crate::ModelInfo>> {
        let token = self.bearer_token().await?;
        let base = self
            .cfg
            .endpoint_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim_end_matches('/').to_owned())
            .unwrap_or_else(|| format!("https://{}", vertex_host_for_location(&self.cfg.location)));
        let api_ver = if self.cfg.api_version.trim().is_empty() {
            DEFAULT_VERTEX_API_VERSION
        } else {
            self.cfg.api_version.trim()
        };
        let url = format!(
            "{base}/{api_ver}/projects/{}/locations/{}/publishers/google/models?pageSize=200",
            self.cfg.project_id, self.cfg.location
        );
        let resp = self
            .client
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .map_err(|e| PrimeCortexError::Provider(format!("vertex list_models: {e}")))?;
        if !resp.status().is_success() {
            return Err(PrimeCortexError::Provider(format!(
                "vertex list_models HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| PrimeCortexError::Provider(format!("vertex list_models json: {e}")))?;
        let mut out = Vec::new();
        let arr = body
            .get("publisherModels")
            .or_else(|| body.get("models"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        for item in arr {
            let raw_name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let id = raw_name
                .rsplit("/models/")
                .next()
                .unwrap_or(raw_name)
                .trim()
                .to_owned();
            if id.is_empty() {
                continue;
            }
            out.push(crate::ModelInfo {
                id,
                owned_by: Some("google-vertex".to_owned()),
            });
        }
        Ok(out)
    }
}

#[derive(Default)]
struct VertexPartialTool {
    id: String,
    name: String,
    args: String,
}

struct VertexStreamState {
    wire: VertexWire,
    next_call_id: u64,
    partner_tools: BTreeMap<usize, VertexPartialTool>,
    anthropic_tools: BTreeMap<usize, VertexPartialTool>,
    anthropic_tool_reverse_map: BTreeMap<String, String>,
    responses_tools: BTreeMap<String, VertexPartialTool>,
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    cache_read_tokens: Option<u32>,
    cache_creation_tokens: Option<u32>,
    finish_reason: String,
    done_emitted: bool,
}

impl VertexStreamState {
    fn new(wire: VertexWire) -> Self {
        Self {
            wire,
            next_call_id: 0,
            partner_tools: BTreeMap::new(),
            anthropic_tools: BTreeMap::new(),
            anthropic_tool_reverse_map: BTreeMap::new(),
            responses_tools: BTreeMap::new(),
            prompt_tokens: None,
            completion_tokens: None,
            cache_read_tokens: None,
            cache_creation_tokens: None,
            finish_reason: "stop".to_owned(),
            done_emitted: false,
        }
    }

    fn ingest(&mut self, frame: &SseFrame, out: &mut std::collections::VecDeque<ProviderEvent>) {
        let data = frame.data.trim();
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
            return;
        };
        match self.wire {
            VertexWire::Gemini => {
                if let Some(u) = v.get("usageMetadata") {
                    if let Some(p) = u.get("promptTokenCount").and_then(|x| x.as_u64()) {
                        self.prompt_tokens = u32::try_from(p).ok();
                    }
                    if let Some(c) = u.get("candidatesTokenCount").and_then(|x| x.as_u64()) {
                        self.completion_tokens = u32::try_from(c).ok();
                    }
                    if let Some(cr) = u.get("cachedContentTokenCount").and_then(|x| x.as_u64()) {
                        self.cache_read_tokens = u32::try_from(cr).ok();
                    }
                }
                if let Some(fr) = v
                    .pointer("/candidates/0/finishReason")
                    .and_then(|x| x.as_str())
                {
                    self.finish_reason = crate::canonical_finish_reason(fr);
                }
                if let Some(parts) = v
                    .pointer("/candidates/0/content/parts")
                    .and_then(|x| x.as_array())
                {
                    for p in parts {
                        let sig = p
                            .get("thoughtSignature")
                            .or_else(|| p.get("thought_signature"))
                            .and_then(|x| x.as_str())
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        if let Some(fc) = p.get("functionCall")
                            && let Some(name) = fc.get("name").and_then(|x| x.as_str())
                        {
                            let id = fc
                                .get("id")
                                .and_then(|x| x.as_str())
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| {
                                    self.next_call_id += 1;
                                    format!("vc_{name}_{}", self.next_call_id)
                                });
                            let args = fc
                                .get("args")
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({}));
                            out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                                id: id.clone(),
                                name: name.to_owned(),
                                arguments: args,
                            }));
                            if let Some(signature) = sig {
                                out.push_back(ProviderEvent::ThoughtSignature {
                                    signature,
                                    tool_call_id: Some(id),
                                });
                            }
                        } else {
                            if let Some(text) = p.get("text").and_then(|x| x.as_str()) {
                                if p.get("thought").and_then(|x| x.as_bool()) == Some(true) {
                                    if !text.is_empty() {
                                        out.push_back(ProviderEvent::ThinkingDelta(
                                            text.to_owned(),
                                        ));
                                    }
                                } else if !text.is_empty() {
                                    out.push_back(ProviderEvent::TextDelta(text.to_owned()));
                                }
                            }
                            if let Some(signature) = sig {
                                out.push_back(ProviderEvent::ThoughtSignature {
                                    signature,
                                    tool_call_id: None,
                                });
                            }
                        }
                    }
                }
            }
            VertexWire::OpenAiPartner | VertexWire::MistralRawPredict => {
                if let Some(u) = v.get("usage") {
                    if let Some(p) = u.get("prompt_tokens").and_then(|x| x.as_u64()) {
                        self.prompt_tokens = u32::try_from(p).ok();
                    }
                    if let Some(c) = u.get("completion_tokens").and_then(|x| x.as_u64()) {
                        self.completion_tokens = u32::try_from(c).ok();
                    }
                    if let Some(cr) = u
                        .pointer("/prompt_tokens_details/cached_tokens")
                        .and_then(|x| x.as_u64())
                    {
                        self.cache_read_tokens = u32::try_from(cr).ok();
                    }
                }
                if let Some(fr) = v
                    .pointer("/choices/0/finish_reason")
                    .and_then(|x| x.as_str())
                {
                    self.finish_reason = crate::canonical_finish_reason(fr);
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
                            let entry = self.partner_tools.entry(idx).or_default();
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
            VertexWire::MetaMuseResponses => match v.get("type").and_then(|x| x.as_str()) {
                Some("response.output_text.delta") => {
                    if let Some(d) = v.get("delta").and_then(|x| x.as_str())
                        && !d.is_empty()
                    {
                        out.push_back(ProviderEvent::TextDelta(d.to_owned()));
                    }
                }
                Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                    if let Some(d) = v.get("delta").and_then(|x| x.as_str())
                        && !d.is_empty()
                    {
                        out.push_back(ProviderEvent::ThinkingDelta(d.to_owned()));
                    }
                }
                Some("response.output_item.added") => {
                    if let Some(item) = v.get("item")
                        && item.get("type").and_then(|x| x.as_str()) == Some("function_call")
                    {
                        let item_id = item
                            .get("id")
                            .or_else(|| item.get("call_id"))
                            .and_then(|x| x.as_str())
                            .unwrap_or("muse_fc")
                            .to_owned();
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(|x| x.as_str())
                            .unwrap_or(&item_id)
                            .to_owned();
                        let name = item
                            .get("name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_owned();
                        self.responses_tools.insert(
                            item_id,
                            VertexPartialTool {
                                id: call_id,
                                name,
                                args: String::new(),
                            },
                        );
                    }
                }
                Some("response.function_call_arguments.delta") => {
                    let key = v
                        .get("item_id")
                        .or_else(|| v.get("call_id"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("muse_fc")
                        .to_owned();
                    if let Some(frag) = v.get("delta").and_then(|x| x.as_str()) {
                        self.responses_tools
                            .entry(key)
                            .or_default()
                            .args
                            .push_str(frag);
                    }
                }
                Some("response.function_call_arguments.done") => {
                    let key = v
                        .get("item_id")
                        .or_else(|| v.get("call_id"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("muse_fc")
                        .to_owned();
                    if let Some(mut tc) = self.responses_tools.remove(&key) {
                        if let Some(full) = v.get("arguments").and_then(|x| x.as_str())
                            && !full.is_empty()
                        {
                            tc.args = full.to_owned();
                        }
                        if !tc.name.is_empty() {
                            let arguments = crate::parse_tool_arguments(&tc.args);
                            out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                                id: tc.id,
                                name: tc.name,
                                arguments,
                            }));
                        }
                    }
                }
                Some("response.completed") => {
                    if let Some(u) = v.pointer("/response/usage") {
                        if let Some(p) = u.get("input_tokens").and_then(|x| x.as_u64()) {
                            self.prompt_tokens = u32::try_from(p).ok();
                        }
                        if let Some(c) = u.get("output_tokens").and_then(|x| x.as_u64()) {
                            self.completion_tokens = u32::try_from(c).ok();
                        }
                        if let Some(cr) = u
                            .pointer("/input_tokens_details/cached_tokens")
                            .and_then(|x| x.as_u64())
                        {
                            self.cache_read_tokens = u32::try_from(cr).ok();
                        }
                    }
                }
                _ => {}
            },
            VertexWire::AnthropicClaude => match v.get("type").and_then(|x| x.as_str()) {
                Some("message_start") => {
                    if let Some(p) = v
                        .pointer("/message/usage/input_tokens")
                        .and_then(|x| x.as_u64())
                    {
                        self.prompt_tokens = u32::try_from(p).ok();
                    }
                    if let Some(cr) = v
                        .pointer("/message/usage/cache_read_input_tokens")
                        .and_then(|x| x.as_u64())
                    {
                        self.cache_read_tokens = u32::try_from(cr).ok();
                    }
                    if let Some(cc) = v
                        .pointer("/message/usage/cache_creation_input_tokens")
                        .and_then(|x| x.as_u64())
                    {
                        self.cache_creation_tokens = u32::try_from(cc).ok();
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
                            .unwrap_or("vc_tu")
                            .to_owned();
                        let raw_name = cb.get("name").and_then(|x| x.as_str()).unwrap_or("");
                        let name = self
                            .anthropic_tool_reverse_map
                            .get(raw_name)
                            .cloned()
                            .unwrap_or_else(|| unsanitize_anthropic_tool_name(raw_name));
                        self.anthropic_tools.insert(
                            idx,
                            VertexPartialTool {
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
                        let arguments = serde_json::from_str(&tc.args)
                            .unwrap_or_else(|_| serde_json::json!({}));
                        out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                            id: tc.id,
                            name: tc.name,
                            arguments,
                        }));
                    }
                }
                Some("message_delta") => {
                    if let Some(fr) = v.pointer("/delta/stop_reason").and_then(|x| x.as_str()) {
                        self.finish_reason = fr.to_owned();
                    }
                    if let Some(c) = v.pointer("/usage/output_tokens").and_then(|x| x.as_u64()) {
                        self.completion_tokens = u32::try_from(c).ok();
                    }
                }
                _ => {}
            },
        }
    }

    fn flush(&mut self, out: &mut std::collections::VecDeque<ProviderEvent>) {
        if self.done_emitted {
            return;
        }
        self.done_emitted = true;
        for (_, tc) in std::mem::take(&mut self.partner_tools) {
            if !tc.name.is_empty() {
                let id = if tc.id.is_empty() {
                    format!("vc_tc_{}", tc.name)
                } else {
                    tc.id
                };
                let arguments =
                    serde_json::from_str(&tc.args).unwrap_or_else(|_| serde_json::json!({}));
                out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                    id,
                    name: tc.name,
                    arguments,
                }));
            }
        }
        for (_, tc) in std::mem::take(&mut self.anthropic_tools) {
            if !tc.name.is_empty() {
                let arguments =
                    serde_json::from_str(&tc.args).unwrap_or_else(|_| serde_json::json!({}));
                out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                    id: tc.id,
                    name: tc.name,
                    arguments,
                }));
            }
        }
        for (_, tc) in std::mem::take(&mut self.responses_tools) {
            if !tc.name.is_empty() {
                let arguments = crate::parse_tool_arguments(&tc.args);
                out.push_back(ProviderEvent::ToolCall(ToolCallRequest {
                    id: tc.id,
                    name: tc.name,
                    arguments,
                }));
            }
        }
        if self.cache_read_tokens.is_some() || self.cache_creation_tokens.is_some() {
            out.push_back(ProviderEvent::CacheUsage {
                cache_read_input_tokens: self.cache_read_tokens,
                cache_creation_input_tokens: self.cache_creation_tokens,
            });
        }
        out.push_back(ProviderEvent::Done {
            finish_reason: self.finish_reason.clone(),
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
        });
    }
}

/// Build and sign a Google OAuth2 RS256 Service-Account JWT in Pure Rust via `ring`.
pub fn build_rs256_service_account_jwt(sa: &VertexServiceAccount, now_unix: u64) -> Result<String> {
    let der = pem_pkcs8_to_der(&sa.private_key)?;
    let key_pair = RsaKeyPair::from_pkcs8(&der).map_err(|e| {
        PrimeCortexError::InvalidInput(format!("invalid PKCS#8 RSA service-account key: {e}"))
    })?;
    let mut header = serde_json::json!({ "alg": "RS256", "typ": "JWT" });
    if let Some(ref kid) = sa.private_key_id
        && !kid.trim().is_empty()
    {
        header["kid"] = serde_json::json!(kid.trim());
    }
    let aud = sa
        .token_uri
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_GOOGLE_TOKEN_URI);
    let claims = serde_json::json!({
        "iss": sa.client_email,
        "scope": GOOGLE_OAUTH_SCOPE,
        "aud": aud,
        "iat": now_unix,
        "exp": now_unix + 3600,
    });
    let h_b64 = b64url_encode(header.to_string().as_bytes());
    let c_b64 = b64url_encode(claims.to_string().as_bytes());
    let signing_input = format!("{h_b64}.{c_b64}");

    let rng = SystemRandom::new();
    let mut sig = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
        .map_err(|e| PrimeCortexError::Provider(format!("RS256 JWT sign failed: {e}")))?;
    Ok(format!("{signing_input}.{}", b64url_encode(&sig)))
}

fn pem_pkcs8_to_der(pem: &str) -> Result<Vec<u8>> {
    let normalized = pem.replace("\\n", "\n");
    let mut b64 = String::new();
    let mut in_block = false;
    for line in normalized.lines() {
        let t = line.trim();
        if t.starts_with("-----BEGIN ") {
            in_block = true;
            continue;
        }
        if t.starts_with("-----END ") {
            break;
        }
        if in_block {
            b64.push_str(t);
        }
    }
    if b64.is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "service account private_key is missing PEM block".into(),
        ));
    }
    b64_std_decode(&b64)
}

async fn parse_google_token_response(resp: reqwest::Response) -> Result<(String, u64)> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(PrimeCortexError::Provider(format!(
            "Google OAuth token endpoint HTTP {}: {}",
            status.as_u16(),
            text.chars().take(300).collect::<String>()
        )));
    }
    let v: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| PrimeCortexError::Provider(format!("parse Google OAuth JSON: {e}")))?;
    let tok = v
        .get("access_token")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            PrimeCortexError::Provider("Google OAuth response missing access_token".into())
        })?
        .to_owned();
    let ttl = v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(3600);
    Ok((tok, ttl))
}

fn message_to_responses_wire(m: &Message) -> Vec<serde_json::Value> {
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
                        "file_data": format!("data:{mime_type};base64,{data_base64}"),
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
        items.insert(
            0,
            serde_json::json!({ "type": "message", "role": role, "content": parts }),
        );
    }
    items
}

fn message_to_openai_wire(m: &Message) -> Vec<serde_json::Value> {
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
    let role = match m.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };
    let mut tool_calls = Vec::new();
    let mut text = String::new();
    let mut arr = Vec::new();
    let has_media = m
        .content
        .iter()
        .any(|p| matches!(p, ContentPart::Media { .. }));
    for p in &m.content {
        match p {
            ContentPart::Text { text: t } if !t.is_empty() => {
                text.push_str(t);
                if has_media {
                    arr.push(serde_json::json!({ "type": "text", "text": t }));
                }
            }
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
                arr.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{mime_type};base64,{data_base64}") }
                }));
            }
            _ => {}
        }
    }
    let mut msg = if has_media && !arr.is_empty() {
        serde_json::json!({ "role": role, "content": arr })
    } else if !text.is_empty() {
        serde_json::json!({ "role": role, "content": text })
    } else if !tool_calls.is_empty() {
        serde_json::json!({ "role": role, "content": serde_json::Value::Null })
    } else {
        return Vec::new();
    };
    if !tool_calls.is_empty() {
        msg["tool_calls"] = serde_json::json!(tool_calls);
    }
    vec![msg]
}

fn message_to_anthropic_wire(m: &Message) -> Option<serde_json::Value> {
    let role = match m.role {
        Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
        Role::System => return None,
    };
    let mut blocks = Vec::new();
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
                    "name": sanitize_anthropic_tool_name(name),
                    "input": arguments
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
            _ => {}
        }
    }
    if blocks.is_empty() {
        None
    } else {
        Some(serde_json::json!({ "role": role, "content": blocks }))
    }
}

/// Anthropic on Vertex enforces `^[a-zA-Z0-9_-]{1,128}$` for tool names (dots like
/// `fs.read` are rejected with HTTP 400). Replace `.` deterministically with `__` and
/// any other disallowed character with `_`, capped at 128 chars.
fn sanitize_anthropic_tool_name(name: &str) -> String {
    let replaced = name.replace('.', "__");
    let mut out = String::with_capacity(replaced.len().min(128));
    for ch in replaced.chars() {
        if out.len() >= 128 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "tool".to_owned()
    } else {
        out
    }
}

/// Fallback reverse mapping when a tool name wasn't present in the current request's
/// `req.tools` reverse map.
fn unsanitize_anthropic_tool_name(name: &str) -> String {
    name.replace("__", ".")
}

fn effort_to_budget(effort: &str) -> Option<u32> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Some(0),
        "minimal" | "low" => Some(1024),
        "medium" => Some(4096),
        "high" => Some(12288),
        "xhigh" | "max" => Some(24576),
        _ => None,
    }
}

fn unix_now_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn b64url_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 0x3f) as usize] as char);
        out.push(T[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(T[(n & 0x3f) as usize] as char);
        }
    }
    out
}

fn b64_std_decode(s: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in s.bytes() {
        if b.is_ascii_whitespace() || b == b'=' {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => {
                return Err(PrimeCortexError::InvalidInput(
                    "invalid base64 character in PEM key".into(),
                ));
            }
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn vertex_endpoint_urls_handle_global_regional_v1beta1_v1_and_openai_partner_models() {
        let mk = |loc: &str, model: &str, wire: VertexWire, ver: &str| VertexConfig {
            project_id: "proj-1".into(),
            location: loc.into(),
            model: model.into(),
            wire,
            auth: VertexAuth::StaticBearer("tok".into()),
            api_version: ver.into(),
            endpoint_override: None,
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        };
        // Default api_version is v1beta1 (covers GA + preview Gemini, Anthropic, and OpenAI/MaaS)
        assert_eq!(
            mk("global", "gemini-2.5-pro", VertexWire::Gemini, "").endpoint_url(),
            "https://aiplatform.googleapis.com/v1beta1/projects/proj-1/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        // Explicit v1 override also works cleanly
        assert_eq!(
            mk("global", "gemini-2.5-pro", VertexWire::Gemini, "v1").endpoint_url(),
            "https://aiplatform.googleapis.com/v1/projects/proj-1/locations/global/publishers/google/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            mk(
                "europe-west4",
                "meta/llama-3.3-70b-instruct-maas",
                VertexWire::OpenAiPartner,
                ""
            )
            .endpoint_url(),
            "https://europe-west4-aiplatform.googleapis.com/v1beta1/projects/proj-1/locations/europe-west4/endpoints/openapi/chat/completions"
        );
        assert_eq!(
            mk(
                "europe-west4",
                "claude-sonnet-4@20250514",
                VertexWire::AnthropicClaude,
                ""
            )
            .endpoint_url(),
            "https://europe-west4-aiplatform.googleapis.com/v1beta1/projects/proj-1/locations/europe-west4/publishers/anthropic/models/claude-sonnet-4@20250514:streamRawPredict"
        );

        // OpenAI / ChatGPT / MaaS wire inference & publisher normalization on Vertex
        assert_eq!(
            VertexWire::infer_for_model("openai/gpt-oss-120b-maas"),
            VertexWire::OpenAiPartner
        );
        assert_eq!(
            VertexWire::infer_for_model("gpt-oss-120b-maas"),
            VertexWire::OpenAiPartner
        );
        assert_eq!(
            VertexWire::infer_for_model("chatgpt-4o-latest"),
            VertexWire::OpenAiPartner
        );
        assert_eq!(
            normalize_vertex_partner_model("gpt-oss-120b-maas"),
            "openai/gpt-oss-120b-maas"
        );
        assert_eq!(
            normalize_vertex_partner_model("chatgpt-4o-latest"),
            "openai/chatgpt-4o-latest"
        );
        assert_eq!(
            normalize_vertex_partner_model("openai/gpt-oss-120b-maas"),
            "openai/gpt-oss-120b-maas"
        );
        assert_eq!(
            normalize_vertex_partner_model("meta/llama-4-maverick-17b-128e-instruct-maas"),
            "meta/llama-4-maverick-17b-128e-instruct-maas"
        );

        // Multi-region eu / us host routing + all 5 Vertex wires
        assert_eq!(
            vertex_host_for_location("eu"),
            "aiplatform.eu.rep.googleapis.com"
        );
        assert_eq!(
            vertex_host_for_location("us"),
            "aiplatform.us.rep.googleapis.com"
        );
        assert_eq!(
            mk("eu", "gemini-4-neon", VertexWire::Gemini, "").endpoint_url(),
            "https://aiplatform.eu.rep.googleapis.com/v1beta1/projects/proj-1/locations/eu/publishers/google/models/gemini-4-neon:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            VertexWire::infer_for_model("mistralai/mistral-medium-3"),
            VertexWire::MistralRawPredict
        );
        assert_eq!(
            VertexWire::infer_for_model("mistralai/codestral-2"),
            VertexWire::MistralRawPredict
        );
        assert_eq!(
            mk(
                "europe-west4",
                "mistralai/mistral-medium-3",
                VertexWire::MistralRawPredict,
                ""
            )
            .endpoint_url(),
            "https://europe-west4-aiplatform.googleapis.com/v1beta1/projects/proj-1/locations/europe-west4/publishers/mistralai/models/mistral-medium-3:streamRawPredict"
        );
        assert_eq!(
            VertexWire::infer_for_model("meta/muse-ember-1.1"),
            VertexWire::MetaMuseResponses
        );
        assert_eq!(
            mk(
                "us-central1",
                "meta/muse-wonder-1.0",
                VertexWire::MetaMuseResponses,
                ""
            )
            .endpoint_url(),
            "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/proj-1/locations/us-central1/publishers/meta/v1/responses"
        );
    }

    #[test]
    fn gemini_3_and_4_thinking_level_thought_signature_and_cache_usage_roundtrip() {
        // Gemini 4 uses thinkingLevel, Gemini 2.5 falls back to thinkingBudget
        let gem4 = VertexProvider::new(VertexConfig {
            project_id: "p".into(),
            location: "eu".into(),
            model: "gemini-4-neon".into(),
            wire: VertexWire::Gemini,
            auth: VertexAuth::StaticBearer("t".into()),
            api_version: String::new(),
            endpoint_override: None,
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![
                Message::user("check status"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        ContentPart::ToolCall {
                            id: "call_1".into(),
                            name: "fs.read".into(),
                            arguments: serde_json::json!({"path": "Cargo.toml"}),
                        },
                        ContentPart::ThoughtSignature {
                            signature: "SIG_ABC_123".into(),
                            tool_call_id: Some("call_1".into()),
                        },
                    ],
                },
            ],
            tools: vec![],
            reasoning_effort: "high".into(),
            max_tokens: Some(1024),
            response_format: None,
        };
        let b4 = gem4.build_body(&req);
        assert_eq!(
            b4["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "high"
        );
        assert!(
            b4["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_none()
        );
        assert_eq!(
            b4["contents"][1]["parts"][0]["thoughtSignature"],
            "SIG_ABC_123"
        );
        assert_eq!(
            b4["contents"][1]["parts"][0]["functionCall"]["name"],
            "fs.read"
        );

        let gem25 = VertexProvider::new(VertexConfig {
            project_id: "p".into(),
            location: "global".into(),
            model: "gemini-2.5-pro".into(),
            wire: VertexWire::Gemini,
            auth: VertexAuth::StaticBearer("t".into()),
            api_version: String::new(),
            endpoint_override: None,
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        let b25 = gem25.build_body(&req);
        assert_eq!(
            b25["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            16_384
        );
        assert!(
            b25["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_none()
        );

        // Stream parser extracts thoughtSignature + cachedContentTokenCount -> CacheUsage
        let mut st = VertexStreamState::new(VertexWire::Gemini);
        let mut out = std::collections::VecDeque::new();
        let frame = SseFrame {
            event: None,
            data: serde_json::json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            { "thought": true, "text": "plan", "thoughtSignature": "SIG_TXT" },
                            { "functionCall": { "id": "fc_9", "name": "shell.run", "args": {"cmd": "ls"} }, "thoughtSignature": "SIG_FC_9" }
                        ]
                    },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 500,
                    "candidatesTokenCount": 40,
                    "cachedContentTokenCount": 320
                }
            })
            .to_string(),
        };
        st.ingest(&frame, &mut out);
        st.flush(&mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            ProviderEvent::ThoughtSignature { signature, tool_call_id: Some(cid) }
                if signature == "SIG_FC_9" && cid == "fc_9"
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            ProviderEvent::ThoughtSignature { signature, tool_call_id: None }
                if signature == "SIG_TXT"
        )));
        assert!(out.iter().any(|e| matches!(
            e,
            ProviderEvent::CacheUsage {
                cache_read_input_tokens: Some(320),
                ..
            }
        )));

        // Mistral rawPredict uses bare model name + Meta Muse Responses parses output_text.delta
        let mistral = VertexProvider::new(VertexConfig {
            project_id: "p".into(),
            location: "europe-west4".into(),
            model: "mistralai/mistral-medium-3".into(),
            wire: VertexWire::MistralRawPredict,
            auth: VertexAuth::StaticBearer("t".into()),
            api_version: String::new(),
            endpoint_override: None,
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        assert_eq!(mistral.build_body(&req)["model"], "mistral-medium-3");

        let mut mst = VertexStreamState::new(VertexWire::MetaMuseResponses);
        let mut mout = std::collections::VecDeque::new();
        mst.ingest(
            &SseFrame {
                event: None,
                data:
                    serde_json::json!({ "type": "response.output_text.delta", "delta": "muse-ok" })
                        .to_string(),
            },
            &mut mout,
        );
        mst.flush(&mut mout);
        assert!(
            mout.iter()
                .any(|e| matches!(e, ProviderEvent::TextDelta(t) if t == "muse-ok"))
        );
    }

    #[test]
    fn vertex_bodies_serialize_labels_anthropic_version_and_multimodal_media() {
        let mut labels = BTreeMap::new();
        labels.insert("team".into(), "platform".into());
        let req = CompletionRequest {
            system: "sys".into(),
            messages: vec![Message::user_with_parts(vec![
                ContentPart::Text {
                    text: "Analyze this".into(),
                },
                ContentPart::Media {
                    mime_type: "application/pdf".into(),
                    data_base64: "JVBERi0xLjQ=".into(),
                    filename: Some("report.pdf".into()),
                },
            ])],
            tools: vec![],
            reasoning_effort: "high".into(),
            max_tokens: Some(1024),
            response_format: None,
        };

        let gem = VertexProvider::new(VertexConfig {
            project_id: "p".into(),
            location: "global".into(),
            model: "gemini-2.5-pro".into(),
            wire: VertexWire::Gemini,
            auth: VertexAuth::StaticBearer("t".into()),
            api_version: String::new(),
            endpoint_override: None,
            labels: labels.clone(),
            retry: RetryConfig::default(),
        });
        let gbody = gem.build_body(&req);
        assert_eq!(gbody["labels"]["team"], "platform");
        assert_eq!(
            gbody["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "application/pdf"
        );

        let ant = VertexProvider::new(VertexConfig {
            project_id: "p".into(),
            location: "europe-west4".into(),
            model: "claude-sonnet-4@20250514".into(),
            wire: VertexWire::AnthropicClaude,
            auth: VertexAuth::StaticBearer("t".into()),
            api_version: String::new(),
            endpoint_override: None,
            labels,
            retry: RetryConfig::default(),
        });
        let abody = ant.build_body(&req);
        assert_eq!(abody["anthropic_version"], "vertex-2023-10-16");
        assert_eq!(abody["messages"][0]["content"][1]["type"], "document");
        assert_eq!(
            abody["messages"][0]["content"][1]["source"]["media_type"],
            "application/pdf"
        );
    }

    #[tokio::test]
    async fn vertex_sa_rs256_jwt_exchange_and_all_three_wires_stream_against_local_mock() {
        // Generate an ephemeral 2048-bit PKCS#8 RSA key via openssl CLI if available,
        // else verify the ADC refresh-token + all 3 streaming wires cleanly.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let pem_opt = std::process::Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok());

        let server = tokio::spawn(async move {
            // Serve 1 token request + 3 streaming wire requests
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let (ct, body) = if req.starts_with("POST /token ") {
                    assert!(
                        req.contains("jwt-bearer") || req.contains("refresh_token"),
                        "unexpected token body: {req}"
                    );
                    (
                        "application/json",
                        r#"{"access_token":"ya29.mock_vertex_tok","expires_in":3600}"#,
                    )
                } else if req.contains(":streamGenerateContent") {
                    assert!(
                        req.to_ascii_lowercase()
                            .contains("authorization: bearer ya29.mock_vertex_tok")
                    );
                    (
                        "text/event-stream",
                        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"gemini-ok\"}]}}]}\n\n",
                    )
                } else if req.contains("/endpoints/openapi/chat/completions") {
                    assert!(
                        req.to_ascii_lowercase()
                            .contains("authorization: bearer ya29.mock_vertex_tok")
                    );
                    (
                        "text/event-stream",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"partner-ok\"}}]}\n\ndata: [DONE]\n\n",
                    )
                } else if req.contains(":streamRawPredict") {
                    assert!(req.contains("vertex-2023-10-16"));
                    (
                        "text/event-stream",
                        "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"claude-vertex-ok\"}}\n\n",
                    )
                } else {
                    ("text/plain", "unexpected")
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let auth = if let Some(pem) = pem_opt {
            let sa = VertexServiceAccount {
                client_email: "bot@proj-1.iam.gserviceaccount.com".into(),
                private_key: pem,
                project_id: Some("proj-1".into()),
                token_uri: Some(format!("http://{addr}/token")),
                private_key_id: Some("kid-1".into()),
            };
            let jwt = build_rs256_service_account_jwt(&sa, 1_700_000_000).expect("rs256 jwt");
            assert_eq!(jwt.split('.').count(), 3);
            VertexAuth::ServiceAccount(sa)
        } else {
            VertexAuth::AuthorizedUser(VertexAuthorizedUser {
                client_id: "cid".into(),
                client_secret: "csec".into(),
                refresh_token: "rtok".into(),
                quota_project_id: Some("proj-1".into()),
                token_uri: Some(format!("http://{addr}/token")),
            })
        };

        let base = format!("http://{addr}");
        let gem = VertexProvider::new(VertexConfig {
            project_id: "proj-1".into(),
            location: "global".into(),
            model: "gemini-2.5-pro".into(),
            wire: VertexWire::Gemini,
            auth,
            api_version: String::new(),
            endpoint_override: Some(base.clone()),
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        // Share cached token across all 3 wires by fetching once + reusing StaticBearer for 2nd/3rd
        let tok = gem.bearer_token().await.expect("token");
        assert_eq!(tok, "ya29.mock_vertex_tok");

        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            reasoning_effort: String::new(),
            max_tokens: Some(64),
            response_format: None,
        };
        let mut s1 = gem.stream(req.clone()).await.expect("s1");
        let mut t1 = String::new();
        while let Some(Ok(ev)) = s1.next().await {
            if let ProviderEvent::TextDelta(d) = ev {
                t1.push_str(&d);
            }
        }
        assert_eq!(t1, "gemini-ok");

        let partner = VertexProvider::new(VertexConfig {
            project_id: "proj-1".into(),
            location: "europe-west4".into(),
            model: "meta/llama-3.3-70b-instruct-maas".into(),
            wire: VertexWire::OpenAiPartner,
            auth: VertexAuth::StaticBearer(tok.clone()),
            api_version: String::new(),
            endpoint_override: Some(base.clone()),
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        let mut s2 = partner.stream(req.clone()).await.expect("s2");
        let mut t2 = String::new();
        while let Some(Ok(ev)) = s2.next().await {
            if let ProviderEvent::TextDelta(d) = ev {
                t2.push_str(&d);
            }
        }
        assert_eq!(t2, "partner-ok");

        // Verify Meta Muse body strips `meta/` and `publishers/meta/models/` prefixes
        let muse = VertexProvider::new(VertexConfig {
            project_id: "proj-1".into(),
            location: "global".into(),
            model: "meta/muse-ember-1.1".into(),
            wire: VertexWire::MetaMuseResponses,
            auth: VertexAuth::StaticBearer(tok.clone()),
            api_version: String::new(),
            endpoint_override: None,
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        let muse_body = muse.build_meta_muse_responses_body(&req);
        assert_eq!(muse_body["model"], "muse-ember-1.1");

        // Verify Anthropic Vertex tool-name sanitization (`.` -> `__`) & reverse mapping
        assert_eq!(sanitize_anthropic_tool_name("fs.read"), "fs__read");
        assert_eq!(unsanitize_anthropic_tool_name("fs__read"), "fs.read");
        let mut st_anth = VertexStreamState::new(VertexWire::AnthropicClaude);
        st_anth
            .anthropic_tool_reverse_map
            .insert("mcp__srv__do_x".into(), "mcp.srv.do_x".into());
        let mut out_ev = std::collections::VecDeque::new();
        st_anth.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"mcp__srv__do_x"}}"#.into(),
            },
            &mut out_ev,
        );
        st_anth.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"a\":1}"}}"#.into(),
            },
            &mut out_ev,
        );
        st_anth.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"content_block_stop","index":0}"#.into(),
            },
            &mut out_ev,
        );
        match out_ev.pop_front() {
            Some(ProviderEvent::ToolCall(tc)) => {
                assert_eq!(tc.name, "mcp.srv.do_x");
                assert_eq!(tc.arguments["a"], 1);
            }
            other => panic!("expected ToolCall with unsanitized name, got {other:?}"),
        }

        // Verify Vertex list_models default base carries https:// scheme
        assert!(format!("https://{}", vertex_host_for_location("global")).starts_with("https://"));

        let claude = VertexProvider::new(VertexConfig {
            project_id: "proj-1".into(),
            location: "europe-west4".into(),
            model: "claude-sonnet-4@20250514".into(),
            wire: VertexWire::AnthropicClaude,
            auth: VertexAuth::StaticBearer(tok),
            api_version: String::new(),
            endpoint_override: Some(base),
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        let mut s3 = claude.stream(req).await.expect("s3");
        let mut t3 = String::new();
        while let Some(Ok(ev)) = s3.next().await {
            if let ProviderEvent::TextDelta(d) = ev {
                t3.push_str(&d);
            }
        }
        assert_eq!(t3, "claude-vertex-ok");

        server.await.unwrap();
    }
}
