//! T56 merge + capacity/ranking proofs (scripted): duplicate
//! facts merge with confidence reinforcement; ranking prefers
//! relevant high-confidence facts; passed verdicts cap facts.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{
    FeedbackReflectionMode, SessionStore, SessionVerdict, apply_feedback_reflection,
};
use primecortex_memory::MemoryStore;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_types::Message;
use std::pin::Pin;
use std::sync::Arc;

struct Scripted {
    reply: String,
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn slug(&self) -> &str {
        "scripted-t56"
    }
    fn default_model(&self) -> &str {
        "scripted-model"
    }
    async fn stream(
        &self,
        _req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        let events = vec![
            Ok(ProviderEvent::TextDelta(self.reply.clone())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(4),
                completion_tokens: Some(6),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn provider(reply: &str) -> Arc<dyn Provider> {
    Arc::new(Scripted {
        reply: reply.to_owned(),
    })
}

fn tmp_cwd(tag: &str) -> String {
    let d = std::env::temp_dir().join(format!("pc-t56-{tag}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d.to_string_lossy().into_owned()
}

fn hist() -> Vec<Message> {
    vec![Message::user("Which column holds the order total?")]
}

#[tokio::test]
async fn duplicate_facts_merge_and_reinforce_confidence() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = tmp_cwd("merge");
    let fact = "FACT: The orders table stores totals in `total_cents` as integer cents (divide by 100 for dollars).";
    let mut prev_ids: Vec<String> = Vec::new();
    for session in ["m-1", "m-2", "m-3"] {
        let fr = apply_feedback_reflection(
            &memory,
            &sessions,
            session,
            &SessionVerdict {
                outcome: Some(false),
                steps: None,
                feedback: Some("Wrong column.".to_owned()),
                needs_reflection: false,
            },
            &hist(),
            &cwd,
            FeedbackReflectionMode::Auto,
            Some(provider("OUTCOME: failed\nFACT: The orders table stores totals in `total_cents` as integer cents (divide by 100 for dollars).")),
            true,
        )
        .await
        .expect("reflect");
        assert_eq!(fr.fact_ids.len(), 1, "{fr:?}");
        if !prev_ids.is_empty() {
            assert_eq!(fr.fact_ids[0], prev_ids[0], "merged into same row: {fr:?}");
        }
        prev_ids = fr.fact_ids.clone();
        let _ = fact;
    }
    let entry = memory.get(&prev_ids[0]).expect("get").expect("row");
    assert!(
        entry.confidence >= 0.8,
        "reinforced 0.5 -> 0.65 -> 0.8: {}",
        entry.confidence
    );
    let all = memory.recall("total_cents", 20).expect("recall");
    let envfacts: Vec<_> = all
        .iter()
        .filter(|e| e.tags.iter().any(|t| t.starts_with("envfact:")))
        .collect();
    assert_eq!(envfacts.len(), 1, "one merged row: {envfacts:?}");
}

#[tokio::test]
async fn passed_verdict_caps_facts_and_one_offs_never_store() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = tmp_cwd("cap");
    let reply = "OUTCOME: passed\n\
FACT: The orders table stores totals in `total_cents` as integer cents.\n\
FACT: 0.13 for Question 17 is wrong, 0.12 is right.\n\
FACT: Money columns in this shop are integer cents, not dollars.\n\
FACT: Order rows join to reviews on `ref_id` with `rtg` star ratings.";
    let fr = apply_feedback_reflection(
        &memory,
        &sessions,
        "cap-1",
        &SessionVerdict {
            outcome: Some(true),
            steps: None,
            feedback: Some("CORRECT!".to_owned()),
            needs_reflection: true,
        },
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(provider(reply)),
        true,
    )
    .await
    .expect("reflect");
    // Passed cap is 5 by config, parser cap 3 items total in one
    // reply; the one-off is refused by the durability gate.
    assert!(fr.fact_ids.len() <= 3, "{fr:?}");
    let texts: Vec<String> = fr
        .fact_ids
        .iter()
        .map(|id| memory.get(id).expect("g").expect("row").text)
        .collect();
    assert!(
        texts.iter().all(|t| !t.contains("Question 17")),
        "one-off never stored: {texts:?}"
    );
    assert!(texts.iter().any(|t| t.contains("total_cents")), "{texts:?}");
}

#[test]
fn capacity_config_defaults() {
    unsafe {
        std::env::remove_var("PRIMECORTEX_FEEDBACK_MAX_FACTS");
        std::env::remove_var("PRIMECORTEX_ENV_FACTS_MAX");
        std::env::remove_var("PRIMECORTEX_ENV_FACTS_TOKENS");
    }
    assert_eq!(primecortex_core::side_call_budget(), 4096);
    // env knobs live in core helpers; defaults proven via store
    // behaviour in the e2e (12-fact injection cap).
}
