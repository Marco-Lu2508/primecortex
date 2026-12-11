//! Provider trait + OpenAI-compatible client + deterministic fake.
//!
//! Live default: Muse Ember 1.1 via any OpenAI-compatible endpoint
//! (LutzRouter / OpenRouter). Tests must only use [`FakeProvider`] —
//! never the network, never a real key.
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

pub mod anthropic;
pub mod bedrock;
pub mod embeddings;
pub mod fake;
pub mod gemini;
pub mod openai_compatible;
pub mod probe;
pub mod responses;
pub mod retry;
pub mod routing;
pub mod sse;

pub use probe::{OllamaModelInfo, probe_ollama, probe_openai_models};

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

/// Whether `PRIMECORTEX_PROMPT_CACHE=1` opts the Anthropic wire into
/// `cache_control: ephemeral` markers. Read once at construction.
fn prompt_cache_enabled_from_env() -> bool {
    cache_enabled_from(std::env::var("PRIMECORTEX_PROMPT_CACHE").ok().as_deref())
}

fn cache_key_from(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn cache_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// Aggregated token usage across one or more turns.
///
/// Providers report usage per turn on [`ProviderEvent::Done`]; callers fold
/// events into this counter (see [`UsageAccounting::record`]) so a session
/// totals prompt/completion tokens even when individual turns omit them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Sum of reported prompt (input) tokens.
    pub prompt_tokens: u64,
    /// Sum of reported completion (output) tokens.
    pub completion_tokens: u64,
    /// Turns that reported usage in at least one direction.
    pub turns_reported: u64,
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
}

/// Accumulates usage from a stream of [`ProviderEvent`]s.
///
/// Feed every event through [`UsageAccounting::observe`]; `Done` events
/// fold their token counts into [`UsageAccounting::usage`]. Non-`Done`
/// events are ignored by design (they carry no usage).
#[derive(Debug, Default, Clone, Copy)]
pub struct UsageAccounting {
    usage: Usage,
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
            },
        }
    }

    /// Observe one provider event.
    pub fn observe(&mut self, event: &ProviderEvent) {
        if let ProviderEvent::Done {
            prompt_tokens,
            completion_tokens,
            ..
        } = event
        {
            self.usage.add(*prompt_tokens, *completion_tokens);
        }
    }

    /// Accumulated totals so far.
    #[must_use]
    pub const fn usage(&self) -> Usage {
        self.usage
    }

    /// Reset to zero.
    pub fn reset(&mut self) {
        self.usage = Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            turns_reported: 0,
        };
    }
}

/// One model as reported by a provider's model listing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    /// Model id, e.g. `meta/muse-ember-1.1`.
    pub id: String,
    /// Owning organization, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owned_by: Option<String>,
}

/// A model provider. Object-safe via `Arc<dyn Provider>`.
#[async_trait]
pub trait Provider: Send + Sync {
    /// Provider slug, e.g. `lutzrouter`.
    fn slug(&self) -> &str;
    /// Default model id for this provider.
    fn default_model(&self) -> &str;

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
