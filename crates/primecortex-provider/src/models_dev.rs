//! Auto-updating OpenCode / `models.dev` provider & model capability registry.
//!
//! Fetches and caches `https://models.dev/api.json` (330+ providers, 10,000+ models)
//! so new models, display names, context limits, pricing, and exact per-model
//! `reasoning_options` arrive automatically without hand-editing static tables.
//!
//! Offline or before the first sync, deterministic built-in heuristics supply
//! accurate reasoning capabilities for every major model family.

use crate::routing::WireKind;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Canonical `models.dev` catalog endpoint (same source used by OpenCode).
pub const MODELS_DEV_API_URL: &str = "https://models.dev/api.json";
/// Local cache file name under `<data-dir>`.
pub const MODELS_DEV_CACHE_FILE: &str = "models-dev-cache.json";
/// Default cache freshness window (24 hours).
pub const MODELS_DEV_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Maximum accepted `api.json` response size in bytes (32 MiB).
/// The real catalog is well under this; anything larger is
/// rejected during download instead of being buffered unbounded
/// (D14).
pub const MAX_MODELS_DEV_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum provider entries accepted from one catalog payload.
pub const MAX_MODELS_DEV_PROVIDERS: usize = 4096;
/// Maximum model entries accepted per provider.
pub const MAX_MODELS_DEV_MODELS_PER_PROVIDER: usize = 8192;

/// What reasoning controls a specific model actually supports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReasoningSupport {
    /// Model does not support configurable reasoning/thinking.
    None,
    /// Binary on/off thinking toggle (e.g. Qwen3/MiniMax toggle models).
    Toggle,
    /// Discrete effort levels accepted verbatim on the wire
    /// (e.g. `["none","low","medium","high","xhigh"]` or `["low","medium","high","max"]`).
    Effort {
        /// Allowed effort strings, in ascending order.
        values: Vec<String>,
    },
    /// Token-budget thinking (e.g. Claude Sonnet 4.x, Gemini 2.5 Pro/Flash).
    BudgetTokens {
        /// Minimum allowed thinking budget.
        min: u32,
        /// Maximum allowed thinking budget.
        max: u32,
    },
}

impl ReasoningSupport {
    /// Whether the model supports any form of reasoning control.
    #[must_use]
    pub const fn is_supported(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// UI/CLI selectable effort labels for this model, in ascending order.
    /// Returns an empty `Vec` when the model does not support reasoning.
    #[must_use]
    pub fn selectable_levels(&self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::Toggle => vec!["off".to_owned(), "on".to_owned()],
            Self::Effort { values } => {
                if values.is_empty() {
                    vec![
                        "low".to_owned(),
                        "medium".to_owned(),
                        "high".to_owned(),
                        "max".to_owned(),
                    ]
                } else {
                    values.clone()
                }
            }
            Self::BudgetTokens { .. } => vec![
                "off".to_owned(),
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "max".to_owned(),
            ],
        }
    }

    /// Normalize a user-requested level against what this model actually supports.
    /// Returns `None` if reasoning is unsupported or explicitly disabled (`off`/`none`).
    #[must_use]
    pub fn clamp_level(&self, requested: &str) -> Option<String> {
        let req = requested.trim().to_ascii_lowercase();
        if req.is_empty() || req == "off" || req == "none" {
            return None;
        }
        match self {
            Self::None => None,
            Self::Toggle => Some("high".to_owned()),
            Self::BudgetTokens { .. } => {
                let norm = match req.as_str() {
                    "minimal" | "low" => "low",
                    "medium" | "standard" => "medium",
                    "high" | "xhigh" => "high",
                    "max" => "max",
                    _ => "high",
                };
                Some(norm.to_owned())
            }
            Self::Effort { values } => {
                if values.is_empty() {
                    return Some(req);
                }
                if let Some(exact) = values.iter().find(|v| v.eq_ignore_ascii_case(&req)) {
                    return Some(exact.clone());
                }
                // The next level below, or the lowest one above. Never more
                // than that: a higher level costs more.
                let rank = |v: &str| {
                    let v = if v.eq_ignore_ascii_case("standard") {
                        "medium"
                    } else {
                        v
                    };
                    EFFORT_LADDER.iter().position(|l| l.eq_ignore_ascii_case(v))
                };
                let wanted = rank(&req).unwrap_or(EFFORT_LADDER.len());
                let known = || values.iter().filter_map(|v| rank(v).map(|r| (r, v)));
                known()
                    .filter(|(r, _)| *r <= wanted)
                    .max_by_key(|(r, _)| *r)
                    .or_else(|| known().min_by_key(|(r, _)| *r))
                    .map(|(_, v)| v.clone())
            }
        }
    }
}

const EFFORT_LADDER: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// Whether a provider streams readable reasoning text for a
/// model, or only opaque (encrypted) reasoning. Serialized as
/// the snake-case strings the UI picker consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningVisibility {
    /// The provider streams readable thinking/summary text.
    #[default]
    Text,
    /// The model reasons but the provider returns only encrypted
    /// content (e.g. Meta Muse on Vertex): the UI shows the
    /// reasoning-token count instead of thinking text.
    EncryptedOnly,
    /// The model/wire exposes no reasoning control at all
    /// (non-reasoning model, or a wire with no effort field).
    None,
}

impl ReasoningVisibility {
    /// Stable lowercase name (`text` | `encrypted_only` | `none`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::EncryptedOnly => "encrypted_only",
            Self::None => "none",
        }
    }
}

/// Enriched metadata for one model across any provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    /// Wire model ID (e.g. `claude-sonnet-4-6`, `gpt-5.5`).
    pub id: String,
    /// Pretty human-readable display name (e.g. `Claude Sonnet 4.6`).
    pub name: String,
    /// Short one-line description.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// Context window size in tokens (when known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u64>,
    /// Max output tokens (when known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u64>,
    /// Input price USD / 1M tokens (when known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_input: Option<f64>,
    /// Output price USD / 1M tokens (when known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_output: Option<f64>,
    /// Whether tool calling is supported.
    #[serde(default = "default_true")]
    pub tool_call: bool,
    /// Whether multimodal attachments (images/PDFs) are supported.
    #[serde(default)]
    pub attachment: bool,
    /// Exact reasoning capability for this model.
    pub reasoning: ReasoningSupport,
    /// Selectable UI/CLI levels derived from `reasoning`.
    pub reasoning_levels: Vec<String>,
    /// Effort words this model accepts on its wire (spec shape:
    /// `[]` when reasoning is unsupported or the wire has no
    /// effort field). Derived from `reasoning` by
    /// [`ModelInfo::with_capability_fields`] unless a discovery
    /// entry overrides it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<String>,
    /// Whether reasoning text is visible for this model
    /// (`text` / `encrypted_only` / `none`).
    #[serde(default)]
    pub reasoning_visibility: ReasoningVisibility,
    /// Requested level → wire value actually sent, for the
    /// levels the wire caps (`max → xhigh`, `max → high`).
    /// Only non-identity mappings are recorded; the UI shows
    /// them instead of silently downgrading.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reasoning_wire_map: BTreeMap<String, String>,
    /// Release date string (YYYY-MM-DD) for newest-first sorting.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release_date: String,
}

impl ModelInfo {
    /// Derive `reasoning_efforts`, `reasoning_visibility` and
    /// `reasoning_wire_map` from `reasoning` + `wire` (a
    /// `WireKind` snake-case name, `""` when unknown) unless a
    /// discovery entry already set them. Unsupported reasoning is
    /// `none`, everything else streams text. The wire map
    /// records only non-identity caps (`max → xhigh` on chat
    /// wires, `max → high` on most Gemini models) so the UI
    /// never silently downgrades.
    pub fn with_capability_fields(mut self, wire: &str) -> Self {
        if self.reasoning_efforts.is_empty() && self.reasoning.is_supported() {
            self.reasoning_efforts = self
                .reasoning
                .selectable_levels()
                .into_iter()
                .filter(|v| !v.eq_ignore_ascii_case("off") && !v.eq_ignore_ascii_case("none"))
                .collect();
        }
        if !self.reasoning.is_supported() || self.reasoning_efforts.is_empty() {
            self.reasoning_visibility = ReasoningVisibility::None;
        } else if self.reasoning_visibility == ReasoningVisibility::None {
            self.reasoning_visibility = ReasoningVisibility::Text;
        }
        if self.reasoning.is_supported() && !wire.trim().is_empty() {
            // The wire in use decides, not the one the catalog names.
            self.reasoning_wire_map.clear();
            for word in ["xhigh", "max"] {
                if let Ok(Some(level)) = crate::effort::parse_effort(word) {
                    let sent = crate::effort::mapped_wire_value(wire, &self.id, level);
                    if sent != word {
                        self.reasoning_wire_map
                            .insert(word.to_owned(), sent.to_owned());
                    }
                }
            }
        }
        self
    }
}

const fn default_true() -> bool {
    true
}

/// One provider parsed from `models.dev/api.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicProviderEntry {
    /// Provider slug (`anthropic`, `openai`, `openrouter`, `nano-gpt`, ...).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Inferred wire transport.
    pub wire: WireKind,
    /// API base URL (may be empty for cloud/region-driven providers).
    #[serde(default)]
    pub base_url: String,
    /// Primary env var name (empty if keyless/custom).
    #[serde(default)]
    pub env_var: String,
    /// Additional env var aliases.
    #[serde(default)]
    pub alt_env_vars: Vec<String>,
    /// Documentation URL.
    #[serde(default)]
    pub doc: String,
    /// Models sorted newest-first / flagship-first.
    #[serde(default)]
    pub models: Vec<ModelInfo>,
}

/// Parsed snapshot of `models.dev/api.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelsDevCatalog {
    /// Unix timestamp (seconds) when this snapshot was synced.
    pub synced_at_unix: i64,
    /// Providers keyed by slug.
    pub providers: BTreeMap<String, DynamicProviderEntry>,
}

impl ModelsDevCatalog {
    /// Path to `<data-dir>/models-dev-cache.json`.
    #[must_use]
    pub fn cache_path(data_dir: &Path) -> PathBuf {
        data_dir.join(MODELS_DEV_CACHE_FILE)
    }

    /// Load a cached parsed snapshot from disk (returns empty default if absent/corrupt).
    #[must_use]
    pub fn load_cached(data_dir: &Path) -> Self {
        let path = Self::cache_path(data_dir);
        // D14: never buffer an unbounded cache file either.
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_MODELS_DEV_RESPONSE_BYTES as u64) {
            return Self::default();
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str::<Self>(&raw)
            .unwrap_or_default()
            .without_git_tokens()
    }

    /// Drop GitHub Models, and ignore git tokens as provider keys: many
    /// machines have `GITHUB_TOKEN` set for git, which made a provider
    /// look connected that the user never set up.
    fn without_git_tokens(mut self) -> Self {
        let is_git = |v: &str| matches!(v, "GITHUB_TOKEN" | "GH_TOKEN");
        self.providers.remove("github-models");
        for p in self.providers.values_mut() {
            p.alt_env_vars.retain(|v| !is_git(v));
            if is_git(&p.env_var) {
                p.env_var = if p.alt_env_vars.is_empty() {
                    String::new()
                } else {
                    p.alt_env_vars.remove(0)
                };
            }
        }
        self
    }

    /// Whether the on-disk cache file is missing or older than `ttl`.
    #[must_use]
    pub fn is_stale(data_dir: &Path, ttl: Duration) -> bool {
        let path = Self::cache_path(data_dir);
        let Ok(meta) = std::fs::metadata(&path) else {
            return true;
        };
        let Ok(modified) = meta.modified() else {
            return true;
        };
        SystemTime::now()
            .duration_since(modified)
            .map(|age| age >= ttl)
            .unwrap_or(true)
    }

    /// Save parsed snapshot atomically to `<data-dir>/models-dev-cache.json`.
    pub fn save_cached(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir {}: {e}", data_dir.display())))?;
        let path = Self::cache_path(data_dir);
        let tmp = path.with_extension("json.tmp");
        let json = serde_json::to_string(self)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize models-dev cache: {e}")))?;
        std::fs::write(&tmp, json)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, &path)
            .map_err(|e| PrimeCortexError::Storage(format!("rename {}: {e}", path.display())))?;
        Ok(())
    }

    /// Fetch `models.dev/api.json` from `url`, parse all providers & models, and persist cache.
    ///
    /// The response is size-capped WHILE downloading
    /// ([`MAX_MODELS_DEV_RESPONSE_BYTES`]): a declared or actual
    /// oversize body is rejected without buffering it whole (D14).
    pub async fn sync_from_url(url: &str, data_dir: &Path) -> Result<Self> {
        use futures::StreamExt as _;
        let client =
            crate::http_client::http_client_with_request_timeout(Some(Duration::from_secs(20)))?;
        let send = client
            .get(url)
            .header("Accept", "application/json")
            .header("User-Agent", "primecortex/0.9")
            .send();
        let resp = tokio::time::timeout(Duration::from_secs(20), send)
            .await
            .map_err(|_| PrimeCortexError::Provider("models.dev fetch timed out".into()))?
            .map_err(|e| PrimeCortexError::Provider(format!("models.dev fetch failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(PrimeCortexError::Provider(format!(
                "models.dev returned HTTP {}",
                resp.status()
            )));
        }
        if let Some(len) = resp.content_length()
            && len > MAX_MODELS_DEV_RESPONSE_BYTES as u64
        {
            return Err(PrimeCortexError::Provider(format!(
                "models.dev response too large: {len} bytes exceeds {MAX_MODELS_DEV_RESPONSE_BYTES}"
            )));
        }
        let mut bytes: Vec<u8> = Vec::new();
        let mut stream = Box::pin(resp.bytes_stream());
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .map_err(|e| PrimeCortexError::Provider(format!("models.dev read failed: {e}")))?;
            if bytes.len() + chunk.len() > MAX_MODELS_DEV_RESPONSE_BYTES {
                return Err(PrimeCortexError::Provider(format!(
                    "models.dev response exceeds {MAX_MODELS_DEV_RESPONSE_BYTES} bytes"
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        let catalog = Self::parse_raw_json(&body)?;
        catalog.save_cached(data_dir)?;
        Ok(catalog)
    }

    /// Parse raw `models.dev/api.json` payload into a structured [`ModelsDevCatalog`].
    pub fn parse_raw_json(raw: &str) -> Result<Self> {
        let root: BTreeMap<String, serde_json::Value> = serde_json::from_str(raw)
            .map_err(|e| PrimeCortexError::Provider(format!("models.dev json parse: {e}")))?;
        // D14 validation: bounded catalog shape, not unbounded trust.
        if root.len() > MAX_MODELS_DEV_PROVIDERS {
            return Err(PrimeCortexError::Provider(format!(
                "models.dev catalog has {} providers, exceeding the {MAX_MODELS_DEV_PROVIDERS} bound",
                root.len()
            )));
        }
        let mut providers = BTreeMap::new();
        for (pid, val) in root {
            let Some(obj) = val.as_object() else {
                continue;
            };
            let id = obj
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&pid)
                .to_owned();
            let name = obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_owned();
            let npm = obj.get("npm").and_then(|v| v.as_str()).unwrap_or("");
            let base_url = obj
                .get("api")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let doc = obj
                .get("doc")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let env_list: Vec<String> = obj
                .get("env")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let env_var = env_list.first().cloned().unwrap_or_default();
            let alt_env_vars = if env_list.len() > 1 {
                env_list[1..].to_vec()
            } else {
                Vec::new()
            };
            let wire = infer_wire_kind(&id, npm);

            let mut models = Vec::new();
            if let Some(mobj) = obj.get("models").and_then(|v| v.as_object()) {
                if mobj.len() > MAX_MODELS_DEV_MODELS_PER_PROVIDER {
                    return Err(PrimeCortexError::Provider(format!(
                        "models.dev provider {id} has {} models, exceeding the {MAX_MODELS_DEV_MODELS_PER_PROVIDER} bound",
                        mobj.len()
                    )));
                }
                for (mid, mval) in mobj {
                    if let Some(info) = parse_model_entry(mid, mval) {
                        models.push(info);
                    }
                }
            }
            // Sort newest release_date first, then alphabetical by display name.
            models.sort_by(|a, b| {
                b.release_date
                    .cmp(&a.release_date)
                    .then_with(|| a.name.cmp(&b.name))
            });

            providers.insert(
                id.clone(),
                DynamicProviderEntry {
                    id,
                    name,
                    wire,
                    base_url,
                    env_var,
                    alt_env_vars,
                    doc,
                    models,
                },
            );
        }
        let synced_at_unix = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok(Self {
            synced_at_unix,
            providers,
        }
        .without_git_tokens())
    }

    /// Look up rich model capability metadata for `(provider_id, model_id)`.
    /// Exact-provider only (PROV-22): model ids collide across
    /// providers, and another provider's entry (effort levels,
    /// context, cost) must never describe this provider's model.
    #[must_use]
    pub fn find_model(&self, provider_id: &str, model_id: &str) -> Option<&ModelInfo> {
        self.providers
            .get(provider_id)
            .and_then(|p| p.models.iter().find(|m| m.id == model_id))
    }

    /// Total provider count in this snapshot.
    #[must_use]
    pub fn provider_count(&self) -> usize {
        self.providers.len()
    }

    /// Total model count across all providers in this snapshot.
    #[must_use]
    pub fn model_count(&self) -> usize {
        self.providers.values().map(|p| p.models.len()).sum()
    }
}

/// Infer PrimeCortex [`WireKind`] from a `models.dev` provider id and `npm` SDK package.
#[must_use]
pub fn infer_wire_kind(provider_id: &str, npm: &str) -> WireKind {
    let pid = provider_id.to_ascii_lowercase();
    let pkg = npm.to_ascii_lowercase();
    if pid.contains("bedrock") || pkg.contains("amazon-bedrock") {
        WireKind::Bedrock
    } else if pid == "anthropic" || pkg == "@ai-sdk/anthropic" {
        WireKind::Messages
    } else if pid == "google" || pid.contains("vertex") || pkg.contains("@ai-sdk/google") {
        WireKind::Gemini
    } else if pid == "openai" || pid == "openai-codex" || pkg == "@ai-sdk/openai" {
        WireKind::Responses
    } else {
        WireKind::ChatCompletions
    }
}

fn parse_model_entry(fallback_id: &str, val: &serde_json::Value) -> Option<ModelInfo> {
    let obj = val.as_object()?;
    let id = obj
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_id)
        .trim()
        .to_owned();
    // D14 validation: entries without a usable id are skipped,
    // never indexed under an empty key.
    if id.is_empty() {
        return None;
    }
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| pretty_model_name(&id));
    let description = obj
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    // D14 validation: zero limits and negative/non-finite costs
    // are treated as unknown (None), never propagated as facts.
    let context_limit = obj
        .get("limit")
        .and_then(|l| l.get("context"))
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0);
    let output_limit = obj
        .get("limit")
        .and_then(|l| l.get("output"))
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0);
    let cost_input = obj
        .get("cost")
        .and_then(|c| c.get("input"))
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n >= 0.0);
    let cost_output = obj
        .get("cost")
        .and_then(|c| c.get("output"))
        .and_then(|v| v.as_f64())
        .filter(|n| n.is_finite() && *n >= 0.0);
    let tool_call = obj
        .get("tool_call")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let attachment = obj
        .get("attachment")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let release_date = obj
        .get("release_date")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let reasoning_flag = obj
        .get("reasoning")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let reasoning = parse_reasoning_options(
        &id,
        reasoning_flag,
        obj.get("reasoning_options").and_then(|v| v.as_array()),
    );
    let reasoning_levels = reasoning.selectable_levels();
    let info = ModelInfo {
        id,
        name,
        description,
        context_limit,
        output_limit,
        cost_input,
        cost_output,
        tool_call,
        attachment,
        reasoning,
        reasoning_levels,
        reasoning_efforts: Vec::new(),
        reasoning_visibility: ReasoningVisibility::Text,
        reasoning_wire_map: BTreeMap::new(),
        release_date,
    };
    Some(info.with_capability_fields(""))
}

fn parse_reasoning_options(
    model_id: &str,
    reasoning_flag: bool,
    options: Option<&Vec<serde_json::Value>>,
) -> ReasoningSupport {
    if !reasoning_flag {
        return ReasoningSupport::None;
    }
    if let Some(arr) = options {
        for opt in arr {
            let Some(kind) = opt.get("type").and_then(|v| v.as_str()) else {
                continue;
            };
            match kind {
                "effort" => {
                    let values: Vec<String> = opt
                        .get("values")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    return ReasoningSupport::Effort { values };
                }
                "budget_tokens" => {
                    let min = opt.get("min").and_then(|v| v.as_u64()).unwrap_or(1024) as u32;
                    let max = opt.get("max").and_then(|v| v.as_u64()).unwrap_or(64_000) as u32;
                    return ReasoningSupport::BudgetTokens { min, max };
                }
                "toggle" => return ReasoningSupport::Toggle,
                _ => {}
            }
        }
    }
    // Reasoning is true, but `reasoning_options` was empty (e.g. always-on R1 or
    // older catalog entry) — fall back to family-accurate heuristic.
    infer_reasoning_support(model_id)
}

/// Deterministic offline heuristic for a model's reasoning capabilities when
/// `models.dev` has not yet been synced.
#[must_use]
pub fn infer_reasoning_support(model_id: &str) -> ReasoningSupport {
    let m = model_id.to_ascii_lowercase();
    // Explicit non-reasoning models
    if m.contains("non-reasoning")
        || m == "gpt-chat-latest"
        || m.ends_with("/gpt-chat-latest")
        || m.contains("gpt-4o")
        || m.contains("gpt-4.1")
        || m.contains("claude-3-5")
        || m.contains("claude-3.5")
        || m.contains("llama-3.3")
        || m.contains("mistral-large")
        || m.contains("deepseek-chat")
        || m.contains("deepseek-v3")
        || m.contains("command-a")
        || m.contains("fake-model")
    {
        return ReasoningSupport::None;
    }
    // Meta Muse (Vertex MetaMuseResponses): native effort
    // ladder incl. `max`; reasoning text itself is encrypted.
    if m.starts_with("meta/muse-") || m.starts_with("muse-") || m.contains("/muse-") {
        return ReasoningSupport::Effort {
            values: vec![
                "minimal".to_owned(),
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
                "max".to_owned(),
            ],
        };
    }
    // GPT-5.x / 6.x generations accept `max` on Responses.
    if m.contains("gpt-5.6")
        || m.contains("gpt-5.7")
        || m.contains("gpt-5.8")
        || m.contains("gpt-5.9")
        || m.contains("gpt-6")
    {
        return ReasoningSupport::Effort {
            values: vec![
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
                "max".to_owned(),
            ],
        };
    }
    // OpenAI GPT-5.x / o-series
    if m.contains("gpt-5") {
        return ReasoningSupport::Effort {
            values: vec![
                "none".to_owned(),
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
            ],
        };
    }
    if m == "o1"
        || m == "o3"
        || m.starts_with("o3-")
        || m.starts_with("o4-")
        || m.contains("/o3")
        || m.contains("/o4-")
        || m.starts_with("gpt-5")
        || m.contains("/gpt-5")
        || m.starts_with("gpt-6")
        || m.contains("/gpt-6")
    {
        let mut values = vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()];
        if m.contains("gpt-5") || m.contains("gpt-6") {
            values.push("xhigh".to_owned());
        }
        return ReasoningSupport::Effort { values };
    }
    // Claude 5.x (Sonnet 5.5/5.6, Opus 5.x, Haiku 5.5, Fable 5.x) & Opus 4.7/4.8 adaptive effort API
    if crate::effort::anthropic_uses_adaptive_thinking(&m) {
        return ReasoningSupport::Effort {
            values: vec![
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
                "max".to_owned(),
            ],
        };
    }
    // Claude Sonnet 4.x / Opus 4.x / Haiku 4.5 / 3.7 thinking budget
    if m.contains("claude-sonnet-4")
        || m.contains("claude-opus-4")
        || m.contains("claude-haiku-4-5")
        || m.contains("claude-3-7")
        || m.contains("claude-3.7")
    {
        return ReasoningSupport::BudgetTokens {
            min: 1024,
            max: 64_000,
        };
    }
    if m.contains("gemini-helium") {
        return ReasoningSupport::Effort {
            values: ["minimal", "low", "medium", "high", "xhigh"]
                .map(str::to_owned)
                .to_vec(),
        };
    }
    // Gemini 2.5 / 3 / 4 thinking budget
    if m.contains("gemini-2.5") || m.contains("gemini-3") || m.contains("gemini-4") {
        return ReasoningSupport::BudgetTokens {
            min: 0,
            max: 24_576,
        };
    }
    // Qwen3 / MiniMax / GLM / DeepSeek R1 / Grok-3-mini / DeepSeek V4
    if m.contains("deepseek-r1")
        || m.contains("deepseek-reasoner")
        || m.contains("deepseek-v4")
        || m.contains("qwen3")
        || m.contains("qwen-3")
        || m.contains("qwq")
        || m.contains("minimax-m")
        || m.contains("glm-5")
        || m.contains("grok-3-mini")
        || m.contains("grok-4")
        || m.contains("kimi-k2")
    {
        return ReasoningSupport::Toggle;
    }
    ReasoningSupport::None
}

/// Produce a clean human-readable display name from a raw model slug.
#[must_use]
pub fn pretty_model_name(model_id: &str) -> String {
    let bare = model_id
        .rsplit('/')
        .next()
        .unwrap_or(model_id)
        .trim_start_matches("eu.")
        .trim_start_matches("us.")
        .trim_start_matches("apac.")
        .trim_start_matches("anthropic.")
        .trim_end_matches("-v1:0");
    // Strip trailing YYYYMMDD date stamp if present.
    let cleaned = if bare.len() > 9 {
        // SAFETY-UTF8: `bare.len() - 9` is only taken when the final 9
        // bytes are ASCII (`-` + 8 digits, checked below), so the cut
        // is a char boundary — the digits/`-` tail is 1-byte each.
        #[allow(clippy::string_slice)]
        let tail = &bare[bare.len() - 9..];
        if tail.starts_with('-')
            && tail.chars().skip(1).all(|c| c.is_ascii_digit())
            && tail.len() == 9
        {
            // SAFETY-UTF8: as above, the trailing 9 bytes are ASCII.
            primecortex_types::text::truncate_bytes(bare, bare.len() - 9)
        } else {
            bare
        }
    } else {
        bare
    };
    let mut parts = Vec::new();
    for seg in cleaned.split('-') {
        if seg.is_empty() {
            continue;
        }
        let nice = match seg.to_ascii_lowercase().as_str() {
            "gpt" => "GPT".to_owned(),
            "ai" => "AI".to_owned(),
            "r1" => "R1".to_owned(),
            "v3" => "V3".to_owned(),
            "v4" => "V4".to_owned(),
            "o1" | "o3" | "o4" => seg.to_ascii_lowercase(),
            "deepseek" => "DeepSeek".to_owned(),
            "openrouter" => "OpenRouter".to_owned(),
            "qwen" => "Qwen".to_owned(),
            "glm" => "GLM".to_owned(),
            "minimax" => "MiniMax".to_owned(),
            _ => {
                let mut ch = seg.chars();
                match ch.next() {
                    Some(first) => format!("{}{}", first.to_ascii_uppercase(), ch.as_str()),
                    None => String::new(),
                }
            }
        };
        parts.push(nice);
    }
    if parts.is_empty() {
        model_id.to_owned()
    } else {
        parts.join(" ")
    }
}

/// Enrich a [`ModelInfo`] for `provider_id`: wire mapping plus
/// provider/wire overrides (e.g. Mistral partner models on
/// Vertex speak a wire with no effort field, so reasoning is
/// honestly `none` there even when the model family reasons
/// elsewhere). Discovery entries may override the fields
/// afterwards via [`ModelInfo::with_capability_fields`].
#[must_use]
pub fn model_info_for_provider(provider_id: &str, wire: &str, mut info: ModelInfo) -> ModelInfo {
    let pid = provider_id.trim().to_ascii_lowercase();
    let vertex_wire = (wire == "vertex" || matches!(pid.as_str(), "google-vertex" | "vertex"))
        .then(|| crate::vertex::VertexWire::infer_for_model(&info.id));
    // Neither Mistral's rawPredict nor Bedrock's Converse has a field for
    // the effort, so the picker must not offer one.
    if wire == "bedrock" || vertex_wire == Some(crate::vertex::VertexWire::MistralRawPredict) {
        info.reasoning_efforts = Vec::new();
        info.reasoning_levels = Vec::new();
        info.reasoning_visibility = ReasoningVisibility::None;
        info.reasoning_wire_map = BTreeMap::new();
        return info;
    }
    info = info.with_capability_fields(wire);
    // Vertex returns Muse's reasoning encrypted; other hosts may not.
    if vertex_wire == Some(crate::vertex::VertexWire::MetaMuseResponses) {
        info.reasoning_visibility = ReasoningVisibility::EncryptedOnly;
    }
    info
}

/// Build a [`ModelInfo`] for a raw model slug using `catalog` if cached,
/// or deterministic offline heuristics otherwise.
#[must_use]
pub fn resolve_model_info(
    catalog: Option<&ModelsDevCatalog>,
    provider_id: &str,
    model_id: &str,
) -> ModelInfo {
    let wire = catalog
        .and_then(|cat| cat.providers.get(provider_id))
        .map_or("", |p| p.wire.as_str());
    let mut info = if let Some(cat) = catalog
        && let Some(found) = cat.find_model(provider_id, model_id)
    {
        found.clone()
    } else {
        let reasoning = infer_reasoning_support(model_id);
        let reasoning_levels = reasoning.selectable_levels();
        ModelInfo {
            id: model_id.to_owned(),
            name: pretty_model_name(model_id),
            description: String::new(),
            context_limit: None,
            output_limit: None,
            cost_input: None,
            cost_output: None,
            tool_call: true,
            attachment: false,
            reasoning,
            reasoning_levels,
            reasoning_efforts: Vec::new(),
            reasoning_visibility: ReasoningVisibility::Text,
            reasoning_wire_map: BTreeMap::new(),
            release_date: String::new(),
        }
    };
    info = model_info_for_provider(provider_id, wire, info);
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JSON: &str = r#"{
        "anthropic": {
            "id": "anthropic",
            "name": "Anthropic",
            "npm": "@ai-sdk/anthropic",
            "api": "https://api.anthropic.com/v1",
            "env": ["ANTHROPIC_API_KEY"],
            "models": {
                "claude-opus-4-8": {
                    "id": "claude-opus-4-8",
                    "name": "Claude Opus 4.8",
                    "description": "Top Claude Opus tier",
                    "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["low", "medium", "high", "xhigh", "max"]}],
                    "tool_call": true,
                    "attachment": true,
                    "release_date": "2026-05-28",
                    "limit": {"context": 1000000, "output": 128000},
                    "cost": {"input": 5.0, "output": 25.0}
                },
                "claude-sonnet-4-6": {
                    "id": "claude-sonnet-4-6",
                    "name": "Claude Sonnet 4.6",
                    "reasoning": true,
                    "reasoning_options": [{"type": "budget_tokens", "min": 1024, "max": 63999}],
                    "release_date": "2026-02-17",
                    "limit": {"context": 409600, "output": 128000}
                }
            }
        },
        "openai": {
            "id": "openai",
            "name": "OpenAI",
            "npm": "@ai-sdk/openai",
            "api": "https://api.openai.com/v1",
            "env": ["OPENAI_API_KEY"],
            "models": {
                "gpt-4o": {
                    "id": "gpt-4o",
                    "name": "GPT-4o",
                    "reasoning": false,
                    "release_date": "2024-05-13"
                },
                "gpt-5.5": {
                    "id": "gpt-5.5",
                    "name": "GPT-5.5",
                    "reasoning": true,
                    "reasoning_options": [{"type": "effort", "values": ["none", "low", "medium", "high", "xhigh"]}],
                    "release_date": "2026-04-23"
                }
            }
        }
    }"#;

    #[test]
    fn parses_providers_models_and_exact_reasoning_options() {
        let cat = ModelsDevCatalog::parse_raw_json(SAMPLE_JSON).expect("parse sample");
        assert_eq!(cat.provider_count(), 2);
        assert_eq!(cat.model_count(), 4);

        let opus = cat
            .find_model("anthropic", "claude-opus-4-8")
            .expect("opus");
        assert_eq!(opus.name, "Claude Opus 4.8");
        assert_eq!(opus.context_limit, Some(1_000_000));
        assert_eq!(
            opus.reasoning_levels,
            vec!["low", "medium", "high", "xhigh", "max"]
        );

        let sonnet = cat
            .find_model("anthropic", "claude-sonnet-4-6")
            .expect("sonnet");
        assert!(matches!(
            sonnet.reasoning,
            ReasoningSupport::BudgetTokens {
                min: 1024,
                max: 63999
            }
        ));
        assert_eq!(
            sonnet.reasoning_levels,
            vec!["off", "low", "medium", "high", "max"]
        );

        let gpt4o = cat.find_model("openai", "gpt-4o").expect("gpt-4o");
        assert!(!gpt4o.reasoning.is_supported());
        assert!(gpt4o.reasoning_levels.is_empty());

        let gpt55 = cat.find_model("openai", "gpt-5.5").expect("gpt-5.5");
        assert_eq!(gpt55.reasoning.clamp_level("max").as_deref(), Some("xhigh"));
        assert_eq!(gpt55.reasoning.clamp_level("off"), None);
    }

    #[test]
    fn find_model_never_borrows_another_providers_entry() {
        // PROV-22 regression: gpt-4o exists under openai only;
        // asking anthropic for it must miss, not borrow openai's
        // reasoning/context/cost metadata.
        let cat = ModelsDevCatalog::parse_raw_json(SAMPLE_JSON).expect("parse sample");
        assert!(cat.find_model("openai", "gpt-4o").is_some());
        assert!(cat.find_model("anthropic", "gpt-4o").is_none());
        assert!(cat.find_model("missing-provider", "gpt-4o").is_none());
        let resolved = resolve_model_info(Some(&cat), "anthropic", "gpt-4o");
        assert_eq!(resolved.id, "gpt-4o");
        assert!(resolved.context_limit.is_none());
    }

    #[test]
    fn offline_heuristics_distinguish_reasoning_and_non_reasoning_models() {
        assert!(!infer_reasoning_support("gpt-4o").is_supported());
        assert!(!infer_reasoning_support("gpt-4.1").is_supported());
        assert!(infer_reasoning_support("o3").is_supported());
        assert!(infer_reasoning_support("gemini-2.5-pro").is_supported());
        assert!(infer_reasoning_support("claude-sonnet-4-20250514").is_supported());
        assert_eq!(
            pretty_model_name("eu.anthropic.claude-sonnet-4-20250514-v1:0"),
            "Claude Sonnet 4"
        );
    }

    #[test]
    fn a_missing_level_becomes_the_next_lower_one() {
        let pick = |values: &[&str], wanted: &str| {
            ReasoningSupport::Effort {
                values: values.iter().map(|v| (*v).to_owned()).collect(),
            }
            .clamp_level(wanted)
        };
        let gemini = ["low", "medium", "high"];
        assert_eq!(pick(&gemini, "max").as_deref(), Some("high"));
        assert_eq!(pick(&gemini, "minimal").as_deref(), Some("low"));
        let gap = ["none", "minimal", "medium", "high"];
        assert_eq!(pick(&gap, "low").as_deref(), Some("minimal"));
        assert_eq!(pick(&gap, "standard").as_deref(), Some("medium"));
        assert_eq!(pick(&gap, "off"), None);
        assert_eq!(pick(&["none"], "high"), None);
    }

    #[test]
    fn capability_fields_and_provider_overrides() {
        // Non-reasoning ids never offer a reasoning control,
        // whatever the provider calls them.
        for id in [
            "xai/grok-4.20-non-reasoning",
            "gpt-chat-latest",
            "openai/gpt-chat-latest",
        ] {
            let info = resolve_model_info(None, "google-vertex", id);
            assert!(info.reasoning_efforts.is_empty(), "{id}");
            assert_eq!(info.reasoning_visibility, ReasoningVisibility::None, "{id}");
        }
        // Meta Muse: full effort ladder, encrypted-only text.
        // Hermetic: an explicit empty catalog, so a synced real
        // models.dev cache on this machine cannot change the wire.
        let empty = ModelsDevCatalog::default();
        let muse = resolve_model_info(Some(&empty), "google-vertex", "meta/muse-ember-1.1");
        assert_eq!(
            muse.reasoning_visibility,
            ReasoningVisibility::EncryptedOnly
        );
        assert_eq!(
            muse.reasoning_efforts.first().map(String::as_str),
            Some("minimal")
        );
        assert_eq!(
            muse.reasoning_efforts.last().map(String::as_str),
            Some("max")
        );
        assert!(
            muse.reasoning_wire_map.is_empty(),
            "no wire known at resolve time -> no mapping invented: {muse:?}"
        );
        assert_eq!(
            resolve_model_info(Some(&empty), "other", "meta/muse-ember-1.1").reasoning_visibility,
            ReasoningVisibility::Text,
            "only Vertex is known to encrypt it"
        );
        let bedrock = resolve_model_info(Some(&empty), "x", "anthropic.claude-opus-5-6-v1:0");
        let bedrock = model_info_for_provider("x", "bedrock", bedrock);
        assert!(bedrock.reasoning_levels.is_empty());
        // With the vertex wire named, muse `max` is native there.
        let muse_v = model_info_for_provider("google-vertex", "vertex", muse);
        assert!(
            muse_v.reasoning_wire_map.is_empty(),
            "vertex muse sends max verbatim"
        );
        // Mistral partner models on Vertex have no effort field.
        let mistral = resolve_model_info(None, "google-vertex", "mistralai/mistral-medium-3");
        assert!(mistral.reasoning_efforts.is_empty());
        assert_eq!(mistral.reasoning_visibility, ReasoningVisibility::None);
        // GPT-5.5 (catalog): efforts exclude `none`; wire map
        // shows the chat cap instead of hiding it.
        let cat = ModelsDevCatalog::parse_raw_json(SAMPLE_JSON).expect("parse sample");
        let gpt55 = resolve_model_info(Some(&cat), "openai", "gpt-5.5");
        assert!(!gpt55.reasoning_efforts.iter().any(|v| v == "none"));
        assert_eq!(
            gpt55.reasoning_wire_map.get("max").map(String::as_str),
            Some("xhigh"),
            "responses wire caps gpt-5.5 max at xhigh: {gpt55:?}"
        );
        // Older cache JSON without the new fields still loads.
        let old: ModelInfo = serde_json::from_str(
            r#"{"id":"gpt-4o","name":"GPT-4o","tool_call":true,"reasoning":{"kind":"none"},"reasoning_levels":[]}"#,
        )
        .expect("old cache shape");
        assert!(old.reasoning_efforts.is_empty());
        assert_eq!(old.reasoning_visibility, ReasoningVisibility::Text);
        assert!(old.reasoning_wire_map.is_empty());
    }

    #[test]
    fn cache_roundtrip_persists_catalog() {
        let dir = std::env::temp_dir().join(format!("pc-models-dev-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cat = ModelsDevCatalog::parse_raw_json(SAMPLE_JSON).expect("parse");
        cat.save_cached(&dir).expect("save");
        assert!(!ModelsDevCatalog::is_stale(&dir, MODELS_DEV_TTL));
        let loaded = ModelsDevCatalog::load_cached(&dir);
        assert_eq!(loaded.provider_count(), 2);
        assert_eq!(loaded.model_count(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_tokens_do_not_connect_providers() {
        let raw = r#"{"github-models":{"id":"github-models","env":["GITHUB_TOKEN"],"models":{"m":{"id":"m"}}},
            "github-copilot":{"id":"github-copilot","env":["GITHUB_TOKEN"],"models":{"m":{"id":"m"}}},
            "x":{"id":"x","env":["GH_TOKEN","X_KEY"],"models":{"m":{"id":"m"}}}}"#;
        let check = |cat: &ModelsDevCatalog| {
            assert!(!cat.providers.contains_key("github-models"));
            assert_eq!(cat.providers["github-copilot"].env_var, "");
            assert_eq!(cat.providers["x"].env_var, "X_KEY");
        };
        let cat = ModelsDevCatalog::parse_raw_json(raw).expect("parse");
        check(&cat);
        // A cache written by an older version is cleaned as well.
        let dir = std::env::temp_dir().join(format!("pc-models-dev-git-{}", std::process::id()));
        let mut old = cat.clone();
        let mut entry = old.providers["github-copilot"].clone();
        entry.env_var = "GITHUB_TOKEN".into();
        old.providers.insert("github-copilot".into(), entry.clone());
        old.providers.insert("github-models".into(), entry);
        old.save_cached(&dir).expect("save");
        check(&ModelsDevCatalog::load_cached(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_validates_limits_costs_and_empty_ids() {
        // D14 regression: zero limits / negative costs become
        // unknown; empty-id models are skipped, not indexed.
        let raw = r#"{"p":{"id":"p","models":{"good":{"id":"good","limit":{"context":0,"output":128},"cost":{"input":-1.5,"output":2.0}},"bad":{"id":"  "}}}}"#;
        let cat = ModelsDevCatalog::parse_raw_json(raw).expect("parse");
        assert_eq!(cat.model_count(), 1);
        let m = cat.find_model("p", "good").expect("good model");
        assert_eq!(m.context_limit, None);
        assert_eq!(m.output_limit, Some(128));
        assert_eq!(m.cost_input, None);
        assert_eq!(m.cost_output, Some(2.0));
    }

    #[test]
    fn parse_rejects_provider_flood_beyond_bound() {
        // D14 regression: an absurd provider count is an error,
        // not an unbounded in-memory catalog.
        let mut raw = String::from("{");
        for i in 0..(MAX_MODELS_DEV_PROVIDERS + 1) {
            if i > 0 {
                raw.push(',');
            }
            raw.push_str(&format!(r#""p{i}":{{"id":"p{i}","models":{{}}}}"#));
        }
        raw.push('}');
        assert!(ModelsDevCatalog::parse_raw_json(&raw).is_err());
    }
}
