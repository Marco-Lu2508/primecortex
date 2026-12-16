//! T54 4-session drift e2e with UNKNOWN-outcome verdicts:
//! sessions 1-2 learn facts, session 3 prompt shows them, a
//! correction in session 3 (unknown verdict, reviewer-judged
//! failed) supersedes, session 4 sees only the corrected fact.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{
    Agent, AgentConfig, FeedbackReflectionMode, SessionStore, SessionVerdict,
    apply_feedback_reflection,
};
use primecortex_memory::MemoryStore;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::ToolContext;
use primecortex_types::Message;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

struct Scripted {
    reply: String,
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn slug(&self) -> &str {
        "scripted-drift54"
    }
    fn default_model(&self) -> &str {
        "scripted-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> primecortex_types::Result<
        Pin<Box<dyn futures::Stream<Item = primecortex_types::Result<ProviderEvent>> + Send>>,
    > {
        if let Ok(mut guard) = self.seen.lock() {
            guard.push(format!("{req:?}"));
        }
        let events = vec![
            Ok(ProviderEvent::TextDelta(self.reply.clone())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(3),
                completion_tokens: Some(3),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn provider(reply: &str) -> (Arc<dyn Provider>, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let p: Arc<dyn Provider> = Arc::new(Scripted {
        reply: reply.to_owned(),
        seen: Arc::clone(&seen),
    });
    (p, seen)
}

fn hist(q: &str) -> Vec<Message> {
    vec![
        Message::user(q),
        Message {
            role: primecortex_types::Role::Assistant,
            content: vec![primecortex_types::ContentPart::Text {
                text: "The amount column.".to_owned(),
            }],
        },
    ]
}

async fn ask_turn(memory_path: &std::path::Path, cwd: &str, session_id: &str, q: &str) -> String {
    let (p, seen) = provider("answer");
    let agent = Agent::new(
        p,
        Arc::new(primecortex_tools::ToolRegistry::new()),
        AgentConfig {
            profile_store: Some(Arc::new(Mutex::new(
                MemoryStore::open(memory_path).expect("reopen"),
            ))),
            ..Default::default()
        },
    );
    let mut history = hist(q);
    let ctx = ToolContext {
        cwd: cwd.to_owned(),
        session_id: session_id.to_owned(),
    };
    agent.run_turn(&mut history, q, &ctx).await.expect("turn");
    seen.lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn four_session_drift_with_unknown_verdicts() {
    let dir = std::env::temp_dir().join(format!("pc-t54-drift-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let mem_path = dir.join("memory.db");
    let memory = MemoryStore::open(&mem_path).expect("memory");
    let sessions = SessionStore::open(dir.join("sessions.db")).expect("sessions");
    let q = "Which column holds the order total and in what unit?";
    let unknown = |fb: &str| SessionVerdict {
        outcome: None,
        steps: None,
        feedback: Some(fb.to_owned()),
        needs_reflection: false,
    };
    // S1: unknown + correction-style feedback -> older fact.
    let (p1, _) = provider(
        "OUTCOME: failed\nFACT: The orders table stores totals in `amount` as decimal dollars.",
    );
    let r1 = apply_feedback_reflection(
        &memory,
        &sessions,
        "d54-1",
        &unknown("INCORRECT. The right answer points at the amount column in dollars."),
        &hist(q),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(p1),
        true,
    )
    .await
    .expect("s1");
    assert!(r1.ran && r1.items_written >= 1, "{r1:?}");
    // S2: unknown + passed judgment with a durable FACT (facts from successes).
    let (p2, _) = provider(
        "OUTCOME: passed\nFACT: Money columns in this shop are integer cents, not dollars.",
    );
    apply_feedback_reflection(
        &memory,
        &sessions,
        "d54-2",
        &unknown("CORRECT! Nicely done."),
        &hist(q),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(p2),
        true,
    )
    .await
    .expect("s2");
    // S3 prompt: both facts injected.
    let req3 = ask_turn(&mem_path, &cwd, "d54-3", q).await;
    let block3 = req3
        .split("Known facts about this environment")
        .nth(1)
        .unwrap_or_default();
    assert!(
        block3.contains("decimal dollars"),
        "s3 sees s1 fact: {block3:.300}"
    );
    // S3 correction (unknown verdict): drift replaces amount.
    let (p3, _) = provider(
        "OUTCOME: failed\nCORRECTION: `amount` was replaced; order totals now live in `total_cents` as integer cents in the orders table.",
    );
    apply_feedback_reflection(
        &memory,
        &sessions,
        "d54-3",
        &unknown("INCORRECT. Schema changed: the right answer now uses total_cents."),
        &hist(q),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(p3),
        true,
    )
    .await
    .expect("s3 correction");
    // S4 prompt: only corrected fact in the env block.
    let req4 = ask_turn(&mem_path, &cwd, "d54-4", q).await;
    let block4 = req4
        .split("Known facts about this environment")
        .nth(1)
        .unwrap_or_default();
    assert!(
        block4.contains("total_cents"),
        "s4 corrected: {block4:.300}"
    );
    assert!(
        !block4.contains("decimal dollars"),
        "s4 no superseded: {block4:.300}"
    );
    // Counters: no verdict row ever carried a known outcome.
    let rows = memory.all_session_verdicts().expect("rows");
    assert!(rows.iter().all(|r| r.passed.is_none()), "{rows:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
