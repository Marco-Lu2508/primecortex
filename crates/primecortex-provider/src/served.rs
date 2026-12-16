//! Served-provider tagging (D7): the wrapper-side half of the
//! per-call served-provider contract.
//!
//! [`crate::routing::FallbackProvider`] and
//! [`crate::routing::CredentialPoolProvider`] know which child
//! actually answered a call; the primary's slug/model must never be
//! reported for a fallback's work, because usage, cost and the
//! ledger price the *serving* model (billing rule: never attribute
//! a call to a cheaper model than the one that served it).
//! [`prepend_served_by`] tags the answering child's stream with a
//! leading [`ProviderEvent::ServedBy`]; [`UsageAccounting`] records
//! it (see the getters below) and [`crate::cost`] prices it.

use crate::{ProviderEvent, UsageAccounting};
use futures::StreamExt;
use futures::stream::Stream;
use primecortex_types::Result;
use std::pin::Pin;

impl UsageAccounting {
    /// Slug of the provider that actually served the latest tagged
    /// call (D7), when a wrapper emitted [`ProviderEvent::ServedBy`].
    /// `None` for direct (unwrapped) providers — callers fall back
    /// to the provider's own slug, never to a failed primary.
    #[must_use]
    pub fn served_provider(&self) -> Option<&str> {
        self.served_provider.as_deref()
    }

    /// Model id of the provider that actually served the latest
    /// tagged call (D7). `None` alongside [`Self::served_provider`]
    /// when no served-by event was observed.
    #[must_use]
    pub fn served_model(&self) -> Option<&str> {
        self.served_model.as_deref()
    }
}

/// Prepend the [`ProviderEvent::ServedBy`] tag for the child that
/// answered (`provider`/`model` are that child's own slug and
/// default model, copied at wrap time) to its stream. The tag is a
/// plain `Ok` item ahead of every child event, including errors.
pub(crate) fn prepend_served_by(
    stream: Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>,
    provider: &str,
    model: &str,
) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> {
    let tag = Ok(ProviderEvent::ServedBy {
        provider: provider.to_owned(),
        model: model.to_owned(),
    });
    Box::pin(futures::stream::once(async move { tag }).chain(stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::FallbackProvider;
    use crate::{CompletionRequest, Provider};
    use async_trait::async_trait;
    use futures::StreamExt;
    use primecortex_types::{Message, PrimeCortexError};
    use std::sync::Arc;

    /// Provider stub with a fixed slug/model: either fails at
    /// stream-open with a fixed status, or serves text + usage.
    struct Stub {
        slug: &'static str,
        model: &'static str,
        fail_status: Option<u16>,
    }

    #[async_trait]
    impl Provider for Stub {
        fn slug(&self) -> &str {
            self.slug
        }

        fn default_model(&self) -> &str {
            self.model
        }

        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> Result<Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>> {
            if let Some(status) = self.fail_status {
                return Err(PrimeCortexError::ProviderDetailed {
                    status: Some(status),
                    message: format!("status {status}"),
                });
            }
            let events = vec![
                Ok(ProviderEvent::TextDelta("served".to_owned())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1000),
                    completion_tokens: Some(500),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }

    fn req() -> CompletionRequest {
        CompletionRequest {
            system: String::new(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            reasoning_effort: String::new(),
            max_tokens: None,
            response_format: None,
        }
    }

    #[tokio::test]
    async fn fallback_reports_the_serving_provider_not_the_failed_primary() {
        // D7 red/green: primary (cheap slug/model) fails transiently,
        // fallback serves — the stream's first event and the usage
        // accounting must name the FALLBACK, never the primary.
        let fb = FallbackProvider::new(vec![
            Arc::new(Stub {
                slug: "cheap-primary",
                model: "cheap-model",
                fail_status: Some(503),
            }) as Arc<dyn Provider>,
            Arc::new(Stub {
                slug: "exp-fallback",
                model: "exp-model",
                fail_status: None,
            }),
        ]);
        // Wrapper identity stays the primary's (slug()/default_model
        // delegate to hop 1) — only the per-call tag tells the truth.
        assert_eq!(fb.slug(), "cheap-primary");
        let mut stream = fb.stream(req()).await.expect("fallback serves");
        let mut accounting = UsageAccounting::new();
        let mut first = None;
        while let Some(ev) = stream.next().await {
            let ev = ev.expect("event item");
            if first.is_none() {
                first = Some(ev.clone());
            }
            accounting.observe(&ev);
        }
        assert_eq!(
            first,
            Some(ProviderEvent::ServedBy {
                provider: "exp-fallback".to_owned(),
                model: "exp-model".to_owned(),
            }),
            "first event must tag the serving fallback"
        );
        assert_eq!(accounting.served_provider(), Some("exp-fallback"));
        assert_eq!(accounting.served_model(), Some("exp-model"));
        assert_eq!(accounting.usage().prompt_tokens, 1000);
    }

    #[tokio::test]
    async fn pool_reports_the_answering_child() {
        // CredentialPoolProvider tags the child that answered (same
        // slug/model across keys, but the tag is still emitted so
        // consumers see one uniform contract).
        use crate::routing::CredentialPoolProvider;
        let pool = CredentialPoolProvider::new(
            "pooled".to_owned(),
            "pooled-model".to_owned(),
            vec![
                Arc::new(Stub {
                    slug: "pooled",
                    model: "pooled-model",
                    fail_status: Some(401),
                }) as Arc<dyn Provider>,
                Arc::new(Stub {
                    slug: "pooled",
                    model: "pooled-model",
                    fail_status: None,
                }),
            ],
        );
        let mut stream = pool.stream(req()).await.expect("second key serves");
        let first = stream.next().await.expect("tag event").expect("ok");
        assert_eq!(
            first,
            ProviderEvent::ServedBy {
                provider: "pooled".to_owned(),
                model: "pooled-model".to_owned(),
            }
        );
    }
}
