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
}

impl ProviderRegistry {
    /// Wrap a routing config.
    #[must_use]
    pub fn new(cfg: RoutingConfig) -> Self {
        Self { cfg }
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
        let api_key = if route.api_key_env.is_empty() {
            String::new()
        } else {
            std::env::var(&route.api_key_env).unwrap_or_default()
        };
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
                Ok(stream) => return Ok(stream),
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
}
