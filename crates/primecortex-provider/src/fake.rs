//! Deterministic fake provider for tests and evals (no network, no keys).

use super::{CompletionRequest, Provider, ProviderEvent};
use async_trait::async_trait;
use futures::stream::{self, Stream};
use primecortex_types::Result;
use std::pin::Pin;

/// Scripted provider: replays fixed text/tool events per turn.
#[derive(Debug, Clone)]
pub struct FakeProvider {
    slug: String,
    model: String,
    /// Text streamed on every turn.
    pub text: String,
    /// Tool calls streamed on the first turn.
    pub tool_calls: Vec<super::ToolCallRequest>,
}

impl FakeProvider {
    /// A fake that answers with fixed text and no tools.
    #[must_use]
    pub fn text_only(text: impl Into<String>) -> Self {
        Self {
            slug: "fake".to_owned(),
            model: "fake-model".to_owned(),
            text: text.into(),
            tool_calls: Vec::new(),
        }
    }
}

#[async_trait]
impl Provider for FakeProvider {
    fn slug(&self) -> &str {
        &self.slug
    }

    fn default_model(&self) -> &str {
        &self.model
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
        let _ = req;
        let mut events = Vec::new();
        if !self.text.is_empty() {
            events.push(Ok(ProviderEvent::TextDelta(self.text.clone())));
        }
        for call in &self.tool_calls {
            events.push(Ok(ProviderEvent::ToolCall(call.clone())));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(stream::iter(events)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn fake_streams_text_then_done() {
        let p = FakeProvider::text_only("hello from fake");
        let req = CompletionRequest {
            system: String::new(),
            messages: vec![],
            tools: vec![],
            reasoning_effort: "max".to_owned(),
            max_tokens: None,
            response_format: None,
        };
        let mut s = p.stream(req).await.expect("stream");
        let first = s.next().await.expect("event").expect("ok");
        assert_eq!(
            first,
            ProviderEvent::TextDelta("hello from fake".to_owned())
        );
    }
}
