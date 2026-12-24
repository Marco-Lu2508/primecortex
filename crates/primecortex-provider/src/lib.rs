//! Provider trait + OpenAI-compatible, Responses, Anthropic, Bedrock, Gemini + deterministic fake.
//!
//! Live defaults use standard public endpoints (OpenRouter, Anthropic, OpenAI,
//! Google Gemini, Amazon Bedrock, local Ollama/LM Studio, or custom gateways).
//! Tests must only use [`FakeProvider`] — never the network, never a real key.
//!
//! Hardening: [`retry`] (exponential backoff + jitter for 429/5xx,
//! configurable, testable via a sleeper seam), per-request timeouts,
//! [`ProviderEvent::Done`] usage aggregation via [`UsageAccounting`], and
//! model listing via [`Provider::list_models`] (OpenAI-compatible
//! `GET /models` for the HTTP provider; `Unsupported` where a provider
//! cannot list).
//!
//! Embeddings live in [`embeddings`] (`Embedder` trait + deterministic
//! `FakeEmbedder` + OpenAI-compatible client) for hybrid memory recall.

pub mod airgap;
pub mod anthropic;
pub mod azure_foundry;
pub mod bedrock;
pub mod catalog;
pub mod cost;
pub mod effort;
pub mod embeddings;
pub mod env_template;
pub mod fake;
pub mod frame_ring;
pub mod gemini;
pub mod gemini_duplex;
pub mod gemini_live;
mod gemini_schema;
pub mod http_client;
pub mod idempotency;
pub mod live_session;
pub mod live_standard;
pub mod media_guard;
pub mod models_dev;
pub mod oauth;
pub mod oauth_refresh;
pub mod openai_compatible;
pub mod openai_realtime;
pub mod outbound_guard;
pub mod perception;
pub mod probe;
pub mod residency;
pub mod responses;
pub mod retry;
pub mod routing;
pub mod served;
pub mod side_call;
pub mod slug;
pub mod sse;
pub mod tls;
pub mod vertex;
pub mod vertex_token_cache;
mod vision_support;
pub mod wire_error;
mod wire_names;

pub use airgap::{AirGapPolicy, sha256_hex_bytes, verify_sha256_manifest};
pub use env_template::{expand_env_templates, expand_env_templates_lossy, expand_env_with};
pub use frame_ring::{FrameMeta, FrameRingBuffer};
pub use outbound_guard::{check_env_outbound_policy, check_outbound_policy};
pub use perception::{PerceptionMode, resolve_perception_mode};
pub use probe::{OllamaModelInfo, probe_ollama, probe_openai_models};
pub use residency::{
    DataClassification, DataResidencyPolicy, ProviderLocality, infer_provider_locality,
};
pub use side_call::{
    SIDE_CALL_FLOOR, SIDE_CALL_RETRY_CAP, SideCallOutcome, run_side_call, side_call_budget,
    side_call_budget_for,
};
pub use slug::{canonical_provider_slug, provider_slugs_equal};
pub use vision_support::{is_image_refusal, without_images};

use async_trait::async_trait;
use futures::stream::Stream;
use primecortex_types::{Message, Result, ToolDefinition};
use std::pin::Pin;

/// One streamed provider event.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    /// Incremental assistant text.
    TextDelta(String),
    /// Incremental reasoning text (when the provider exposes it).
    ThinkingDelta(String),
    /// Opaque provider thought signature (Gemini 3/4 `thoughtSignature`),
    /// optionally bound to a specific tool call ID so multi-step tool calls
    /// round-trip cleanly on Vertex AI and Gemini API.
    ThoughtSignature {
        /// Opaque signature string.
        signature: String,
        /// Bound `ToolCallRequest::id` when emitted on a `functionCall` part.
        tool_call_id: Option<String>,
    },
    /// A complete tool call was assembled.
    ToolCall(crate::ToolCallRequest),
    /// The turn finished; `finish_reason` is canonical provider wording
    /// (`stop` for every clean terminal reason, `tool_calls` when the
    /// model stopped to call tools — see [`canonical_finish_reason`]).
    /// Agents must treat a stream that ends WITHOUT a `Done` as not
    /// cleanly finished, never as `stop`.
    Done {
        /// Provider finish reason.
        finish_reason: String,
        /// Total input tokens, when reported.
        prompt_tokens: Option<u32>,
        /// Total output tokens, when reported.
        completion_tokens: Option<u32>,
    },
    /// Cache accounting for this step, when the wire reports it
    /// (Masterplan 1.3). Emitted immediately before [`ProviderEvent::Done`]
    /// by wires that know the numbers — today only the Anthropic
    /// Messages wire (`cache_read_input_tokens` /
    /// `cache_creation_input_tokens` in its usage object). Wires without
    /// cache reporting emit no such event at all: absence means "not
    /// reported" (honest `None` downstream), never an implicit zero.
    /// [`UsageAccounting::observe`] folds it into [`Usage`]; the agent
    /// loop also surfaces the read count on its step facts.
    CacheUsage {
        /// Input tokens served from the prompt cache, when reported.
        cache_read_input_tokens: Option<u32>,
        /// Input tokens written into the prompt cache, when reported.
        cache_creation_input_tokens: Option<u32>,
    },
    /// Reasoning-token count for this step, when the wire reports
    /// one (`output_tokens_details.reasoning_tokens` on Responses,
    /// `completion_tokens_details.reasoning_tokens` on chat wires,
    /// `thoughtsTokenCount` on Gemini, `thinking_tokens` on
    /// Anthropic). Emitted immediately before [`ProviderEvent::Done`]
    /// by wires that know the number; absence means "not reported"
    /// (honest `None` downstream), never an implicit zero.
    ///
    /// Reasoning tokens are a SUBSET of the completion tokens the
    /// same turn reports — [`UsageAccounting::observe`] folds them
    /// into [`Usage::reasoning_tokens`] only, never into completion,
    /// so totals never double-count. Workspace consumers use this
    /// to show an honest "thought (N tokens, provider gives no
    /// plain text)" note when a turn reasoned but streamed no
    /// [`ProviderEvent::ThinkingDelta`] text (encrypted-only models).
    ReasoningUsage {
        /// Reasoning tokens consumed by this step, when reported.
        reasoning_tokens: Option<u32>,
    },
    /// Which provider/model actually served this call (D7): emitted
    /// first by fallback/pool wrappers for the answering child, so
    /// attribution follows the serving model, never the failed
    /// primary. Unwrapped providers emit none; `observe` records it.
    ServedBy {
        /// Serving provider slug.
        provider: String,
        /// Serving model id.
        model: String,
    },
}

/// A tool call as streamed by a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallRequest {
    /// Call id.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// JSON arguments.
    pub arguments: serde_json::Value,
}

/// Object key marking tool arguments whose streamed JSON could not be
/// parsed (truncated/corrupt fragments). The value is the raw argument
/// text. Providers emit this marker instead of silently dispatching a
/// fabricated `null`; the agent turns a marked call into a tool-error
/// result WITHOUT dispatching it (see [`malformed_arguments_detail`]).
pub const MALFORMED_ARGUMENTS_KEY: &str = "__primecortex_malformed_arguments";

/// Canonicalise one wire-specific terminal finish reason.
///
/// Clean terminal reasons from every wire (`stop`, `end_turn`, `STOP`,
/// `completed`, `complete`, Anthropic/Bedrock `stop_sequence`) map to
/// the canonical `"stop"`. Tool-call terminals (`tool_calls`,
/// `tool_use`, legacy `function_call`) stay distinct as `"tool_calls"`
/// so callers can tell "model stopped to call tools" apart from a
/// clean text stop. Everything else (truncation reasons such as
/// `length`/`max_tokens`, safety stops, unknown wording) passes
/// through trimmed+lowercased — never silently upgraded to `stop`.
#[must_use]
pub fn canonical_finish_reason(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stop" | "end_turn" | "completed" | "complete" | "stop_sequence" => "stop".to_owned(),
        "tool_calls" | "tool_use" | "function_call" => "tool_calls".to_owned(),
        other => other.to_owned(),
    }
}

/// Parse one assembled tool-argument string.
///
/// Empty/whitespace-only input (a legitimate no-argument call) yields
/// an empty object. Valid JSON passes through unchanged. Anything else
/// (truncated or corrupt fragments) yields a marked object
/// `{__primecortex_malformed_arguments: <raw>}` — never `null` — so the
/// agent can refuse the dispatch honestly instead of running the tool
/// with invented arguments.
#[must_use]
pub fn parse_tool_arguments(raw: &str) -> serde_json::Value {
    if raw.trim().is_empty() {
        return serde_json::json!({});
    }
    match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => serde_json::json!({ MALFORMED_ARGUMENTS_KEY: raw }),
    }
}

/// The malformed-arguments detail of a call's arguments, when the call
/// must NOT be dispatched: the marked raw text for marker objects, or
/// an empty detail for a literal `null` (missing/truncated arguments
/// from a provider that did not go through [`parse_tool_arguments`]).
/// `None` for ordinary arguments.
#[must_use]
pub fn malformed_arguments_detail(arguments: &serde_json::Value) -> Option<String> {
    if let Some(raw) = arguments
        .get(MALFORMED_ARGUMENTS_KEY)
        .and_then(|v| v.as_str())
    {
        return Some(raw.to_owned());
    }
    if arguments.is_null() {
        return Some(String::new());
    }
    None
}

/// Request handed to a provider for one model turn.
#[derive(Debug, Clone)]
pub struct CompletionRequest {
    /// System/developer instructions.
    pub system: String,
    /// Conversation so far (excluding `system`).
    pub messages: Vec<Message>,
    /// Tools available this turn.
    pub tools: Vec<ToolDefinition>,
    /// Reasoning effort passed through when supported (`max` by default).
    pub reasoning_effort: String,
    /// Max output tokens hint.
    pub max_tokens: Option<u32>,
    /// Structured-output format to request, when set.
    ///
    /// Passed through verbatim (never reshaped) on wires that know the
    /// field: `response_format` on the OpenAI-compatible chat wire and
    /// `text.format` on the Responses wire — a strict `json_schema`
    /// object travels unchanged. `None` (the default everywhere today)
    /// writes no field at all, keeping bodies bit-identical.
    ///
    /// Wires without a native equivalent honestly ignore the value:
    /// the Anthropic Messages API has no `response_format` field
    /// (structured output there goes through tool schemas), and the
    /// Bedrock/Gemini/Fake transports do not send one either. Ignoring
    /// is documented, never faked — see `docs/PROVIDER-MATRIX.md`.
    pub response_format: Option<serde_json::Value>,
}

/// `PRIMECORTEX_PROMPT_CACHE_KEY` value for the OpenAI-compatible and
/// Responses wires, when set (trimmed, non-empty).
///
/// Read once at provider construction (same env-at-build pattern as
/// `SSL_CERT_FILE` in the OpenAI-compatible transport); the key is a
/// cache-routing hint, not a credential, and is never logged.
fn prompt_cache_key_from_env() -> Option<String> {
    cache_key_from(std::env::var("PRIMECORTEX_PROMPT_CACHE_KEY").ok())
}

/// Whether `PRIMECORTEX_PROMPT_CACHE=1` opts the Anthropic/Bedrock wires into
/// prompt-caching markers (`cache_control` / `cachePoint`). Read once at construction.
fn prompt_cache_enabled_from_env() -> bool {
    cache_enabled_from(std::env::var("PRIMECORTEX_PROMPT_CACHE").ok().as_deref())
}

/// Optional `PRIMECORTEX_PROMPT_CACHE_TTL` value (`"1h"` or `"5m"`), trimmed.
fn prompt_cache_ttl_from_env() -> Option<String> {
    std::env::var("PRIMECORTEX_PROMPT_CACHE_TTL")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| v == "1h" || v == "5m")
}

fn cache_key_from(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn cache_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Debug marker for a secret-bearing string field: the secret
/// itself is never printed, an empty value stays visibly empty.
pub(crate) fn redacted_debug(value: &str) -> &str {
    if value.is_empty() { "" } else { "<redacted>" }
}

/// Read a non-empty environment variable (the one implementation
/// shared by the Gemini/Bedrock/catalog env readers, D20 dedupe).
pub(crate) fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Base64URL without padding (RFC 4648 §5) — the single
/// implementation shared by OAuth PKCE and Vertex JWT signing
/// (D20 dedupe).
pub(crate) fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

/// Aggregated token usage across one or more turns.
///
/// Providers report usage per turn on [`ProviderEvent::Done`]; callers fold
/// events into this counter (see [`UsageAccounting::record`]) so a session
/// totals prompt/completion tokens even when individual turns omit them.
/// Cache counts fold in from [`ProviderEvent::CacheUsage`] events the same
/// way (Masterplan 1.3); only wires that report them (today: Anthropic)
/// move the cache fields — every other wire leaves them at zero with
/// `cache_turns_reported == 0`, which [`Usage::cache_rate`] reads as
/// "no data", never as a measured 0%.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Sum of reported prompt (input) tokens. This is the *uncached*
    /// subset on every wire (PROV-10): Anthropic/Bedrock report it
    /// disjoint from cache counts, and Gemini-shaped wires
    /// (promptTokenCount/cached subset, OpenAI-partner prompt_tokens
    /// with cached_tokens details) subtract the cached subset at
    /// parse time so `prompt + cache_read + cache_creation` is the
    /// total input processed, never double-counted.
    pub prompt_tokens: u64,
    /// Sum of reported completion (output) tokens.
    pub completion_tokens: u64,
    /// Turns that reported usage in at least one direction.
    pub turns_reported: u64,
    /// Sum of reported `cache_read_input_tokens` across steps that
    /// reported cache usage (Anthropic today; 0 elsewhere).
    pub cache_read_input_tokens: u64,
    /// Sum of reported `cache_creation_input_tokens` across steps that
    /// reported cache usage (Anthropic today; 0 elsewhere).
    pub cache_creation_input_tokens: u64,
    /// Steps that reported at least one cache field. `0` means no wire
    /// in this accounting ever reported cache numbers — the honest
    /// "unknown" state behind [`Usage::cache_rate`] returning `None`.
    pub cache_turns_reported: u64,
    /// Sum of reported reasoning tokens across steps (subset of
    /// `completion_tokens`, never added on top — see
    /// [`ProviderEvent::ReasoningUsage`]). `0` when no wire reported
    /// reasoning counts.
    pub reasoning_tokens: u64,
    /// Steps that reported a reasoning-token count.
    pub reasoning_turns_reported: u64,
}

impl Usage {
    /// Total tokens (prompt + completion).
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }

    /// Fold one `Done` event's usage into the totals.
    pub fn add(&mut self, prompt_tokens: Option<u32>, completion_tokens: Option<u32>) {
        if prompt_tokens.is_some() || completion_tokens.is_some() {
            self.turns_reported += 1;
        }
        self.prompt_tokens += u64::from(prompt_tokens.unwrap_or(0));
        self.completion_tokens += u64::from(completion_tokens.unwrap_or(0));
    }

    /// Fold one step's cache usage into the totals. A step counts as
    /// cache-reported when at least one of the two fields is present;
    /// a missing field contributes zero to its own sum but does not
    /// hide the step's other reported field.
    pub fn add_cache(
        &mut self,
        cache_read_input_tokens: Option<u32>,
        cache_creation_input_tokens: Option<u32>,
    ) {
        if cache_read_input_tokens.is_some() || cache_creation_input_tokens.is_some() {
            self.cache_turns_reported += 1;
        }
        self.cache_read_input_tokens += u64::from(cache_read_input_tokens.unwrap_or(0));
        self.cache_creation_input_tokens += u64::from(cache_creation_input_tokens.unwrap_or(0));
    }

    /// Fold one step's reasoning-token count into the totals. The
    /// count is a subset of the completion tokens already folded
    /// from `Done`; it is tracked beside them, never added on top.
    pub fn add_reasoning(&mut self, reasoning_tokens: Option<u32>) {
        if let Some(n) = reasoning_tokens {
            self.reasoning_turns_reported += 1;
            self.reasoning_tokens += u64::from(n);
        }
    }

    /// Cache-read share of all input tokens processed:
    /// `read / (read + uncached + creation)`, where `uncached` is
    /// [`Usage::prompt_tokens`] (on Anthropic — the only wire reporting
    /// cache counts today — `input_tokens` is exactly that uncached
    /// subset, disjoint from read/creation).
    ///
    /// Returns `None` when no step ever reported cache usage or the
    /// denominator is zero — "unknown", never a faked 0.0.
    #[must_use]
    pub fn cache_rate(&self) -> Option<f64> {
        if self.cache_turns_reported == 0 {
            return None;
        }
        let denominator =
            self.cache_read_input_tokens + self.prompt_tokens + self.cache_creation_input_tokens;
        if denominator == 0 {
            return None;
        }
        Some(self.cache_read_input_tokens as f64 / denominator as f64)
    }
}

/// Accumulates usage from a stream of [`ProviderEvent`]s.
///
/// Feed every event through [`UsageAccounting::observe`]; `Done` events
/// fold their token counts and `CacheUsage` events their cache counts
/// into [`UsageAccounting::usage`]. All other events are ignored by
/// design (they carry no usage).
#[derive(Debug, Default, Clone)]
pub struct UsageAccounting {
    usage: Usage,
    served_provider: Option<String>,
    served_model: Option<String>,
}

impl UsageAccounting {
    /// New empty accounting.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            usage: Usage {
                prompt_tokens: 0,
                completion_tokens: 0,
                turns_reported: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_turns_reported: 0,
                reasoning_tokens: 0,
                reasoning_turns_reported: 0,
            },
            served_provider: None,
            served_model: None,
        }
    }

    /// Observe one provider event.
    pub fn observe(&mut self, event: &ProviderEvent) {
        match event {
            ProviderEvent::Done {
                prompt_tokens,
                completion_tokens,
                ..
            } => {
                self.usage.add(*prompt_tokens, *completion_tokens);
            }
            ProviderEvent::CacheUsage {
                cache_read_input_tokens,
                cache_creation_input_tokens,
            } => {
                self.usage
                    .add_cache(*cache_read_input_tokens, *cache_creation_input_tokens);
            }
            ProviderEvent::ReasoningUsage { reasoning_tokens } => {
                self.usage.add_reasoning(*reasoning_tokens);
            }
            ProviderEvent::ServedBy { provider, model } => {
                self.served_provider = Some(provider.clone());
                self.served_model = Some(model.clone());
            }
            ProviderEvent::TextDelta(_)
            | ProviderEvent::ThinkingDelta(_)
            | ProviderEvent::ThoughtSignature { .. }
            | ProviderEvent::ToolCall(_) => {}
        }
    }

    /// Accumulated totals so far.
    #[must_use]
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    /// Reset to zero.
    pub fn reset(&mut self) {
        self.usage = Usage::default();
        self.served_provider = None;
        self.served_model = None;
    }
}

/// One model as reported by a provider's model listing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    /// Model id, e.g. `anthropic/claude-sonnet-4`.
    pub id: String,
    /// Owning organization, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
}

/// A model provider. Object-safe via `Arc<dyn Provider>`.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Provider slug, e.g. `openrouter`.
    fn slug(&self) -> &str;
    /// Default model id for this provider.
    fn default_model(&self) -> &str;

    /// Whether this provider writes prompt-cache breakpoints whose TTL
    /// a keepalive request could renew (Masterplan 1.3). Default
    /// `false`: only the Anthropic wire opts in (its
    /// `PRIMECORTEX_PROMPT_CACHE=1` ephemeral `cache_control`
    /// breakpoints expire after 5 minutes). OpenAI-compatible
    /// `prompt_cache_key` routing is a hint, not a TTL breakpoint
    /// contract, so it honestly stays `false` here.
    fn prompt_cache_enabled(&self) -> bool {
        false
    }

    /// Stream one assistant turn.
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>>;

    /// List models this provider exposes.
    ///
    /// Default: `Unsupported` (honest capability reporting — never fake a
    /// catalogue). The OpenAI-compatible provider overrides this with
    /// `GET /models`.
    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        Err(primecortex_types::PrimeCortexError::Unsupported(format!(
            "provider {} does not support model listing",
            self.slug()
        )))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reasoning_usage_folds_as_subset_never_added() {
        let mut a = UsageAccounting::new();
        a.observe(&ProviderEvent::ReasoningUsage {
            reasoning_tokens: Some(30),
        });
        a.observe(&ProviderEvent::ReasoningUsage {
            reasoning_tokens: None,
        });
        a.observe(&ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(10),
            completion_tokens: Some(40),
        });
        let u = a.usage();
        assert_eq!(u.reasoning_tokens, 30);
        assert_eq!(u.reasoning_turns_reported, 1);
        assert_eq!(
            u.completion_tokens, 40,
            "reasoning is already inside completion"
        );
        assert_eq!(u.total(), 50);
    }

    use super::*;

    #[test]
    fn cache_env_helpers_require_explicit_opt_in() {
        assert_eq!(cache_key_from(None), None);
        assert_eq!(cache_key_from(Some(String::new())), None);
        assert_eq!(cache_key_from(Some("  ".to_owned())), None);
        assert_eq!(
            cache_key_from(Some("route-a".to_owned())),
            Some("route-a".to_owned())
        );
        assert!(!cache_enabled_from(None));
        assert!(!cache_enabled_from(Some("0")));
        assert!(!cache_enabled_from(Some("true")));
        assert!(cache_enabled_from(Some("1")));
    }

    #[test]
    fn usage_aggregates_done_events() {
        let mut a = UsageAccounting::new();
        a.observe(&ProviderEvent::TextDelta("hi".into()));
        a.observe(&ProviderEvent::Done {
            finish_reason: "stop".into(),
            prompt_tokens: Some(10),
            completion_tokens: Some(4),
        });
        a.observe(&ProviderEvent::Done {
            finish_reason: "stop".into(),
            prompt_tokens: Some(20),
            completion_tokens: None,
        });
        a.observe(&ProviderEvent::Done {
            finish_reason: "stop".into(),
            prompt_tokens: None,
            completion_tokens: None,
        });
        let u = a.usage();
        assert_eq!(u.prompt_tokens, 30);
        assert_eq!(u.completion_tokens, 4);
        assert_eq!(u.total(), 34);
        assert_eq!(u.turns_reported, 2);
        a.reset();
        assert_eq!(a.usage().total(), 0);
    }

    #[test]
    fn usage_cache_accounting_and_rate() {
        let mut a = UsageAccounting::new();
        // No wire reported cache usage yet: rate is unknown (None),
        // never a faked zero.
        a.observe(&ProviderEvent::Done {
            finish_reason: "stop".into(),
            prompt_tokens: Some(100),
            completion_tokens: Some(4),
        });
        assert_eq!(a.usage().cache_turns_reported, 0);
        assert_eq!(a.usage().cache_rate(), None);

        // Anthropic-shaped step: uncached 100 (Done), read 800 +
        // creation 50 (CacheUsage just before Done).
        a.observe(&ProviderEvent::CacheUsage {
            cache_read_input_tokens: Some(800),
            cache_creation_input_tokens: Some(50),
        });
        a.observe(&ProviderEvent::Done {
            finish_reason: "stop".into(),
            prompt_tokens: Some(100),
            completion_tokens: Some(4),
        });
        let u = a.usage();
        assert_eq!(u.cache_read_input_tokens, 800);
        assert_eq!(u.cache_creation_input_tokens, 50);
        assert_eq!(u.cache_turns_reported, 1);
        // Rate uses cumulative prompt (200 uncached over both steps):
        // 800 / (800 + 200 + 50).
        let rate = u.cache_rate().expect("cache data present");
        assert!((rate - 800.0 / 1050.0).abs() < 1e-12, "rate {rate}");

        // A cache event with both fields absent folds nothing and does
        // not count as a reported step.
        a.observe(&ProviderEvent::CacheUsage {
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        });
        assert_eq!(a.usage().cache_turns_reported, 1);
        assert_eq!(a.usage().cache_read_input_tokens, 800);
        a.reset();
        assert_eq!(a.usage().cache_rate(), None);
    }

    #[test]
    fn cache_rate_requires_data_and_nonzero_denominator() {
        let mut u = Usage::default();
        assert_eq!(u.cache_rate(), None);
        u.add_cache(Some(0), Some(0));
        assert_eq!(u.cache_turns_reported, 1);
        // Reported, but every input count is zero: still no rate.
        assert_eq!(u.cache_rate(), None);
        u.add(Some(10), None);
        assert_eq!(u.cache_rate(), Some(0.0));
    }

    #[test]
    fn canonical_finish_reason_maps_every_wire() {
        for raw in [
            "stop",
            "end_turn",
            "STOP",
            "completed",
            "complete",
            "stop_sequence",
        ] {
            assert_eq!(canonical_finish_reason(raw), "stop", "{raw}");
        }
        for raw in ["tool_calls", "tool_use", "function_call"] {
            assert_eq!(canonical_finish_reason(raw), "tool_calls", "{raw}");
        }
        // Truncation / unknown wording is never upgraded to a clean stop.
        assert_eq!(canonical_finish_reason("length"), "length");
        assert_eq!(canonical_finish_reason("MAX_TOKENS"), "max_tokens");
        assert_eq!(canonical_finish_reason(""), "");
        assert_eq!(canonical_finish_reason("  Stop  "), "stop");
    }

    #[test]
    fn parse_tool_arguments_marks_truncated_json_never_null() {
        assert_eq!(
            parse_tool_arguments(r#"{"path":"a.txt"}"#),
            serde_json::json!({"path": "a.txt"})
        );
        assert_eq!(parse_tool_arguments(""), serde_json::json!({}));
        assert_eq!(parse_tool_arguments("  "), serde_json::json!({}));
        let marked = parse_tool_arguments(r#"{"path":"#);
        assert_eq!(
            marked,
            serde_json::json!({ MALFORMED_ARGUMENTS_KEY: r#"{"path":"# })
        );
        assert_eq!(
            malformed_arguments_detail(&marked).as_deref(),
            Some(r#"{"path":"#)
        );
        assert_eq!(
            malformed_arguments_detail(&serde_json::Value::Null),
            Some(String::new())
        );
        assert_eq!(
            malformed_arguments_detail(&serde_json::json!({"path": "a"})),
            None
        );
    }

    #[tokio::test]
    async fn fake_reports_unsupported_listing() {
        use crate::fake::FakeProvider;
        let p = FakeProvider::text_only("x");
        let err = p.list_models().await.expect_err("unsupported");
        assert!(
            matches!(err, primecortex_types::PrimeCortexError::Unsupported(_)),
            "got {err:?}"
        );
    }
}
