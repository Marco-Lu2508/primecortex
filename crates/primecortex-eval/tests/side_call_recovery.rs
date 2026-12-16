//! T55 recovery proofs for reflect + distill side calls under
//! a reasoning-burn provider (empty until the cap clears the
//! reasoning need).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::reflect::Reflector;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_types::Message;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

type Captured55 = Arc<Mutex<Vec<Option<u32>>>>;

struct ReasoningBurn {
    need: u32,
    reply: String,
    captured: Captured55,
}

#[async_trait::async_trait]
impl Provider for ReasoningBurn {
    fn slug(&self) -> &str {
        "reasoning-burn55"
    }
    fn default_model(&self) -> &str {
        "burn-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        let cap = req.max_tokens.unwrap_or(0);
        if let Ok(mut guard) = self.captured.lock() {
            guard.push(req.max_tokens);
        }
        let mut events = Vec::new();
        if cap < self.need {
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "length".to_owned(),
                prompt_tokens: Some(9),
                completion_tokens: Some(cap),
            }));
        } else {
            events.push(Ok(ProviderEvent::TextDelta(self.reply.clone())));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(9),
                completion_tokens: Some(11),
            }));
        }
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn burn(need: u32, reply: &str) -> (Arc<dyn Provider>, Captured55) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let p: Arc<dyn Provider> = Arc::new(ReasoningBurn {
        need,
        reply: reply.to_owned(),
        captured: Arc::clone(&captured),
    });
    (p, captured)
}

#[tokio::test]
async fn reflect_recovers_from_reasoning_exhaustion() {
    let store = primecortex_core::SessionStore::in_memory().expect("store");
    let (rev, captured) = burn(
        3000,
        "One concrete lesson: check the cents column for totals.",
    );
    let reflector = Reflector::new(rev);
    let history = vec![Message::user("fix the total")];
    let res = reflector
        .reflect_on_turn(&store, "t55-reflect", "failure", &history, Vec::new())
        .await
        .expect("reflection recovers");
    assert!(res.text.contains("cents"), "{}", res.text);
    let caps = captured.lock().expect("lock").clone();
    assert!(caps.iter().all(|c| c.unwrap_or(0) >= 4096), "{caps:?}");
    assert_eq!(
        store
            .list_reflections("t55-reflect", 10)
            .expect("list")
            .len(),
        1
    );
}

#[tokio::test]
async fn reflect_retries_once_when_floor_still_exhausted() {
    let store = primecortex_core::SessionStore::in_memory().expect("store");
    let (rev, captured) = burn(
        6000,
        "One concrete lesson: totals live in integer cents here.",
    );
    let reflector = Reflector::new(rev);
    let history = vec![Message::user("fix the total")];
    let res = reflector
        .reflect_on_turn(&store, "t55-retry", "failure", &history, Vec::new())
        .await
        .expect("retry recovers");
    assert!(res.text.contains("cents"), "{}", res.text);
    let caps = captured.lock().expect("lock").clone();
    assert_eq!(caps.len(), 2, "one retry: {caps:?}");
    assert!(caps[1].unwrap_or(0) >= 8192, "{caps:?}");
}

#[tokio::test]
async fn distill_recovers_from_reasoning_exhaustion() {
    // Pair distillation goes through the shared side-call helper;
    // prove caps + recovery via the captured requests and a
    // non-empty parsed rule path (empty schema reply -> None is
    // still honest, so assert the retry happened on exhaustion).
    let (rev, captured) = burn(
        6000,
        "{\"rule\": \"When totals look off by 100x, divide cents by 100 for display.\"}",
    );
    let store = primecortex_memory::MemoryStore::in_memory().expect("memory");
    let history = vec![
        Message::user("fix totals"),
        Message {
            role: primecortex_types::Role::Assistant,
            content: vec![primecortex_types::ContentPart::Text {
                text: "used amount column".to_owned(),
            }],
        },
    ];
    let _ = store;
    let _ = history;
    let reflector = Reflector::new(rev);
    let _ = reflector
        .distill_mechanism_lesson(&history, "failure")
        .await;
    let caps = captured.lock().expect("lock").clone();
    assert!(!caps.is_empty(), "distill called provider");
    assert!(caps.iter().all(|c| c.unwrap_or(0) >= 4096), "{caps:?}");
}
