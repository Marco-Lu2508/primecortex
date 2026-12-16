//! T56 6-session e2e: durable fact learned in session 1 is
//! injected in session 6 for a related prompt; one-off
//! corrections from sessions 2-3 never inject later.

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
        "scripted-t56e2e"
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

async fn ask_turn(memory_path: &std::path::Path, cwd: &str, sid: &str, q: &str) -> String {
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
    let mut history = vec![Message::user(q)];
    let ctx = ToolContext {
        cwd: cwd.to_owned(),
        session_id: sid.to_owned(),
    };
    agent.run_turn(&mut history, q, &ctx).await.expect("turn");
    seen.lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn six_session_e2e_one_offs_never_inject_durable_persists() {
    let dir = std::env::temp_dir().join(format!("pc-t56-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let mem_path = dir.join("memory.db");
    let memory = MemoryStore::open(&mem_path).expect("memory");
    let sessions = SessionStore::open(dir.join("sessions.db")).expect("sessions");
    let hist = |q: &str| vec![Message::user(q)];
    async fn reflect(
        memory: &MemoryStore,
        sessions: &SessionStore,
        sid: &str,
        cwd: &str,
        reply: &str,
        feedback: &str,
        hist: &[Message],
    ) {
        let (p, _) = provider(reply);
        let _ = apply_feedback_reflection(
            memory,
            sessions,
            sid,
            &SessionVerdict {
                outcome: None,
                steps: None,
                feedback: Some(feedback.to_owned()),
                needs_reflection: false,
            },
            hist,
            cwd,
            FeedbackReflectionMode::Auto,
            Some(p),
            true,
        )
        .await
        .expect("reflect");
    }
    // S1: durable schema fact.
    reflect(
        &memory,
        &sessions,
        "e2e-1",
        &cwd,
        "OUTCOME: failed\nFACT: The orders table stores totals in `total_cents` as integer cents (divide by 100 for dollars).",
        "INCORRECT. Wrong column and unit.",
        &hist("Which column holds the order total?"),
    )
    .await;
    // S2: one-off correction only -> refused.
    reflect(
        &memory,
        &sessions,
        "e2e-2",
        &cwd,
        "OUTCOME: failed\nCORRECTION: 0.13 for Question 17 is wrong, 0.12 is right.",
        "INCORRECT. Question 17 answer differs.",
        &hist("What is the ratio for question 17?"),
    )
    .await;
    // S3: one-off answer + durable join rule (mixed reply, two items).
    reflect(
        &memory,
        &sessions,
        "e2e-3",
        &cwd,
        "OUTCOME: failed\nFACT: Yamaha as the Q24 answer is wrong, Fender is right per the external verdict.\nFACT: Brand counts join `attrs_g3` to `items_g3` on `ref_id` with attr_key Brand.",
        "INCORRECT. Wrong brand.",
        &hist("Which brand leads?"),
    )
    .await;
    // S4/S5: related prompts (turns only).
    let _ = ask_turn(
        &mem_path,
        &cwd,
        "e2e-4",
        "How are brand counts computed in this shop?",
    )
    .await;
    let _ = ask_turn(&mem_path, &cwd, "e2e-5", "What unit are prices stored in?").await;
    // S6: related prompt -> durable s1 fact injected, one-offs absent.
    let req6 = ask_turn(
        &mem_path,
        &cwd,
        "e2e-6",
        "Which column holds the order total and in what unit should I read it?",
    )
    .await;
    let block = req6
        .split("Known facts about this environment")
        .nth(1)
        .unwrap_or_default();
    assert!(
        block.contains("total_cents"),
        "s6 durable injected: {block:.400}"
    );
    assert!(
        !block.contains("Question 17"),
        "s6 no one-off q17: {block:.400}"
    );
    assert!(!block.contains("Q24"), "s6 no one-off q24: {block:.400}");
    assert!(
        !block.contains("0.12 is right"),
        "s6 no one-off value: {block:.400}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
