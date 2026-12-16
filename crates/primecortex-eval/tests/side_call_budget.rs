//! T55 reasoning-exhaustion tests: a reasoning model burns the
//! whole cap on reasoning tokens, leaving empty visible text.
//! The side-call policy (floor 4096 + one 2x retry) must recover.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{FeedbackReflectionMode, SessionStore, SessionVerdict, side_call_budget};
use primecortex_memory::MemoryStore;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_types::Message;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Reasoning-burn provider: while `max_tokens` is below the
/// reasoning need, it emits NO text and finishes at the cap;
/// above it, it emits the reply.
type Captured = Arc<Mutex<Vec<(Option<u32>, String)>>>;

struct ReasoningBurn {
    need: u32,
    reply: String,
    captured: Captured,
}

#[async_trait::async_trait]
impl Provider for ReasoningBurn {
    fn slug(&self) -> &str {
        "reasoning-burn"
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
            guard.push((req.max_tokens, req.reasoning_effort.clone()));
        }
        let mut events = Vec::new();
        let finish = if cap < self.need {
            // Whole budget spent on reasoning: no visible text.
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "length".to_owned(),
                prompt_tokens: Some(10),
                completion_tokens: Some(cap),
            }));
            "length"
        } else {
            events.push(Ok(ProviderEvent::TextDelta(self.reply.clone())));
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(10),
                completion_tokens: Some(12),
            }));
            "stop"
        };
        let _ = finish;
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn burn(need: u32, reply: &str) -> (Arc<dyn Provider>, Captured) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let p: Arc<dyn Provider> = Arc::new(ReasoningBurn {
        need,
        reply: reply.to_owned(),
        captured: Arc::clone(&captured),
    });
    (p, captured)
}

#[tokio::test]
async fn feedback_reflection_recovers_from_reasoning_exhaustion() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = {
        let d = std::env::temp_dir().join(format!("pc-t55-fb-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.to_string_lossy().into_owned()
    };
    let reply =
        "OUTCOME: failed\nFACT: The orders table stores totals in `total_cents` as integer cents.";
    // Need 3000 reasoning tokens: old cap 700 empties, floor 4096 works.
    let (rev, captured) = burn(3000, reply);
    let fr = primecortex_core::apply_feedback_reflection(
        &memory,
        &sessions,
        "t55-fb",
        &SessionVerdict {
            outcome: Some(false),
            steps: None,
            feedback: Some("Wrong column.".to_owned()),
            needs_reflection: false,
        },
        &[Message::user("Which column holds the order total?")],
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev),
        true,
    )
    .await
    .expect("reflect");
    assert!(fr.ran, "{fr:?}");
    assert!(fr.items_written >= 1, "fact stored after recovery: {fr:?}");
    let caps: Vec<Option<u32>> = captured
        .lock()
        .expect("lock")
        .iter()
        .map(|(c, _)| *c)
        .collect();
    assert!(
        caps.iter().all(|c| c.unwrap_or(0) >= 4096),
        "every side-call request >= floor 4096: {caps:?}"
    );
}

#[tokio::test]
async fn feedback_reflection_retries_once_at_double_budget() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = {
        let d = std::env::temp_dir().join(format!("pc-t55-retry-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.to_string_lossy().into_owned()
    };
    let reply =
        "OUTCOME: failed\nFACT: The orders table stores totals in `total_cents` as integer cents.";
    // Need 6000: floor 4096 empties (finish=length), retry at 8192 succeeds.
    let (rev, captured) = burn(6000, reply);
    let fr = primecortex_core::apply_feedback_reflection(
        &memory,
        &sessions,
        "t55-retry",
        &SessionVerdict {
            outcome: None,
            steps: None,
            feedback: Some("INCORRECT. Right answer differs.".to_owned()),
            needs_reflection: false,
        },
        &[Message::user("Which column holds the order total?")],
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev),
        true,
    )
    .await
    .expect("reflect");
    assert!(fr.items_written >= 1, "retry recovers: {fr:?}");
    let caps: Vec<Option<u32>> = captured
        .lock()
        .expect("lock")
        .iter()
        .map(|(c, _)| *c)
        .collect();
    assert_eq!(caps.len(), 2, "exactly one retry: {caps:?}");
    assert!(caps[1].unwrap_or(0) > caps[0].unwrap_or(0), "{caps:?}");
    assert!(caps[1].unwrap_or(0) <= 16384, "retry capped: {caps:?}");
}

#[test]
fn policy_floor_and_env_config() {
    assert_eq!(side_call_budget(), 4096, "default floor");
    // Configured value wins via env (test-local).
    unsafe {
        std::env::set_var("PRIMECORTEX_SIDE_CALL_MAX_TOKENS", "8192");
    }
    assert_eq!(side_call_budget(), 8192);
    unsafe {
        std::env::remove_var("PRIMECORTEX_SIDE_CALL_MAX_TOKENS");
    }
    assert_eq!(side_call_budget(), 4096);
    // Garbage env falls back to floor (never 0).
    unsafe {
        std::env::set_var("PRIMECORTEX_SIDE_CALL_MAX_TOKENS", "junk");
    }
    assert_eq!(side_call_budget(), 4096);
    unsafe {
        std::env::remove_var("PRIMECORTEX_SIDE_CALL_MAX_TOKENS");
    }
}
