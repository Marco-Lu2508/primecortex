//! Role-based provider routing (Blueprint §2.4).
//!
//! A config maps each [`ModelRole`] (planner, worker, reviewer, compactor,
//! embedder) to a provider slug + model id, with an ordered fallback chain.
//! The worker default uses `anthropic/claude-sonnet-4` (reasoning `max`)
//! over the OpenAI-compatible chat wire; every other role honestly
//! defaults to the worker route until configured otherwise — no fake
//! capability claims.
//!
//! Fallback semantics: [`RoutingTable::resolve`] returns the primary route
//! plus its fallbacks; [`RoutingTable::route_chain`] also appends the worker
//! route at the end (unless already present) so a misconfigured role still
//! lands somewhere real instead of failing loudly on typos.
//!
//! [`ProviderRegistry`] builds concrete [`Provider`]s from a table and hands
//! callers a `dyn Provider` per role. Building a route never touches the
//! network; building costs only happen when the provider is used.

use crate::anthropic::AnthropicProvider;
use crate::bedrock::{BedrockConfig, BedrockProvider};
use crate::fake::FakeProvider;
use crate::gemini::{GeminiConfig, GeminiProvider};
use crate::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use crate::responses::{ResponsesConfig, ResponsesProvider};
use crate::{Provider, retry::RetryConfig};
use primecortex_types::{PrimeCortexError, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Which wire a route speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireKind {
    /// OpenAI-compatible `POST /chat/completions` (default, live-proven here).
    #[default]
    ChatCompletions,
    /// OpenAI Responses API (`POST /responses`).
    Responses,
    /// Anthropic Messages API (`POST /v1/messages`).
    Messages,
    /// Amazon Bedrock Converse (`POST /model/{id}/converse-stream`,
    /// SigV4-signed). Credentials/region come from `AWS_*` env vars
    /// (see `primecortex-provider::bedrock::BedrockConfig::from_env`);
    /// a route `api_key_env` value, when set, is used as the access
    /// key id (D18).
    Bedrock,
    /// Google Gemini (`POST /v1beta/models/{model}:streamGenerateContent?alt=sse`,
    /// `x-goog-api-key` header). The key comes from `GEMINI_API_KEY`
    /// (fallback `PRIMECORTEX_GEMINI_API_KEY`); a route's `api_key_env`
    /// naming a *set* variable overrides those defaults, and a route
    /// `base_url` overrides the default v1beta base.
    Gemini,
    /// Google Vertex AI (native RS256 Service-Account JWT / ADC across Gemini, Anthropic Claude, and OpenAI/MaaS Partner models).
    Vertex,
    /// Azure AI Foundry (api-key or Entra Bearer across OpenAI Chat/Responses, Anthropic Claude, and MaaS Model Inference).
    AzureFoundry,
    /// Deterministic offline fake (tests/evals only).
    Fake,
}

impl WireKind {
    /// Stable lowercase name for configs and diagnostics.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            WireKind::ChatCompletions => "chat_completions",
            WireKind::Responses => "responses",
            WireKind::Messages => "messages",
            WireKind::Bedrock => "bedrock",
            WireKind::Gemini => "gemini",
            WireKind::Vertex => "vertex",
            WireKind::AzureFoundry => "azure_foundry",
            WireKind::Fake => "fake",
        }
    }
}

/// One named provider endpoint in the routing config. Secrets never live
/// here: `api_key_env` names an environment variable to read at build time.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProviderRoute {
    /// Provider slug, e.g. `openrouter`.
    pub slug: String,
    /// Wire this endpoint speaks.
    #[serde(default)]
    pub wire: WireKind,
    /// Base URL (`https://router.example/v1`); unused for `fake`.
    #[serde(default)]
    pub base_url: String,
    /// Model id to call on this endpoint.
    pub model: String,
    /// Env var holding the API key (`""` = no key needed, e.g. local/fake).
    #[serde(default = "default_api_key_env")]
    pub api_key_env: String,
    /// Credential pool: env var names holding API keys for this same
    /// provider (`api_keys_env = ["KEY_A", "KEY_B"]` in TOML; list the
    /// primary key's env name here too if it should be part of the pool).
    /// When non-empty and at least one names a set env var, building
    /// resolves an ordered pool: a round-robin start index rotates per
    /// build, and on auth/429-class errors the next key of the SAME
    /// provider is tried before any provider fallback. Empty or
    /// all-missing falls back to the single `api_key_env` behaviour.
    /// Values are env var NAMES only — secrets never live in config.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub api_keys_env: Vec<String>,
    /// AWS region for the `bedrock` wire (`""` = `AWS_REGION` env var,
    /// else the `us-east-1` default). Ignored on other wires.
    #[serde(default)]
    pub region: String,
    /// Reasoning effort passed through when the wire supports it.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

fn default_api_key_env() -> String {
    "PRIMECORTEX_API_KEY".to_owned()
}

impl ProviderRoute {
    /// The built-in live worker route: `anthropic/claude-sonnet-4`, reasoning `high`
    /// (the AgentConfig effort default), chat-completions wire. The base URL/key come from env at build time
    /// (see [`ProviderRegistry`]); this keeps secrets out of the config file.
    #[must_use]
    pub fn default_worker() -> Self {
        Self {
            slug: "openai-compatible".to_owned(),
            wire: WireKind::ChatCompletions,
            base_url: "https://openrouter.ai/api/v1".to_owned(),
            model: "anthropic/claude-sonnet-4".to_owned(),
            api_key_env: default_api_key_env(),
            api_keys_env: Vec::new(),
            region: String::new(),
            reasoning_effort: Some("high".to_owned()),
        }
    }

    /// An offline fake route (deterministic; tests/evals only).
    #[must_use]
    pub fn fake() -> Self {
        Self {
            slug: "fake".to_owned(),
            wire: WireKind::Fake,
            base_url: String::new(),
            model: "fake-model".to_owned(),
            api_key_env: String::new(),
            api_keys_env: Vec::new(),
            region: String::new(),
            reasoning_effort: None,
        }
    }
}

/// What a role resolves to: a primary route plus ordered fallbacks.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct RoleRoute {
    /// Primary provider slug (must exist in the providers map).
    pub provider: String,
    /// Optional explicit model override; the provider's model is used
    /// when empty.
    #[serde(default)]
    pub model: String,
    /// Ordered fallback provider slugs, tried in order.
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// Reasoning effort for this role (provider default when absent).
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

/// The job a completion serves; each role may use a different model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    /// Strong planning model.
    Planner,
    /// Default volume model.
    Worker,
    /// Code/text review pass.
    Reviewer,
    /// History compaction summaries.
    Compactor,
    /// Embedding/extraction helper (still a chat completion until an
    /// embedding wire exists; honest about it).
    Embedder,
}

impl ModelRole {
    /// Every role, in config order.
    #[must_use]
    pub const fn all() -> [Self; 5] {
        [
            ModelRole::Planner,
            ModelRole::Worker,
            ModelRole::Reviewer,
            ModelRole::Compactor,
            ModelRole::Embedder,
        ]
    }

    /// Stable config key (`worker`, `planner`, ...).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            ModelRole::Planner => "planner",
            ModelRole::Worker => "worker",
            ModelRole::Reviewer => "reviewer",
            ModelRole::Compactor => "compactor",
            ModelRole::Embedder => "embedder",
        }
    }

    /// Parse a config key; `None` for unknown roles (never guessed).
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "planner" => Some(ModelRole::Planner),
            "worker" => Some(ModelRole::Worker),
            "reviewer" => Some(ModelRole::Reviewer),
            "compactor" => Some(ModelRole::Compactor),
            "embedder" => Some(ModelRole::Embedder),
            _ => None,
        }
    }
}

/// Full routing configuration (parsed from TOML; see `from_toml`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RoutingConfig {
    /// Named provider endpoints, keyed by slug.
    pub providers: HashMap<String, ProviderRoute>,
    /// Per-role routes. Missing roles fall back to the worker route.
    #[serde(default)]
    pub roles: HashMap<String, RoleRoute>,
}

impl Default for RoutingConfig {
    /// One live worker route; no other role configured yet, so every
    /// role resolves to the worker (honest default, see module docs).
    fn default() -> Self {
        let mut providers = HashMap::new();
        providers.insert(
            "openai-compatible".to_owned(),
            ProviderRoute::default_worker(),
        );
        let mut roles = HashMap::new();
        roles.insert(
            "worker".to_owned(),
            RoleRoute {
                provider: "openai-compatible".to_owned(),
                model: String::new(),
                fallbacks: Vec::new(),
                reasoning_effort: Some("high".to_owned()),
            },
        );
        Self { providers, roles }
    }
}

impl RoutingConfig {
    /// All-fake config for offline tests/evals: one fake provider, every
    /// role routed to it.
    #[must_use]
    pub fn fake() -> Self {
        let mut providers = HashMap::new();
        providers.insert("fake".to_owned(), ProviderRoute::fake());
        let mut roles = HashMap::new();
        for role in ModelRole::all() {
            roles.insert(
                role.as_str().to_owned(),
                RoleRoute {
                    provider: "fake".to_owned(),
                    model: String::new(),
                    fallbacks: Vec::new(),
                    reasoning_effort: None,
                },
            );
        }
        Self { providers, roles }
    }

    /// Parse a TOML routing config.
    pub fn from_toml(text: &str) -> Result<Self> {
        toml::from_str(text)
            .map_err(|e| PrimeCortexError::InvalidInput(format!("routing config: {e}")))
    }

    /// Serialize back to TOML (round-trip stable for tests and tooling).
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string(self)
            .map_err(|e| PrimeCortexError::InvalidInput(format!("routing config: {e}")))
    }

    /// Resolve `role` to (provider route, effective model, fallbacks).
    ///
    /// Missing roles resolve to the worker route. A role naming an unknown
    /// provider is an `InvalidInput` error (config typo — loud, not faked).
    pub fn resolve(&self, role: ModelRole) -> Result<ResolvedRoute> {
        if let Some(rr) = self.roles.get(role.as_str()) {
            return self.resolve_role_route(rr);
        }
        self.worker()
    }

    /// The worker route (ultimate fallback for every role).
    pub fn worker(&self) -> Result<ResolvedRoute> {
        let rr = self.roles.get("worker").ok_or_else(|| {
            PrimeCortexError::InvalidInput(
                "routing config has no worker role and no fallback".to_owned(),
            )
        })?;
        self.resolve_role_route(rr)
    }

    fn resolve_role_route(&self, rr: &RoleRoute) -> Result<ResolvedRoute> {
        let route = self.providers.get(&rr.provider).ok_or_else(|| {
            PrimeCortexError::InvalidInput(format!(
                "routing config names unknown provider {}",
                rr.provider
            ))
        })?;
        let model = if rr.model.is_empty() {
            route.model.clone()
        } else {
            rr.model.clone()
        };
        let mut fallbacks = Vec::new();
        for slug in &rr.fallbacks {
            let fb = self.providers.get(slug).ok_or_else(|| {
                PrimeCortexError::InvalidInput(format!(
                    "routing config names unknown fallback provider {slug}"
                ))
            })?;
            fallbacks.push(ResolvedRoute {
                slug: slug.clone(),
                wire: fb.wire,
                base_url: fb.base_url.clone(),
                model: fb.model.clone(),
                api_key_env: fb.api_key_env.clone(),
                region: fb.region.clone(),
                reasoning_effort: rr.reasoning_effort.clone().or(fb.reasoning_effort.clone()),
                fallbacks: Vec::new(),
                api_keys_env: fb.api_keys_env.clone(),
            });
        }
        Ok(ResolvedRoute {
            slug: rr.provider.clone(),
            wire: route.wire,
            base_url: route.base_url.clone(),
            model,
            api_key_env: route.api_key_env.clone(),
            region: route.region.clone(),
            reasoning_effort: rr
                .reasoning_effort
                .clone()
                .or(route.reasoning_effort.clone()),
            fallbacks,
            api_keys_env: route.api_keys_env.clone(),
        })
    }
}

/// A fully resolved route for one role.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRoute {
    /// Provider slug.
    pub slug: String,
    /// Wire to speak.
    pub wire: WireKind,
    /// Base URL of the endpoint.
    pub base_url: String,
    /// Effective model id.
    pub model: String,
    /// Env var to read the API key from at build time.
    pub api_key_env: String,
    /// AWS region for the `bedrock` wire (empty = env/default).
    pub region: String,
    /// Effective reasoning effort, when configured.
    pub reasoning_effort: Option<String>,
    /// Ordered fallback routes (may be empty).
    pub fallbacks: Vec<ResolvedRoute>,
    /// Credential-pool env var names from the route (empty = no pool;
    /// single `api_key_env` behaviour). Names only, never values.
    pub api_keys_env: Vec<String>,
}

impl ResolvedRoute {
    /// Flattened attempt order: primary, role fallbacks, then the worker
    /// route appended once (unless already present) so every role has a
    /// real last resort.
    #[must_use]
    pub fn chain(&self, worker: &ResolvedRoute) -> Vec<ResolvedRoute> {
        let mut chain = vec![self.clone()];
        chain.extend(self.fallbacks.iter().cloned());
        if chain
            .iter()
            .all(|r| r.slug != worker.slug || r.model != worker.model)
        {
            chain.push(worker.clone());
        }
        chain
    }
}

/// Builds concrete [`Provider`]s from a [`RoutingConfig`].
pub struct ProviderRegistry {
    cfg: RoutingConfig,
    /// Round-robin start counter for credential pools (see
    /// `api_keys_env` on `ProviderRoute`): each pooled build takes the
    /// next index so successive builds start at a different key.
    pool_start: AtomicUsize,
}

impl ProviderRegistry {
    /// Wrap a routing config.
    #[must_use]
    pub fn new(cfg: RoutingConfig) -> Self {
        Self {
            cfg,
            pool_start: AtomicUsize::new(0),
        }
    }

    /// The underlying config.
    #[must_use]
    pub fn config(&self) -> &RoutingConfig {
        &self.cfg
    }

    /// Build the provider for `role` (primary route). API keys are read
    /// from the environment named by the route; an unset key only fails
    /// when the provider is actually used, except that building never
    /// touches the network.
    pub fn provider_for(&self, role: ModelRole) -> Result<Arc<dyn Provider>> {
        let resolved = self.cfg.resolve(role)?;
        self.build(&resolved)
    }

    /// Build providers for the whole fallback chain of `role`.
    pub fn fallback_chain(&self, role: ModelRole) -> Result<Vec<Arc<dyn Provider>>> {
        let primary = self.cfg.resolve(role)?;
        let worker = self.cfg.worker()?;
        primary
            .chain(&worker)
            .iter()
            .map(|r| self.build(r))
            .collect()
    }

    /// Build a single [`Provider`] for `role` that automatically fails over
    /// across its configured fallback chain (primary -> fallbacks -> worker)
    /// when opening a stream fails with a transient/provider error.
    pub fn provider_with_fallback(&self, role: ModelRole) -> Result<Arc<dyn Provider>> {
        let mut chain = self.fallback_chain(role)?;
        if chain.len() == 1 {
            return Ok(chain.remove(0));
        }
        Ok(Arc::new(FallbackProvider::new(chain)))
    }

    fn build(&self, route: &ResolvedRoute) -> Result<Arc<dyn Provider>> {
        // Credential pool (route `api_keys_env`): resolve present keys
        // into an ordered pool. ≥2 keys wrap in a CredentialPoolProvider
        // with a round-robin rotated start; exactly 1 present key is
        // used directly; an empty/all-missing pool is today's single
        // `api_key_env` behaviour (key still read only at build here,
        // never at config parse, secrets never stored in config).
        let pool = resolve_key_pool(route, &|name| std::env::var(name).ok());
        if pool.len() >= 2 {
            let start = self.next_pool_start(pool.len());
            let rotated = rotate_pool(&pool, start);
            let mut chain: Vec<Arc<dyn Provider>> = Vec::with_capacity(rotated.len());
            for key in rotated {
                chain.push(self.build_with_key(route, key)?);
            }
            return Ok(Arc::new(CredentialPoolProvider::new(
                route.slug.clone(),
                route.model.clone(),
                chain,
            )));
        }
        let api_key = match pool.into_iter().next() {
            Some(key) => key,
            None if route.api_key_env.is_empty() => String::new(),
            None => std::env::var(&route.api_key_env).unwrap_or_default(),
        };
        self.build_with_key(route, api_key)
    }

    /// Next round-robin credential-pool start index (`0` for an empty
    /// pool). Each pooled build consumes one index, so successive
    /// builds of the same registry start at different keys.
    fn next_pool_start(&self, pool_len: usize) -> usize {
        if pool_len == 0 {
            return 0;
        }
        self.pool_start.fetch_add(1, Ordering::Relaxed) % pool_len
    }

    fn build_with_key(&self, route: &ResolvedRoute, api_key: String) -> Result<Arc<dyn Provider>> {
        let provider: Arc<dyn Provider> = match route.wire {
            WireKind::ChatCompletions => {
                Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
                    base_url: route.base_url.clone(),
                    api_key,
                    model: route.model.clone(),
                    slug: route.slug.clone(),
                    retry: RetryConfig::default(),
                }))
            }
            WireKind::Responses => Arc::new(ResponsesProvider::new(ResponsesConfig {
                base_url: route.base_url.clone(),
                api_key,
                model: route.model.clone(),
                slug: route.slug.clone(),
                retry: RetryConfig::default(),
            })),
            WireKind::Messages => {
                Arc::new(AnthropicProvider::new(crate::anthropic::AnthropicConfig {
                    base_url: route.base_url.clone(),
                    api_key,
                    model: route.model.clone(),
                    slug: route.slug.clone(),
                    retry: RetryConfig::default(),
                }))
            }
            WireKind::Bedrock => {
                // Credentials + region from AWS_* env; an explicit
                // config region wins over the env-derived one. The
                // offline rule still applies: building touches no
                // network, and a missing credential fails loudly at
                // first use (BedrockProvider names the missing vars).
                let mut cfg = BedrockConfig::from_env(route.model.clone());
                // D18: a key resolved through the route's `api_key_env`
                // is USED (access key id) instead of being ignored
                // in favour of ambient AWS_* env alone.
                if !api_key.trim().is_empty() {
                    cfg.access_key_id = api_key.trim().to_owned();
                }
                if !route.region.is_empty() {
                    cfg.region = route.region.clone();
                }
                if !route.base_url.is_empty() {
                    cfg.base_url = Some(route.base_url.clone());
                }
                cfg.slug = route.slug.clone();
                cfg.retry = RetryConfig::default();
                Arc::new(BedrockProvider::new(cfg))
            }
            WireKind::Gemini => {
                // Key/base from the GEMINI_* env defaults
                // (GeminiConfig::from_env); a route-named env that
                // actually holds a key wins, as does an explicit route
                // base URL. Building touches no network; a missing key
                // fails loudly at first use (GeminiProvider names the
                // missing vars), same rule as Bedrock.
                let mut cfg = GeminiConfig::from_env(route.model.clone());
                if !api_key.is_empty() {
                    cfg.api_key = api_key;
                }
                if !route.base_url.is_empty() {
                    cfg.base_url = route.base_url.clone();
                }
                cfg.slug = route.slug.clone();
                cfg.retry = RetryConfig::default();
                Arc::new(GeminiProvider::new(cfg))
            }
            WireKind::Vertex => crate::catalog::build_provider_for_wire(
                &route.slug,
                WireKind::Vertex,
                api_key,
                route.base_url.clone(),
                route.model.clone(),
                (!route.region.is_empty()).then_some(route.region.as_str()),
            ),
            WireKind::AzureFoundry => crate::catalog::build_provider_for_wire(
                &route.slug,
                WireKind::AzureFoundry,
                api_key,
                route.base_url.clone(),
                route.model.clone(),
                (!route.region.is_empty()).then_some(route.region.as_str()),
            ),
            WireKind::Fake => Arc::new(FakeProvider::text_only("ready")),
        };
        Ok(provider)
    }
}

/// Free routing function: resolve `role` against `cfg`.
///
/// This is the one entry point callers should use; `ProviderRegistry`
/// layers construction on top of it.
pub fn route_for(cfg: &RoutingConfig, role: ModelRole) -> Result<ResolvedRoute> {
    cfg.resolve(role)
}

/// Wrapper [`Provider`] that tries an ordered fallback chain
/// (`[primary, fallback1, ...]`) only when opening a stream fails
/// with a transient error (429/5xx/transport/timeout). Non-transient
/// errors abort immediately; the returned error lists every hop.
pub struct FallbackProvider {
    chain: Vec<Arc<dyn Provider>>,
}

impl FallbackProvider {
    /// Wrap an ordered chain of providers. An empty chain is
    /// accepted and fails honestly at first use (no panic).
    #[must_use]
    pub fn new(chain: Vec<Arc<dyn Provider>>) -> Self {
        Self { chain }
    }
}

#[async_trait::async_trait]
impl Provider for FallbackProvider {
    fn slug(&self) -> &str {
        self.chain.first().map_or("fallback", |p| p.slug())
    }

    fn default_model(&self) -> &str {
        self.chain.first().map_or("", |p| p.default_model())
    }

    fn prompt_cache_enabled(&self) -> bool {
        self.chain.first().is_some_and(|p| p.prompt_cache_enabled())
    }

    async fn stream(
        &self,
        req: crate::CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<crate::ProviderEvent>> + Send>>>
    {
        // D7: advance ONLY on transient errors (429/5xx/transport/
        // timeout). A 400/401/403/404 or a missing-key failure is
        // terminal: falling through to a paid fallback would hide
        // a config error and spend money unasked. The returned
        // error lists every hop that was tried.
        let mut hops: Vec<String> = Vec::new();
        for provider in &self.chain {
            match provider.stream(req.clone()).await {
                Ok(stream) => {
                    return Ok(crate::served::prepend_served_by(
                        stream,
                        provider.slug(),
                        provider.default_model(),
                    ));
                }
                Err(err) => {
                    let transient = crate::retry::is_retryable(&err);
                    hops.push(format!("{}: {err}", provider.slug()));
                    if !transient {
                        return Err(PrimeCortexError::Provider(format!(
                            "fallback aborted on non-transient error after {} hop(s): {}",
                            hops.len(),
                            hops.join(" | ")
                        )));
                    }
                }
            }
        }
        if hops.is_empty() {
            return Err(PrimeCortexError::Provider(
                "fallback chain exhausted (no providers configured)".to_owned(),
            ));
        }
        Err(PrimeCortexError::Provider(format!(
            "fallback chain exhausted: {}",
            hops.join(" | ")
        )))
    }
}

/// Resolve a route's credential pool: env var names in
/// `route.api_keys_env` (in order) whose lookup yields a non-empty
/// value. `lookup` is the environment seam (production:
/// `std::env::var`); tests inject synthetic values.
fn resolve_key_pool(route: &ResolvedRoute, lookup: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    route
        .api_keys_env
        .iter()
        .filter_map(|name| lookup(name))
        .filter(|value| !value.is_empty())
        .collect()
}

/// Rotate `pool` left by `start % len` (empty pool → empty). The
/// round-robin *start* rotation only: relative key order is kept, so
/// a call always tries every key before giving up.
fn rotate_pool(pool: &[String], start: usize) -> Vec<String> {
    if pool.is_empty() {
        return Vec::new();
    }
    let start = start % pool.len();
    pool[start..]
        .iter()
        .chain(pool[..start].iter())
        .cloned()
        .collect()
}

/// Whether `err` is an auth/rate-limit class error that a different
/// API key of the same provider might not share: HTTP 401/403/429.
/// Status-bearing errors decide by status; plain provider messages
/// match the same markers textually.
fn is_credential_error(err: &PrimeCortexError) -> bool {
    match err {
        PrimeCortexError::ProviderDetailed { status, .. } => {
            matches!(status, Some(401 | 403 | 429))
        }
        PrimeCortexError::Provider(msg) => {
            msg.contains("401")
                || msg.contains("403")
                || msg.contains("429")
                || msg.to_ascii_lowercase().contains("unauthorized")
        }
        _ => false,
    }
}

/// Wrapper [`Provider`] over one route's credential pool: the same
/// provider built once per key (round-robin rotated at build time).
/// On auth/429-class errors (401/403/429, see `is_credential_error`)
/// the next key of the SAME provider is tried before the call ever
/// reaches provider fallbacks; any other error aborts immediately
/// (same D7 honesty as [`FallbackProvider`]: a 400 config error must
/// not burn through keys or paid fallbacks). Errors never contain
/// key values — hops are numbered positions only.
pub struct CredentialPoolProvider {
    slug: String,
    model: String,
    chain: Vec<Arc<dyn Provider>>,
}

impl CredentialPoolProvider {
    /// Wrap per-key providers of one route, in try order. An empty
    /// chain fails honestly at first use (no panic).
    #[must_use]
    pub fn new(slug: String, model: String, chain: Vec<Arc<dyn Provider>>) -> Self {
        Self { slug, model, chain }
    }

    /// Number of keys in the pool (never the key values themselves).
    #[must_use]
    pub fn pool_size(&self) -> usize {
        self.chain.len()
    }
}

#[async_trait::async_trait]
impl Provider for CredentialPoolProvider {
    fn slug(&self) -> &str {
        &self.slug
    }

    fn default_model(&self) -> &str {
        &self.model
    }

    fn prompt_cache_enabled(&self) -> bool {
        self.chain.first().is_some_and(|p| p.prompt_cache_enabled())
    }

    async fn stream(
        &self,
        req: crate::CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<crate::ProviderEvent>> + Send>>>
    {
        let mut hops: Vec<String> = Vec::new();
        for (idx, provider) in self.chain.iter().enumerate() {
            match provider.stream(req.clone()).await {
                Ok(stream) => {
                    return Ok(crate::served::prepend_served_by(
                        stream,
                        provider.slug(),
                        provider.default_model(),
                    ));
                }
                Err(err) => {
                    // Position only (key #n) — never the key value.
                    hops.push(format!("key{}: {err}", idx + 1));
                    if !is_credential_error(&err) {
                        return Err(PrimeCortexError::Provider(format!(
                            "credential pool for {} aborted on non-credential error \
                             after {} hop(s): {}",
                            self.slug,
                            hops.len(),
                            hops.join(" | ")
                        )));
                    }
                }
            }
        }
        if hops.is_empty() {
            return Err(PrimeCortexError::Provider(format!(
                "credential pool for {} exhausted (no keys resolved)",
                self.slug
            )));
        }
        Err(PrimeCortexError::Provider(format!(
            "credential pool for {} exhausted: {}",
            self.slug,
            hops.join(" | ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_TOML: &str = r#"
[providers.local]
slug = "local"
wire = "chat_completions"
base_url = "http://127.0.0.1:9/v1"
model = "anthropic/claude-sonnet-4"
api_key_env = ""
reasoning_effort = "max"

[providers.second]
slug = "second"
wire = "responses"
base_url = "http://127.0.0.1:9/v1"
model = "second-model"

[roles.worker]
provider = "local"
fallbacks = ["second"]

[roles.planner]
provider = "second"
model = "planner-model"
reasoning_effort = "low"
"#;

    #[test]
    fn defaults_worker_is_high_and_rest_fall_back_to_it() {
        let cfg = RoutingConfig::default();
        let worker = cfg.resolve(ModelRole::Worker).expect("worker");
        assert_eq!(worker.model, "anthropic/claude-sonnet-4");
        assert_eq!(worker.wire, WireKind::ChatCompletions);
        assert_eq!(worker.reasoning_effort.as_deref(), Some("high"));
        for role in [
            ModelRole::Planner,
            ModelRole::Reviewer,
            ModelRole::Compactor,
            ModelRole::Embedder,
        ] {
            let r = cfg.resolve(role).expect("role");
            assert_eq!(r.slug, worker.slug, "{role:?} must default to worker");
            assert_eq!(r.model, worker.model);
        }
    }

    #[test]
    fn toml_round_trip_and_explicit_roles() {
        let cfg = RoutingConfig::from_toml(SAMPLE_TOML).expect("parse");
        let planner = cfg.resolve(ModelRole::Planner).expect("planner");
        assert_eq!(planner.slug, "second");
        assert_eq!(planner.model, "planner-model");
        assert_eq!(planner.wire, WireKind::Responses);
        assert_eq!(planner.reasoning_effort.as_deref(), Some("low"));

        let worker = cfg.resolve(ModelRole::Worker).expect("worker");
        assert_eq!(worker.model, "anthropic/claude-sonnet-4");
        assert_eq!(worker.fallbacks.len(), 1);
        assert_eq!(worker.fallbacks[0].slug, "second");

        // Unconfigured roles still land on the worker route.
        let reviewer = cfg.resolve(ModelRole::Reviewer).expect("reviewer");
        assert_eq!(reviewer.slug, "local");

        // Chain: primary -> fallbacks -> worker (deduped when same).
        let chain = worker.chain(&worker);
        assert_eq!(chain.len(), 2);
        let planner_chain = planner.chain(&worker);
        assert_eq!(planner_chain.len(), 2);
        assert_eq!(planner_chain[1].slug, "local");

        let text = cfg.to_toml().expect("serialize");
        let back = RoutingConfig::from_toml(&text).expect("reparse");
        assert_eq!(
            back.resolve(ModelRole::Planner).expect("p").model,
            "planner-model"
        );
    }

    #[test]
    fn unknown_provider_is_an_error_not_a_guess() {
        let cfg = RoutingConfig::from_toml(
            "[providers.a]\nslug=\"a\"\nmodel=\"m\"\n[roles.worker]\nprovider=\"missing\"\n",
        )
        .expect("parse");
        assert!(matches!(
            cfg.resolve(ModelRole::Worker),
            Err(PrimeCortexError::InvalidInput(_))
        ));
        assert!(ModelRole::parse("judge").is_none());
        assert_eq!(ModelRole::parse("worker"), Some(ModelRole::Worker));
    }

    #[test]
    fn fake_config_builds_fake_providers_for_every_role() {
        let reg = ProviderRegistry::new(RoutingConfig::fake());
        for role in ModelRole::all() {
            let p = reg.provider_for(role).expect("build");
            assert_eq!(p.slug(), "fake");
            assert_eq!(p.default_model(), "fake-model");
        }
        assert_eq!(
            reg.fallback_chain(ModelRole::Worker).expect("chain").len(),
            1
        );
    }

    #[test]
    fn wire_names_are_stable() {
        assert_eq!(WireKind::ChatCompletions.as_str(), "chat_completions");
        assert_eq!(WireKind::Responses.as_str(), "responses");
        assert_eq!(WireKind::Messages.as_str(), "messages");
        assert_eq!(WireKind::Bedrock.as_str(), "bedrock");
        assert_eq!(WireKind::Gemini.as_str(), "gemini");
        assert_eq!(WireKind::Fake.as_str(), "fake");
    }

    #[test]
    fn bedrock_route_builds_provider_with_env_credentials() {
        // No network, no real key: building must succeed (values are
        // synthetic env names/values only for this process check).
        let cfg = RoutingConfig::from_toml(
            "[providers.aws]\nslug=\"aws\"\nwire=\"bedrock\"\nmodel=\"anthropic.claude-3-5:0\"\nregion=\"eu-central-1\"\n\n[roles.worker]\nprovider=\"aws\"\n",
        )
        .expect("parse");
        let reg = ProviderRegistry::new(cfg);
        let p = reg.provider_for(ModelRole::Worker).expect("build");
        assert_eq!(p.slug(), "aws");
        assert_eq!(p.default_model(), "anthropic.claude-3-5:0");
    }

    #[test]
    fn gemini_route_builds_provider_and_parses_wire_name() {
        // No network, no real key: building must succeed (the key is
        // only required at first use, like Bedrock).
        let cfg = RoutingConfig::from_toml(
            "[providers.g]\nslug=\"g\"\nwire=\"gemini\"\nmodel=\"gemini-2.0-flash\"\nbase_url=\"http://127.0.0.1:9/v1beta\"\napi_key_env=\"\"\n\n[roles.worker]\nprovider=\"g\"\n",
        )
        .expect("parse");
        let resolved = cfg.resolve(ModelRole::Worker).expect("resolve");
        assert_eq!(resolved.wire, WireKind::Gemini);
        let reg = ProviderRegistry::new(cfg);
        let p = reg.provider_for(ModelRole::Worker).expect("build");
        assert_eq!(p.slug(), "g");
        assert_eq!(p.default_model(), "gemini-2.0-flash");
    }

    #[tokio::test]
    async fn fallback_provider_recovers_when_primary_errors() {
        use futures::StreamExt as _;
        struct FailingProvider;
        #[async_trait::async_trait]
        impl Provider for FailingProvider {
            fn slug(&self) -> &str {
                "failing"
            }
            fn default_model(&self) -> &str {
                "bad"
            }
            async fn stream(
                &self,
                _req: crate::CompletionRequest,
            ) -> Result<
                std::pin::Pin<Box<dyn futures::Stream<Item = Result<crate::ProviderEvent>> + Send>>,
            > {
                Err(PrimeCortexError::ProviderDetailed {
                    status: Some(503),
                    message: "upstream unavailable".to_owned(),
                })
            }
        }
        let fb = FallbackProvider::new(vec![
            Arc::new(FailingProvider),
            Arc::new(FakeProvider::text_only("recovered-ok")),
        ]);
        let req = crate::CompletionRequest {
            system: String::new(),
            messages: vec![primecortex_types::Message::user("hi")],
            tools: Vec::new(),
            reasoning_effort: String::new(),
            max_tokens: None,
            response_format: None,
        };
        let mut stream = fb.stream(req).await.expect("fallback succeeds");
        let mut text = String::new();
        while let Some(ev) = stream.next().await {
            if let Ok(crate::ProviderEvent::TextDelta(t)) = ev {
                text.push_str(&t);
            }
        }
        assert_eq!(text, "recovered-ok");
    }

    #[tokio::test]
    async fn fallback_does_not_advance_on_non_transient_errors() {
        // D7 regression: 400/401 must abort immediately — the
        // fallback provider is never called (no silent paid hop).
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Stub {
            slug: &'static str,
            status: u16,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl Provider for Stub {
            fn slug(&self) -> &str {
                self.slug
            }
            fn default_model(&self) -> &str {
                "m"
            }
            async fn stream(
                &self,
                _req: crate::CompletionRequest,
            ) -> Result<
                std::pin::Pin<Box<dyn futures::Stream<Item = Result<crate::ProviderEvent>> + Send>>,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Err(PrimeCortexError::ProviderDetailed {
                    status: Some(self.status),
                    message: format!("status {}", self.status),
                })
            }
        }
        let req = crate::CompletionRequest {
            system: String::new(),
            messages: vec![primecortex_types::Message::user("hi")],
            tools: Vec::new(),
            reasoning_effort: String::new(),
            max_tokens: None,
            response_format: None,
        };
        let second_calls = Arc::new(AtomicUsize::new(0));
        let fb = FallbackProvider::new(vec![
            Arc::new(Stub {
                slug: "primary",
                status: 400,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Arc::new(Stub {
                slug: "second",
                status: 503,
                calls: Arc::clone(&second_calls),
            }),
        ]);
        let err = match fb.stream(req.clone()).await {
            Ok(_) => panic!("400 aborts"),
            Err(e) => e,
        };
        assert_eq!(second_calls.load(Ordering::SeqCst), 0, "fallback not tried");
        assert!(err.to_string().contains("primary"), "hop listed: {err}");

        // All-transient exhaustion lists EVERY hop.
        let fb = FallbackProvider::new(vec![
            Arc::new(Stub {
                slug: "hop-a",
                status: 503,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
            Arc::new(Stub {
                slug: "hop-b",
                status: 429,
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        ]);
        let err = match fb.stream(req).await {
            Ok(_) => panic!("exhausted"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(
            msg.contains("hop-a") && msg.contains("hop-b"),
            "every hop listed: {msg}"
        );

        // Empty chain fails honestly instead of panicking.
        let fb = FallbackProvider::new(Vec::new());
        assert_eq!(fb.slug(), "fallback");
        assert!(
            fb.stream(crate::CompletionRequest {
                system: String::new(),
                messages: Vec::new(),
                tools: Vec::new(),
                reasoning_effort: String::new(),
                max_tokens: None,
                response_format: None,
            })
            .await
            .is_err()
        );
    }

    #[test]
    fn credential_pool_resolves_rotates_and_distributes_across_builds() {
        // Synthetic env seam: values built at run time, names only in config.
        let route = ResolvedRoute {
            slug: "p".into(),
            wire: WireKind::Fake,
            base_url: String::new(),
            model: "m".into(),
            api_key_env: "PRIMARY".into(),
            region: String::new(),
            reasoning_effort: None,
            fallbacks: Vec::new(),
            api_keys_env: vec![
                "K_A".into(),
                "K_MISSING".into(),
                "K_B".into(),
                "K_EMPTY".into(),
            ],
        };
        let lookup = |name: &str| match name {
            "K_A" => Some(format!("synthetic-a-{name}")),
            "K_B" => Some(format!("synthetic-b-{name}")),
            "K_EMPTY" => Some(String::new()),
            _ => None,
        };
        let pool = resolve_key_pool(&route, &lookup);
        assert_eq!(pool.len(), 2, "missing and empty env keys are skipped");
        assert!(pool[0].starts_with("synthetic-a-"));
        assert!(pool[1].starts_with("synthetic-b-"));

        // Rotation: start index cycles the order, full cycle returns.
        assert_eq!(rotate_pool(&pool, 0), pool);
        assert_eq!(
            rotate_pool(&pool, 1),
            vec![pool[1].clone(), pool[0].clone()]
        );
        assert_eq!(rotate_pool(&pool, 2), pool);
        assert!(rotate_pool(&[], 3).is_empty());

        // Registry round-robin distributes start indices across builds.
        let reg = ProviderRegistry::new(RoutingConfig::fake());
        assert_eq!(reg.next_pool_start(2), 0);
        assert_eq!(reg.next_pool_start(2), 1);
        assert_eq!(reg.next_pool_start(2), 0);
        assert_eq!(reg.next_pool_start(0), 0);

        // TOML shape: names only, propagates to the resolved route.
        let cfg = RoutingConfig::from_toml(
            "[providers.p]\nslug=\"p\"\nwire=\"fake\"\nmodel=\"m\"\napi_keys_env=[\"K_A\", \"K_B\"]\n[roles.worker]\nprovider=\"p\"\nfallbacks=[\"p\"]\n",
        )
        .expect("parse");
        let resolved = cfg.resolve(ModelRole::Worker).expect("resolve");
        assert_eq!(resolved.api_keys_env, ["K_A", "K_B"]);
        assert_eq!(resolved.fallbacks[0].api_keys_env, ["K_A", "K_B"]);
        // Absent pool stays empty (single-key behaviour).
        let plain = RoutingConfig::default();
        assert!(
            plain
                .resolve(ModelRole::Worker)
                .expect("worker")
                .api_keys_env
                .is_empty()
        );
    }

    #[tokio::test]
    async fn credential_pool_key1_auth_fails_key2_succeeds_fallback_untouched() {
        use futures::StreamExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Stub {
            status: Option<u16>,
            calls: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl Provider for Stub {
            fn slug(&self) -> &str {
                "stub"
            }
            fn default_model(&self) -> &str {
                "m"
            }
            async fn stream(
                &self,
                _req: crate::CompletionRequest,
            ) -> Result<
                std::pin::Pin<Box<dyn futures::Stream<Item = Result<crate::ProviderEvent>> + Send>>,
            > {
                self.calls.fetch_add(1, Ordering::SeqCst);
                match self.status {
                    Some(status) => Err(PrimeCortexError::ProviderDetailed {
                        status: Some(status),
                        message: format!("status {status}"),
                    }),
                    None => Ok(Box::pin(futures::stream::iter(vec![Ok(
                        crate::ProviderEvent::TextDelta("key2-ok".into()),
                    )]))),
                }
            }
        }
        let req = crate::CompletionRequest {
            system: String::new(),
            messages: vec![primecortex_types::Message::user("hi")],
            tools: Vec::new(),
            reasoning_effort: String::new(),
            max_tokens: None,
            response_format: None,
        };
        let k1_calls = Arc::new(AtomicUsize::new(0));
        let k2_calls = Arc::new(AtomicUsize::new(0));
        let fb_calls = Arc::new(AtomicUsize::new(0));
        let pool = CredentialPoolProvider::new(
            "primary".into(),
            "m".into(),
            vec![
                Arc::new(Stub {
                    status: Some(401),
                    calls: Arc::clone(&k1_calls),
                }) as Arc<dyn Provider>,
                Arc::new(Stub {
                    status: None,
                    calls: Arc::clone(&k2_calls),
                }),
            ],
        );
        assert_eq!(pool.pool_size(), 2);
        // Pool sits inside the provider fallback chain: key2 must
        // succeed without the fallback provider ever being called.
        let chain = FallbackProvider::new(vec![
            Arc::new(pool) as Arc<dyn Provider>,
            Arc::new(Stub {
                status: None,
                calls: Arc::clone(&fb_calls),
            }),
        ]);
        let mut stream = chain.stream(req.clone()).await.expect("key2 succeeds");
        let mut text = String::new();
        while let Some(ev) = stream.next().await {
            if let Ok(crate::ProviderEvent::TextDelta(t)) = ev {
                text.push_str(&t);
            }
        }
        assert_eq!(text, "key2-ok");
        assert_eq!(k1_calls.load(Ordering::SeqCst), 1, "key1 tried once");
        assert_eq!(k2_calls.load(Ordering::SeqCst), 1, "key2 tried once");
        assert_eq!(fb_calls.load(Ordering::SeqCst), 0, "fallback not called");

        // Non-credential error aborts the pool: key2 never tried.
        let k1 = Arc::new(AtomicUsize::new(0));
        let k2 = Arc::new(AtomicUsize::new(0));
        let pool = CredentialPoolProvider::new(
            "primary".into(),
            "m".into(),
            vec![
                Arc::new(Stub {
                    status: Some(400),
                    calls: Arc::clone(&k1),
                }) as Arc<dyn Provider>,
                Arc::new(Stub {
                    status: None,
                    calls: Arc::clone(&k2),
                }),
            ],
        );
        let err = match pool.stream(req).await {
            Ok(_) => panic!("400 aborts pool"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("key1"), "{err}");
        assert!(
            !err.to_string().contains("synthetic"),
            "no key values: {err}"
        );
        assert_eq!(k2.load(Ordering::SeqCst), 0, "key2 not tried on 400");
    }

    #[test]
    fn credential_pool_build_wiring_with_synthetic_env() {
        // Edition 2024: env mutation is unsafe; this test owns both
        // variables and removes them afterwards. Values built at run
        // time (never literal key-shaped strings in source).
        let k1 = "PC_POOL_TEST_K1";
        let k2 = "PC_POOL_TEST_K2";
        unsafe {
            std::env::set_var(k1, format!("synthetic-{}", std::process::id()));
            std::env::set_var(k2, format!("synthetic2-{}", std::process::id()));
        }
        let toml = format!(
            "[providers.p]\nslug=\"p\"\nwire=\"fake\"\nmodel=\"m\"\napi_keys_env=[\"{k1}\", \"{k2}\"]\n[roles.worker]\nprovider=\"p\"\n"
        );
        let cfg = RoutingConfig::from_toml(&toml).expect("parse");
        let reg = ProviderRegistry::new(cfg);
        // Two present pool keys on the fake wire build successfully
        // (two per-key providers wrapped in the pool provider).
        let built = reg.provider_for(ModelRole::Worker).expect("build pooled");
        assert_eq!(built.slug(), "p");
        // Second build consumes the next round-robin start index.
        let _ = reg.provider_for(ModelRole::Worker).expect("rebuild pooled");
        assert_eq!(reg.pool_start.load(Ordering::SeqCst), 2);
        // All-missing pool falls back to single api_key_env behaviour:
        // route names unset pool vars only, fake wire still builds.
        unsafe {
            std::env::remove_var(k1);
            std::env::remove_var(k2);
        }
        let built = reg.provider_for(ModelRole::Worker).expect("build unpooled");
        assert_eq!(
            built.slug(),
            "fake",
            "unpooled build is the plain fake wire"
        );
        assert_eq!(
            reg.pool_start.load(Ordering::SeqCst),
            2,
            "unpooled build consumes no rotation index"
        );
    }
}
