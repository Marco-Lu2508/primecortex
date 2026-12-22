//! Native Pure-Rust Google Vertex AI provider (zero `gcloud` dependency).
//!
//! Supports:
//! - Direct Service-Account JSON authentication via RS256 JWT (`ring` PKCS#8 RSA signing)
//!   with automatic OAuth2 token exchange, in-memory caching, and refresh 60s before expiry.
//! - Application Default Credentials (ADC) via `GOOGLE_APPLICATION_CREDENTIALS` or
//!   `~/.config/gcloud/application_default_credentials.json` (both `service_account` and
//!   `authorized_user` refresh-token flows).
//! - All Vertex AI wires ([`VertexWire`]):
//!   1. `Gemini` (`streamGenerateContent?alt=sse` — native images, PDFs, audio & video)
//!   2. `OpenAiPartner` (`/endpoints/openapi/chat/completions`)
//!   3. `AnthropicClaude` (`streamRawPredict` with `anthropic_version: "vertex-2023-10-16"`)
//!   4. `MistralRawPredict` and 5. `MetaMuseResponses` (Responses-shaped)
//! - Per-model region (`global` -> `aiplatform.googleapis.com` or regional e.g. `europe-west4` ->
//!   `europe-west4-aiplatform.googleapis.com`) and optional request `labels`.

use crate::base64url_encode as b64url_encode;
use crate::effort::{
    anthropic_effort, anthropic_thinking, anthropic_uses_adaptive_thinking, openai_effort,
    parse_effort, responses_effort,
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
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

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
            Self::MetaMuseResponses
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
#[derive(Clone, Serialize, Deserialize)]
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
#[derive(Clone, Serialize, Deserialize)]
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
#[derive(Clone)]
pub enum VertexAuth {
    /// Service Account JSON signed locally via RS256 JWT (`ring`).
    ServiceAccount(VertexServiceAccount),
    /// ADC `authorized_user` refresh-token credentials.
    AuthorizedUser(VertexAuthorizedUser),
    /// Pre-issued static bearer token (tests or external token manager).
    StaticBearer(String),
    /// Malformed stored credential (e.g. truncated service-account
    /// JSON, PROV-17): using it fails loudly at first use instead
    /// of sending the raw credential material as a bearer token.
    Broken(String),
}

impl std::fmt::Debug for VertexServiceAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VertexServiceAccount")
            .field("client_email", &self.client_email)
            .field("private_key", &crate::redacted_debug(&self.private_key))
            .field("project_id", &self.project_id)
            .field("token_uri", &self.token_uri)
            .field("private_key_id", &self.private_key_id)
            .finish()
    }
}

impl std::fmt::Debug for VertexAuthorizedUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VertexAuthorizedUser")
            .field("client_id", &self.client_id)
            .field("client_secret", &crate::redacted_debug(&self.client_secret))
            .field("refresh_token", &crate::redacted_debug(&self.refresh_token))
            .field("quota_project_id", &self.quota_project_id)
            .field("token_uri", &self.token_uri)
            .finish()
    }
}

impl std::fmt::Debug for VertexAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ServiceAccount(sa) => f.debug_tuple("ServiceAccount").field(sa).finish(),
            Self::AuthorizedUser(au) => f.debug_tuple("AuthorizedUser").field(au).finish(),
            Self::StaticBearer(token) => f
                .debug_tuple("StaticBearer")
                .field(&crate::redacted_debug(token))
                .finish(),
            Self::Broken(msg) => f
                .debug_tuple("Broken")
                .field(&crate::redacted_debug(msg))
                .finish(),
        }
    }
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

    /// Resolve a stored catalog key into auth (PROV-17): a
    /// `{`-prefixed key is service-account JSON and a `.json` path
    /// to an existing file is a credentials file — parse failures
    /// yield [`Self::Broken`] (loud error at first use), NEVER the
    /// raw credential string as a static bearer. Any other
    /// non-empty key is a static bearer; empty stays empty bearer
    /// (the ADC branch lives in the catalog builder).
    #[must_use]
    pub fn from_stored_key(key: &str) -> (Self, Option<String>) {
        let trimmed = key.trim();
        if trimmed.starts_with('{') {
            match Self::from_json_str(trimmed) {
                Ok(pair) => pair,
                Err(e) => (
                    Self::Broken(format!(
                        "stored Vertex credential is not valid service-account JSON: {e}"
                    )),
                    None,
                ),
            }
        } else if trimmed.ends_with(".json") && Path::new(trimmed).is_file() {
            match Self::from_file(trimmed) {
                Ok(pair) => pair,
                Err(e) => (
                    Self::Broken(format!(
                        "stored Vertex credential file {trimmed} is invalid: {e}"
                    )),
                    None,
                ),
            }
        } else {
            (Self::StaticBearer(trimmed.to_owned()), None)
        }
    }
}

/// Configuration for [`VertexProvider`].
#[derive(Clone)]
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

#[derive(Clone)]
pub(crate) struct CachedToken {
    pub(crate) access_token: String,
    pub(crate) expires_at_unix: u64,
}

impl std::fmt::Debug for VertexConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VertexConfig")
            .field("project_id", &self.project_id)
            .field("location", &self.location)
            .field("model", &self.model)
            .field("wire", &self.wire)
            .field("auth", &self.auth)
            .field("api_version", &self.api_version)
            .field("endpoint_override", &self.endpoint_override)
            .field("labels", &self.labels)
            .field("retry", &self.retry)
            .finish()
    }
}

impl std::fmt::Debug for CachedToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedToken")
            .field("access_token", &crate::redacted_debug(&self.access_token))
            .field("expires_at_unix", &self.expires_at_unix)
            .finish()
    }
}

/// Native Google Vertex AI streaming provider.
pub struct VertexProvider {
    cfg: VertexConfig,
    client: ClientSlot,
    token_cache: Arc<crate::vertex_token_cache::VertexTokenCache>,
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
        Self::with_seams_and_token_cache(
            cfg,
            sleeper,
            jitter,
            crate::vertex_token_cache::VertexTokenCache::shared(),
        )
    }

    /// Build with an explicit token cache (D17: tests inject an
    /// isolated cache; production shares the process-wide one
    /// keyed by credential fingerprint).
    #[must_use]
    pub fn with_seams_and_token_cache(
        cfg: VertexConfig,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn JitterSource>,
        token_cache: Arc<crate::vertex_token_cache::VertexTokenCache>,
    ) -> Self {
        let client = ClientSlot::from_retry_config(&cfg.retry);
        Self {
            cfg,
            client,
            token_cache,
            sleeper,
            jitter,
        }
    }

    /// Fetch or return a cached OAuth2 access token (auto-refreshes
    /// 60s before expiry). The cache is process-shared and keyed
    /// by credential fingerprint (D17): the per-fingerprint fetch
    /// lock is held across the fetch, so concurrent instances with
    /// the same credentials queue on the one lock and every waiter
    /// re-checks the cache after acquiring it.
    pub async fn bearer_token(&self) -> Result<String> {
        if let VertexAuth::StaticBearer(s) = &self.cfg.auth {
            return Ok(s.clone());
        }
        let now = unix_now_u64();
        let fingerprint = crate::vertex_token_cache::credential_fingerprint(&self.cfg.auth);
        let fetch_lock = self.token_cache.fetch_lock(&fingerprint).await;
        let _fetch_guard = fetch_lock.lock().await;
        if let Some(tok) = self.token_cache.cached(&fingerprint, now).await {
            return Ok(tok);
        }
        let client = self.client.client()?.clone();
        // PROV-6/D5: fetch is time-bounded below (send + capped
        // body) so an unresponsive token endpoint cannot hang
        // every waiter queued on the cache lock.
        let fetch = async {
            match &self.cfg.auth {
                VertexAuth::StaticBearer(s) => Ok((s.clone(), 3600u64)),
                VertexAuth::ServiceAccount(sa) => {
                    let jwt = build_rs256_service_account_jwt(sa, now)?;
                    let token_uri = sa
                        .token_uri
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(DEFAULT_GOOGLE_TOKEN_URI);
                    let resp = client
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
                    parse_google_token_response(resp).await
                }
                VertexAuth::AuthorizedUser(au) => {
                    let token_uri = au
                        .token_uri
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(DEFAULT_GOOGLE_TOKEN_URI);
                    let resp = client
                        .post(token_uri)
                        .form(&[
                            ("grant_type", "refresh_token"),
                            ("client_id", au.client_id.as_str()),
                            ("client_secret", au.client_secret.as_str()),
                            ("refresh_token", au.refresh_token.as_str()),
                        ])
                        .send()
                        .await
                        .map_err(|e| {
                            PrimeCortexError::Provider(format!("Vertex ADC refresh: {e}"))
                        })?;
                    parse_google_token_response(resp).await
                }
                VertexAuth::Broken(msg) => Err(PrimeCortexError::InvalidInput(msg.clone())),
            }
        };
        let (tok, ttl) = tokio::time::timeout(std::time::Duration::from_secs(30), fetch)
            .await
            .map_err(|_| {
                PrimeCortexError::Provider("Vertex OAuth token fetch timed out".into())
            })??;
        self.token_cache
            .store(
                &fingerprint,
                CachedToken {
                    access_token: tok.clone(),
                    expires_at_unix: now + ttl,
                },
            )
            .await;
        Ok(tok)
    }

    /// Drop the cached token so the next [`Self::bearer_token`]
    /// call fetches a fresh one (used after a 401, D17).
    pub async fn invalidate_cached_token(&self) {
        let fingerprint = crate::vertex_token_cache::credential_fingerprint(&self.cfg.auth);
        self.token_cache.invalidate(&fingerprint).await;
    }

    /// One Vertex HTTP attempt: fetch token (cached under one
    /// lock), send, and on a 401 invalidate + refresh ONCE with a
    /// fresh token before giving up (D17). Non-2xx maps to
    /// [`ProviderHttpError`] so `Retry-After` survives to the
    /// retry loop (D6).
    async fn post_once(
        &self,
        url: &str,
        body: &serde_json::Value,
    ) -> std::result::Result<reqwest::Response, ProviderHttpError> {
        let client = self
            .client
            .clone_client()
            .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
        for refresh_round in 0..2 {
            let token = self
                .bearer_token()
                .await
                .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
            crate::check_env_outbound_policy("google-vertex", url)
                .map_err(|e| ProviderHttpError::new(None, e.to_string()))?;
            let send = client
                .post(url)
                .bearer_auth(&token)
                .header("Content-Type", "application/json")
                .json(body)
                .send();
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
                message: format!("Vertex request: {e}"),
                retry_after: None,
            })?;
            if resp.status().is_success() {
                return Ok(resp);
            }
            let is_401 = resp.status() == reqwest::StatusCode::UNAUTHORIZED;
            if is_401 && refresh_round == 0 && !matches!(self.cfg.auth, VertexAuth::StaticBearer(_))
            {
                self.invalidate_cached_token().await;
                continue;
            }
            return Err(status_error_internal(resp, "vertex").await);
        }
        Err(ProviderHttpError::new(
            Some(401),
            "vertex returned 401 after token refresh",
        ))
    }

    /// Build the wire-specific JSON request payload for `req`.
    /// Unknown reasoning-effort words error (D4).
    pub fn build_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        match self.cfg.wire {
            VertexWire::Gemini => self.build_gemini_body(req),
            VertexWire::OpenAiPartner => self.build_openai_partner_body(req),
            VertexWire::AnthropicClaude => self.build_anthropic_vertex_body(req),
            VertexWire::MistralRawPredict => self.build_mistral_raw_predict_body(req),
            VertexWire::MetaMuseResponses => self.build_meta_muse_responses_body(req),
        }
    }

    fn build_gemini_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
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
            let decls = crate::gemini_schema::function_declarations(&req.tools);
            body["tools"] = serde_json::json!([{ "functionDeclarations": decls }]);
        }
        let mut gen_cfg = serde_json::Map::new();
        if let Some(max) = req.max_tokens {
            gen_cfg.insert("maxOutputTokens".into(), serde_json::json!(max));
        }
        if let Some(tc) =
            crate::gemini::gemini_thinking_config(&self.cfg.model, &req.reasoning_effort)?
        {
            gen_cfg.insert("thinkingConfig".into(), tc);
        }
        if !gen_cfg.is_empty() {
            body["generationConfig"] = serde_json::Value::Object(gen_cfg);
        }
        if !self.cfg.labels.is_empty() {
            body["labels"] = serde_json::json!(self.cfg.labels);
        }
        Ok(body)
    }

    fn build_mistral_raw_predict_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        // This wire has no effort field; validate the word so an
        // unknown effort still errors honestly (D4).
        let _ = parse_effort(&req.reasoning_effort)?;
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
        Ok(body)
    }

    fn build_meta_muse_responses_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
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
        if let Some(level) = parse_effort(&req.reasoning_effort)? {
            // Vertex `MetaMuseResponses` (e.g. `meta/muse-ember-1.1`) natively
            // accepts `"max"` reasoning effort (higher reasoning token ceiling
            // than `"xhigh"`).
            let effort = if level == crate::effort::EffortLevel::Max {
                "max"
            } else {
                responses_effort(level)
            };
            body["reasoning"] = serde_json::json!({
                "effort": effort,
                "summary": "auto",
            });
        }
        if let Some(max) = req.max_tokens {
            body["max_output_tokens"] = serde_json::json!(max);
        }
        Ok(body)
    }

    fn build_openai_partner_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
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
        if let Some(level) = parse_effort(&req.reasoning_effort)? {
            body["reasoning_effort"] = serde_json::json!(openai_effort(level));
        }
        if let Some(max) = req.max_tokens {
            body["max_tokens"] = serde_json::json!(max);
        }
        Ok(body)
    }

    fn build_anthropic_vertex_body(&self, req: &CompletionRequest) -> Result<serde_json::Value> {
        let mut messages = Vec::new();
        for m in &req.messages {
            if let Some(w) = message_to_anthropic_wire(m) {
                messages.push(w);
            }
        }
        // D1/D4: shared anthropic table; max raised/clamped so
        // max_tokens > budget_tokens always.
        let effort = parse_effort(&req.reasoning_effort)?;
        let use_adaptive = anthropic_uses_adaptive_thinking(&self.cfg.model);
        let thinking = if use_adaptive {
            None
        } else {
            effort.and_then(|level| anthropic_thinking(level, req.max_tokens, 8192))
        };
        let max_tokens =
            thinking.map_or_else(|| req.max_tokens.unwrap_or(8192), |(max, _budget)| max);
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
        mut req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let url = self.cfg.endpoint_url();
        // Gemini accepts dots; the Claude wire maps names itself.
        let names = (!matches!(
            self.cfg.wire,
            VertexWire::Gemini | VertexWire::AnthropicClaude
        ))
        .then(|| crate::wire_names::WireNames::apply(&mut req));
        let body = self.build_body(&req)?;
        let wire = self.cfg.wire;

        let mut state = VertexStreamState::new(wire);
        if wire == VertexWire::AnthropicClaude {
            // PROV-19: sanitization is lossy; two distinct tool
            // names mapping to one wire name would dispatch the
            // model's call to the wrong tool. Refuse up front.
            let mut seen: BTreeMap<String, String> = BTreeMap::new();
            for t in &req.tools {
                let sanitized = sanitize_anthropic_tool_name(&t.name);
                if let Some(prev) = seen.insert(sanitized.clone(), t.name.clone())
                    && prev != t.name
                {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "vertex anthropic tool name collision: {prev:?} and {:?} \
                         both sanitize to {sanitized:?}",
                        t.name
                    )));
                }
                if sanitized != t.name {
                    state
                        .anthropic_tool_reverse_map
                        .insert(sanitized, t.name.clone());
                }
            }
        }

        let resp = retry_http(&self.cfg.retry, &self.sleeper, &self.jitter, |_attempt| {
            let url = url.clone();
            let body = body.clone();
            async move { self.post_once(&url, &body).await }
        })
        .await?;

        let byte_stream = resp
            .bytes_stream()
            .map_err(|e| format!("Vertex stream: {e}"));
        let frames = sse_frames(with_idle_timeout(byte_stream, self.cfg.retry.idle_timeout));

        let stream = futures::stream::unfold(
            (
                frames,
                state,
                std::collections::VecDeque::<ProviderEvent>::new(),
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
                        Some(Ok(frame)) => {
                            st.ingest(&frame, &mut buf);
                        }
                        Some(Err(e)) => {
                            // PROV-8: a transport error after the
                            // terminal event must not discard the
                            // assembled tools/usage — flush into the
                            // queue, then surface the error after it.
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
        let stream: Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> = Box::pin(stream);
        Ok(match names {
            Some(names) => names.decode(stream),
            None => stream,
        })
    }

    /// Live discovery of available publisher models on Vertex AI Model Garden.
    /// Uses `/v1beta1/publishers/google/models` (the project/location-scoped path
    /// returns HTTP 404 on Google Vertex Model Garden).
    async fn list_models(&self) -> Result<Vec<crate::ModelInfo>> {
        self.discover_models(&[]).await
    }
}

/// Publishers whose models Model Garden lists next to Google's own.
/// Partner models it does not list come from `known` (models.dev).
const LISTED_PARTNERS: [&str; 4] = ["anthropic", "mistralai", "xai", "meta"];
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Same model under its different spellings (`anthropic/claude-x`,
/// `claude-x@default`, `publishers/anthropic/models/claude-x`).
fn model_key(id: &str) -> String {
    let bare = id.trim().rsplit('/').next().unwrap_or_default();
    bare.split('@')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

impl VertexProvider {
    fn api_base(&self) -> String {
        self.cfg
            .endpoint_override
            .as_deref()
            .map(|s| s.trim().trim_end_matches('/'))
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("https://{}", vertex_host_for_location(&self.cfg.location)))
    }

    /// Every model this project can call from its location: Google's own,
    /// the listed partners and `known` ids, minus those Vertex does not
    /// serve there.
    pub async fn discover_models(&self, known: &[String]) -> Result<Vec<crate::ModelInfo>> {
        let token = self.bearer_token().await?;
        let client = self.client.clone_client()?;
        let google = self.list_publisher(&client, &token, "google").await?;
        let partners = futures::future::join_all(
            LISTED_PARTNERS.map(|publisher| self.list_publisher(&client, &token, publisher)),
        )
        .await;
        let listed = google
            .into_iter()
            .chain(
                LISTED_PARTNERS
                    .iter()
                    .zip(partners)
                    .flat_map(|(publisher, ids)| {
                        ids.unwrap_or_default()
                            .into_iter()
                            .map(move |id| format!("{publisher}/{id}"))
                    }),
            );
        let mut seen = std::collections::HashSet::new();
        let ids: Vec<String> = known
            .iter()
            .cloned()
            .chain(listed)
            .filter(|id| seen.insert(model_key(id)))
            .collect();
        Ok(self
            .reachable_models(&client, &token, ids)
            .await
            .into_iter()
            .map(|id| crate::ModelInfo {
                id,
                owned_by: Some("google-vertex".to_owned()),
            })
            .collect())
    }

    /// Bare model names of one publisher.
    async fn list_publisher(
        &self,
        client: &reqwest::Client,
        token: &str,
        publisher: &str,
    ) -> Result<Vec<String>> {
        let base = self.api_base();
        let mut out = Vec::new();
        // D19: follow nextPageToken pagination (bounded).
        let mut page_token: Option<String> = None;
        for _page in 0..20 {
            let mut url = format!("{base}/v1beta1/publishers/{publisher}/models?pageSize=200");
            if let Some(token) = &page_token {
                url.push_str("&pageToken=");
                url.push_str(&crate::bedrock::percent_encode_path_segment(token));
            }
            let mut req = client.get(&url).bearer_auth(token);
            if !self.cfg.project_id.trim().is_empty() {
                req = req.header("x-goog-user-project", self.cfg.project_id.trim());
            }
            // PROV-6: time-bounded, size-capped page fetch.
            let page_timeout = self
                .cfg
                .retry
                .request_timeout
                .unwrap_or(std::time::Duration::from_secs(30));
            let fetch = async {
                let resp = req
                    .send()
                    .await
                    .map_err(|e| PrimeCortexError::Provider(format!("vertex list_models: {e}")))?;
                if !resp.status().is_success() {
                    return Err(PrimeCortexError::Provider(format!(
                        "vertex list_models HTTP {}",
                        resp.status().as_u16()
                    )));
                }
                crate::http_client::read_json_capped::<serde_json::Value>(resp)
                    .await
                    .map_err(|e| {
                        PrimeCortexError::Provider(format!("vertex list_models json: {e}"))
                    })
            };
            let body: serde_json::Value = match tokio::time::timeout(page_timeout, fetch).await {
                Ok(r) => r?,
                Err(_) => {
                    return Err(PrimeCortexError::Provider(
                        "vertex list_models timed out".into(),
                    ));
                }
            };
            let models = body
                .get("publisherModels")
                .or_else(|| body.get("models"))
                .and_then(|v| v.as_array());
            for item in models.into_iter().flatten() {
                let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let id = name.rsplit("/models/").next().unwrap_or(name).trim();
                if !id.is_empty() {
                    out.push(id.to_owned());
                }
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

    /// Request that Vertex refuses before generating anything, sent to the
    /// URL a chat with `model` would use. The model lookup happens first,
    /// so a model that is not served here answers 404. The metadata of a
    /// model cannot tell: it exists for models no location serves, and is
    /// missing for some that work.
    fn probe_request(&self, model: &str) -> (String, serde_json::Value) {
        let wire = VertexWire::infer_for_model(model);
        let url = VertexConfig {
            model: model.to_owned(),
            wire,
            ..self.cfg.clone()
        }
        .endpoint_url();
        let body = match wire {
            VertexWire::Gemini | VertexWire::AnthropicClaude | VertexWire::MistralRawPredict => {
                serde_json::json!({})
            }
            VertexWire::OpenAiPartner => serde_json::json!({
                "model": normalize_vertex_partner_model(model),
                "messages": [],
                "max_tokens": -1,
            }),
            VertexWire::MetaMuseResponses => serde_json::json!({
                "model": model.trim().rsplit('/').next().unwrap_or_default(),
                "input": [],
                "max_output_tokens": -1,
            }),
        };
        (url, body)
    }

    /// Drop the ids that answer 404. Any other answer, a timeout or a
    /// network error keeps the id, and so does a 404 for every single one
    /// (then the project or location is wrong, not the models).
    async fn reachable_models(
        &self,
        client: &reqwest::Client,
        token: &str,
        ids: Vec<String>,
    ) -> Vec<String> {
        use futures::StreamExt as _;
        if self.cfg.project_id.trim().is_empty() {
            return ids;
        }
        let mut checks = Vec::with_capacity(ids.len());
        for id in &ids {
            let (url, body) = self.probe_request(id);
            let request = client.post(url).bearer_auth(token).json(&body).send();
            checks.push(async move {
                match tokio::time::timeout(PROBE_TIMEOUT, request).await {
                    Ok(Ok(resp)) => resp.status().as_u16() != 404,
                    _ => true,
                }
            });
        }
        let keep: Vec<bool> = futures::stream::iter(checks).buffered(8).collect().await;
        if !keep.contains(&true) {
            return ids;
        }
        ids.into_iter()
            .zip(keep)
            .filter_map(|(id, keep)| keep.then_some(id))
            .collect()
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
    reasoning_tokens: Option<u32>,
    finish_reason: String,
    /// An explicit wire finish value was seen (vs the `"stop"`
    /// default a bare `message_stop` must never fabricate, D2).
    finish_reason_known: bool,
    done_emitted: bool,
    /// A wire terminal event was seen (finishReason / finish_reason /
    /// message_delta / response.completed / [DONE]). `Done` is only
    /// emitted after one (D2) — EOF alone never fabricates a stop.
    terminal_seen: bool,
    /// Stream terminator seen ([DONE] / message_stop /
    /// response.completed|incomplete): prompt flush is settled
    /// even when usage was never reported (PROV-8).
    saw_done_marker: bool,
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
            reasoning_tokens: None,
            finish_reason: "stop".to_owned(),
            finish_reason_known: false,
            done_emitted: false,
            terminal_seen: false,
            saw_done_marker: false,
        }
    }

    /// Flush promptly once the turn is terminal AND its usage is
    /// known (or the stream terminator was seen) — a server that
    /// then holds the connection open with keepalives must not
    /// withhold tools/Done until EOF or the idle timeout (PROV-8).
    fn maybe_flush(&mut self, out: &mut std::collections::VecDeque<ProviderEvent>) {
        if self.done_emitted || !self.terminal_seen {
            return;
        }
        if self.saw_done_marker
            || (self.prompt_tokens.is_some() && self.completion_tokens.is_some())
        {
            self.flush(out);
        }
    }

    fn ingest(&mut self, frame: &SseFrame, out: &mut std::collections::VecDeque<ProviderEvent>) {
        let data = frame.data.trim();
        if data.is_empty() {
            return;
        }
        if data == "[DONE]" {
            // Terminal marker on chat-style wires (D2).
            self.terminal_seen = true;
            self.saw_done_marker = true;
            self.maybe_flush(out);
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
                        // D10: completion includes thought tokens.
                        let thoughts = u
                            .get("thoughtsTokenCount")
                            .and_then(|x| x.as_u64())
                            .unwrap_or(0);
                        self.completion_tokens = u32::try_from(c.saturating_add(thoughts)).ok();
                        if thoughts > 0 {
                            self.reasoning_tokens =
                                u32::try_from(thoughts).ok().or(self.reasoning_tokens);
                        }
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
                    self.finish_reason_known = true;
                    self.terminal_seen = true;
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
                Some("response.completed" | "response.incomplete") => {
                    // PROV-18: incomplete (e.g. max_output_tokens cut)
                    // is terminal too — its usage must not be lost.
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
                        if let Some(cr) = u
                            .pointer("/input_tokens_details/cached_tokens")
                            .and_then(|x| x.as_u64())
                        {
                            self.cache_read_tokens = u32::try_from(cr).ok();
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
                        // D2: canonicalise raw Anthropic stop words.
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
                    // D2 residual: a bare message_stop with no prior
                    // message_delta stop_reason must not fabricate
                    // Done{stop}; terminal only with a known finish.
                    if self.finish_reason_known {
                        self.terminal_seen = true;
                    }
                }
                _ => {}
            },
        }
        self.maybe_flush(out);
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
        // D2: no terminal event seen -> no Done. EOF alone must
        // never fabricate `Done{stop}`; callers treat a stream
        // ending without Done as not cleanly finished.
        if self.terminal_seen {
            // PROV-10: on Gemini-shaped wires prompt_tokens
            // INCLUDES the cached subset (also emitted as
            // CacheUsage above); normalize to the uncached subset.
            // The Anthropic wire's input_tokens already excludes
            // cache read/creation (disjoint), so it passes through.
            let prompt_tokens = match self.wire {
                VertexWire::AnthropicClaude => self.prompt_tokens,
                _ => self
                    .prompt_tokens
                    .map(|p| p.saturating_sub(self.cache_read_tokens.unwrap_or(0))),
            };
            if let Some(reasoning_tokens) = self.reasoning_tokens {
                out.push_back(ProviderEvent::ReasoningUsage {
                    reasoning_tokens: Some(reasoning_tokens),
                });
            }
            out.push_back(ProviderEvent::Done {
                finish_reason: self.finish_reason.clone(),
                prompt_tokens,
                completion_tokens: self.completion_tokens,
            });
        }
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
    // PROV-6: capped body read instead of `resp.text()` unbounded.
    let bytes =
        crate::http_client::read_body_capped(resp, crate::http_client::MAX_SINGLE_BODY_BYTES)
            .await?;
    let text = String::from_utf8_lossy(&bytes);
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
    // Signed-thinking replay (D9): indices awaiting a signature.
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
                // Skip empty signatures and any tool-call-bound signatures (e.g.
                // Gemini `functionCall` thoughtSignatures). Never fabricate a
                // standalone empty `thinking` block for an unpaired foreign
                // signature when switching providers mid-session (HTTP 400).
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

fn unix_now_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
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
        let b4 = gem4.build_body(&req).expect("body");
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
        let b25 = gem25.build_body(&req).expect("body");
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
        assert_eq!(
            mistral.build_body(&req).expect("body")["model"],
            "mistral-medium-3"
        );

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
        let gbody = gem.build_body(&req).expect("body");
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
        let abody = ant.build_body(&req).expect("body");
        assert_eq!(abody["anthropic_version"], "vertex-2023-10-16");
        assert_eq!(abody["messages"][0]["content"][1]["type"], "document");
        assert_eq!(
            abody["messages"][0]["content"][1]["source"]["media_type"],
            "application/pdf"
        );
    }

    /// Answers like Vertex does: listings per publisher, and 404 for a
    /// chat request to a model that is not served from this location.
    async fn fake_vertex(missing: &'static [&'static str]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 16384];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = req.lines().next().unwrap_or_default();
                let names: &[&str] = if line.contains("/publishers/google/models?") {
                    &["gemini-3.5-flash", "gemini-2.5-pro"]
                } else if line.contains("/publishers/anthropic/models?") {
                    &["claude-opus-5-6", "claude-opus-4-8"]
                } else if line.contains("/publishers/mistralai/models?") {
                    &["mistral-medium-3"]
                } else {
                    &[]
                };
                let models: Vec<_> = names
                    .iter()
                    .map(|n| serde_json::json!({ "name": format!("publishers/p/models/{n}") }))
                    .collect();
                let (status, body) = if line.starts_with("GET") {
                    let body = serde_json::json!({ "publisherModels": models });
                    ("200 OK", body.to_string())
                } else if missing.iter().any(|m| req.contains(m)) {
                    ("404 Not Found", "{}".to_owned())
                } else {
                    ("400 Bad Request", "{}".to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    fn discovery_provider(base: &str, project: &str) -> VertexProvider {
        VertexProvider::new(VertexConfig {
            project_id: project.into(),
            location: "global".into(),
            model: "gemini-3.5-flash".into(),
            wire: VertexWire::Gemini,
            auth: VertexAuth::StaticBearer("tok".into()),
            api_version: DEFAULT_VERTEX_API_VERSION.into(),
            endpoint_override: Some(base.to_owned()),
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        })
    }

    #[tokio::test]
    async fn discovery_lists_partners_and_drops_models_not_served_here() {
        let base = fake_vertex(&["mistral-medium-3", "claude-opus-4-8", "muse-gone"]).await;
        let known = [
            "claude-opus-5-6@default",
            "meta/muse-ember-1.1",
            "meta/muse-gone",
        ]
        .map(ToOwned::to_owned);
        let ids = |models: Vec<crate::ModelInfo>| -> Vec<String> {
            models.into_iter().map(|m| m.id).collect()
        };
        let found = discovery_provider(&base, "proj-1")
            .discover_models(&known)
            .await
            .unwrap();
        assert_eq!(
            ids(found),
            [
                "claude-opus-5-6@default",
                "meta/muse-ember-1.1",
                "gemini-3.5-flash",
                "gemini-2.5-pro",
            ],
            "one spelling per model, order kept, unreachable ones gone"
        );
        // Without a project no chat URL exists: nothing can be judged.
        let found = discovery_provider(&base, "")
            .discover_models(&[])
            .await
            .unwrap();
        assert_eq!(found.len(), 5);
    }

    #[tokio::test]
    async fn a_failing_check_never_empties_the_list() {
        let base = fake_vertex(&["models/", "\"model\""]).await;
        let found = discovery_provider(&base, "proj-1")
            .discover_models(&[])
            .await
            .unwrap();
        assert_eq!(found.len(), 5, "404 for everything means wrong location");
        let offline = discovery_provider("http://127.0.0.1:9", "proj-1");
        let ids = vec!["mistralai/mistral-medium-3".to_owned()];
        let client = reqwest::Client::new();
        assert_eq!(
            offline.reachable_models(&client, "tok", ids.clone()).await,
            ids
        );
    }

    #[test]
    fn a_check_can_never_generate_text() {
        let p = discovery_provider("https://h", "p1");
        for model in ["gemini-4-neon", "claude-opus-5-6", "mistralai/codestral-2"] {
            assert_eq!(p.probe_request(model).1, serde_json::json!({}), "{model}");
        }
        let (url, body) = p.probe_request("xai/grok-4.7");
        assert!(url.ends_with("/endpoints/openapi/chat/completions"));
        assert_eq!(body["max_tokens"], -1);
        assert_eq!(body["messages"], serde_json::json!([]));
        let (url, body) = p.probe_request("meta/muse-ember-1.1");
        assert!(url.ends_with("/publishers/meta/v1/responses"));
        assert_eq!(body["model"], "muse-ember-1.1");
        assert_eq!(body["max_output_tokens"], -1);
    }

    #[test]
    fn claude_thinking_is_readable_and_counted() {
        let mut p = discovery_provider("https://h", "p1");
        p.cfg.model = "claude-opus-5-6".into();
        p.cfg.wire = VertexWire::AnthropicClaude;
        let body = p
            .build_body(&CompletionRequest {
                system: String::new(),
                messages: vec![],
                tools: vec![],
                reasoning_effort: "max".into(),
                max_tokens: None,
                response_format: None,
            })
            .unwrap();
        // Without `display` Claude 4.7 and later send empty thinking blocks.
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(body["output_config"]["effort"], "max");
        let mut st = VertexStreamState::new(VertexWire::AnthropicClaude);
        let mut out = std::collections::VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":30,"output_tokens_details":{"thinking_tokens":21}}}"#.to_owned(),
            },
            &mut out,
        );
        st.flush(&mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            ProviderEvent::ReasoningUsage {
                reasoning_tokens: Some(21)
            }
        )));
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
        let muse_body = muse.build_meta_muse_responses_body(&req).expect("body");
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

    #[test]
    fn eof_without_terminal_event_emits_no_done() {
        // D2 regression: a Gemini stream that ends mid-flight must
        // NOT fabricate Done{stop}.
        let mut st = VertexStreamState::new(VertexWire::Gemini);
        let mut out = std::collections::VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}"#.to_owned(),
            },
            &mut out,
        );
        st.flush(&mut out);
        assert!(
            out.iter().any(|e| matches!(e, ProviderEvent::TextDelta(_))),
            "text still delivered: {out:?}"
        );
        assert!(
            !out.iter().any(|e| matches!(e, ProviderEvent::Done { .. })),
            "no Done without a terminal event: {out:?}"
        );
    }

    #[test]
    fn malformed_tool_args_are_marked_not_empty_object() {
        // D8 regression: truncated JSON args surface the
        // malformed marker, never a dispatched `{}`.
        let mut st = VertexStreamState::new(VertexWire::AnthropicClaude);
        let mut out = std::collections::VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"fs.read"}}"#
                    .to_owned(),
            },
            &mut out,
        );
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#
                    .to_owned(),
            },
            &mut out,
        );
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"content_block_stop","index":0}"#.to_owned(),
            },
            &mut out,
        );
        let call = out.iter().find_map(|e| match e {
            ProviderEvent::ToolCall(c) => Some(c.clone()),
            _ => None,
        });
        let call = call.expect("tool call");
        assert_eq!(
            crate::malformed_arguments_detail(&call.arguments).as_deref(),
            Some("{\"path\":")
        );
    }

    #[test]
    fn anthropic_finish_reason_is_canonicalized() {
        // D2 regression: raw `end_turn` becomes canonical `stop`.
        let mut st = VertexStreamState::new(VertexWire::AnthropicClaude);
        let mut out = std::collections::VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#
                    .to_owned(),
            },
            &mut out,
        );
        st.flush(&mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            ProviderEvent::Done { finish_reason, .. } if finish_reason == "stop"
        )));
    }

    #[test]
    fn terminal_with_usage_flushes_promptly_without_eof() {
        // PROV-8 regression: finish+usage frame emits Done from
        // ingest alone (no flush/EOF call needed).
        let mut st = VertexStreamState::new(VertexWire::Gemini);
        let mut out = std::collections::VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":500,"candidatesTokenCount":40,"cachedContentTokenCount":320}}"#
                    .to_owned(),
            },
            &mut out,
        );
        assert!(
            out.iter().any(|e| matches!(
                e,
                ProviderEvent::Done {
                    prompt_tokens: Some(180),
                    completion_tokens: Some(40),
                    ..
                }
            )),
            "prompt flush with normalized prompt (500-320): {out:?}"
        );
    }

    #[test]
    fn response_incomplete_is_terminal_with_usage() {
        // PROV-18 regression.
        let mut st = VertexStreamState::new(VertexWire::MetaMuseResponses);
        let mut out = std::collections::VecDeque::new();
        st.ingest(
            &SseFrame {
                event: None,
                data: r#"{"type":"response.incomplete","response":{"status":"incomplete","usage":{"input_tokens":11,"output_tokens":7}}}"#
                    .to_owned(),
            },
            &mut out,
        );
        assert!(out.iter().any(|e| matches!(
            e,
            ProviderEvent::Done { finish_reason, prompt_tokens: Some(11), completion_tokens: Some(7) }
            if finish_reason == "incomplete"
        )), "incomplete must settle Done with usage: {out:?}");
    }

    #[test]
    fn bare_message_stop_without_delta_emits_no_done() {
        // D2 residual regression (Vertex Anthropic wire).
        let mut st = VertexStreamState::new(VertexWire::AnthropicClaude);
        let mut out = std::collections::VecDeque::new();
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
            "bare message_stop must not fabricate Done{{stop}}: {out:?}"
        );
    }

    #[tokio::test]
    async fn colliding_sanitized_tool_names_are_refused_before_post() {
        // PROV-19 regression: a.b and a__b both sanitize to a__b.
        let p = VertexProvider::new(VertexConfig {
            project_id: "p".into(),
            location: "europe-west4".into(),
            model: "claude-sonnet-4@20250514".into(),
            wire: VertexWire::AnthropicClaude,
            auth: VertexAuth::StaticBearer("t".into()),
            api_version: String::new(),
            endpoint_override: Some("http://127.0.0.1:9".into()),
            labels: BTreeMap::new(),
            retry: RetryConfig {
                max_attempts: 1,
                ..RetryConfig::default()
            },
        });
        let tool = |name: &str| primecortex_types::ToolDefinition {
            name: name.to_owned(),
            description: "d".into(),
            parameters: serde_json::json!({ "type": "object" }),
            requires_approval: false,
            mutates: false,
        };
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: vec![tool("a.b"), tool("a__b")],
            reasoning_effort: "high".into(),
            max_tokens: None,
            response_format: None,
        };
        let err = match p.stream(req).await {
            Ok(_) => panic!("collision must refuse"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("collision"), "got: {err}");
    }

    #[tokio::test]
    async fn malformed_sa_json_never_becomes_a_bearer_token() {
        // PROV-17 regression: truncated SA JSON must fail loudly,
        // never be sent as `Authorization: Bearer <whole JSON>`.
        let secret = "PROV17-SECRET-KEY-MATERIAL";
        let raw = format!(
            "{{\"type\":\"service_account\",\"client_email\":\"svc@example.com\",\"private_key\":\"{secret}\""
        );
        let (auth, _proj) = VertexAuth::from_stored_key(&raw);
        assert!(
            matches!(auth, VertexAuth::Broken(_)),
            "malformed JSON must resolve to Broken, got {auth:?}"
        );
        assert!(
            !format!("{auth:?}").contains(secret),
            "Debug must not leak credential material"
        );
        let p = VertexProvider::new(VertexConfig {
            project_id: "p".into(),
            location: "global".into(),
            model: "gemini-2.5-pro".into(),
            wire: VertexWire::Gemini,
            auth,
            api_version: String::new(),
            endpoint_override: None,
            labels: BTreeMap::new(),
            retry: RetryConfig::default(),
        });
        let err = match p.bearer_token().await {
            Ok(_) => panic!("Broken auth must fail at first use"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(msg.contains("not valid service-account JSON"), "got: {msg}");
        assert!(!msg.contains(secret), "error must not echo the credential");
        // A plain (non-JSON-shaped) key still works as a bearer.
        let (ok_auth, _) = VertexAuth::from_stored_key("plain-token");
        assert!(matches!(ok_auth, VertexAuth::StaticBearer(ref t) if t == "plain-token"));
    }

    #[test]
    fn debug_output_redacts_vertex_secrets() {
        // D13 regression: private key / refresh token / bearer
        // token never appear in Debug output.
        let sa = VertexServiceAccount {
            client_email: "svc@example.com".into(),
            private_key: "PRIVATE-KEY-SECRET-1".into(),
            project_id: Some("p".into()),
            token_uri: None,
            private_key_id: None,
        };
        let dbg = format!("{:?}", VertexAuth::ServiceAccount(sa));
        assert!(!dbg.contains("PRIVATE-KEY-SECRET-1"), "{dbg}");
        let au = VertexAuthorizedUser {
            client_id: "cid".into(),
            client_secret: "CLIENT-SECRET-2".into(),
            refresh_token: "REFRESH-SECRET-3".into(),
            quota_project_id: None,
            token_uri: None,
        };
        let dbg = format!("{:?}", VertexAuth::AuthorizedUser(au));
        assert!(!dbg.contains("CLIENT-SECRET-2"), "{dbg}");
        assert!(!dbg.contains("REFRESH-SECRET-3"), "{dbg}");
        let dbg = format!("{:?}", VertexAuth::StaticBearer("BEARER-SECRET-4".into()));
        assert!(!dbg.contains("BEARER-SECRET-4"), "{dbg}");
    }
}
