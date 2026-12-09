//! Provider trait + OpenAI-compatible client + deterministic fake.
//!
//! Live default: Muse Ember 1.1 via any OpenAI-compatible endpoint
//! (LutzRouter / OpenRouter). Tests must only use [`FakeProvider`] —
//! never the network, never a real key.

pub mod fake;
pub mod openai_compatible;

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
}
