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
pub mod openai_compatible;
pub mod responses;
pub mod retry;
pub mod routing;
pub mod sse;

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
    /// The turn finished; `finish_reason` is provider wording (`stop`, ...).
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
