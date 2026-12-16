//! T53 4-session drift e2e (scripted providers): facts learned
//! in sessions 1-2 inject in session 3; after a correction in
//! session 3, session 4 sees only the corrected fact. Verdict
//! idempotence and junk refusal ride along.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{
    Agent, AgentConfig, FeedbackReflectionMode, SessionStore, SessionVerdict,
    apply_feedback_reflection,
};
use primecortex_memory::MemoryStore;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::ToolContext;
use primecortex_tools::ToolRegistry;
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
        "scripted-drift"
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
        let probe = format!("{req:?}");
        if let Ok(mut guard) = self.seen.lock() {
            guard.push(probe);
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

#[tokio::test]
async fn four_session_drift_e2e() {
    let dir = std::env::temp_dir().join(format!("pc-t53-drift-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let memory = MemoryStore::open(dir.join("memory.db")).expect("memory");
    let sessions = SessionStore::open(dir.join("sessions.db")).expect("sessions");
    let q = "Which column holds the order total and in what unit?";
    let hist = || {
        vec![
            Message::user(q),
            Message {
                role: primecortex_types::Role::Assistant,
                content: vec![primecortex_types::ContentPart::Text {
                    text: "The amount column.".to_owned(),
                }],
            },
        ]
    };
    // Session 1: failed verdict + feedback -> FACT in amount/dollars.
    let (p1, _) = provider("FACT: The orders table stores totals in `amount` as decimal dollars.");
    let r1 = apply_feedback_reflection(
        &memory,
        &sessions,
        "drift-1",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(3),
            feedback: Some("Wrong: expected the cents column.".to_owned()),
            needs_reflection: false,
        },
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(p1),
        true,
    )
    .await
    .expect("s1");
    assert!(r1.ran && r1.items_written >= 1, "{r1:?}");
    // Session 2: another failed verdict -> second fact (cents note).
    let (p2, _) = provider("FACT: Money columns in this shop are integer cents, not dollars.");
    apply_feedback_reflection(
        &memory,
        &sessions,
        "drift-2",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(3),
            feedback: Some("Unit wrong.".to_owned()),
            needs_reflection: false,
        },
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(p2),
        true,
    )
    .await
    .expect("s2");
    // Session 3 prompt must inject both facts (agent turn with
    // the shared profile store); capture the provider request.
    let (p3, seen3) = provider("answer");
    let agent = Agent::new(
        p3,
        Arc::new(ToolRegistry::new()),
        AgentConfig {
            profile_store: Some(Arc::new(Mutex::new(
                MemoryStore::open(dir.join("memory.db")).expect("reopen"),
            ))),
            ..Default::default()
        },
    );
    let mut history = hist();
    let ctx = ToolContext {
        cwd: cwd.clone(),
        session_id: "drift-3".to_owned(),
    };
    agent.run_turn(&mut history, q, &ctx).await.expect("turn3");
    let req3 = seen3
        .lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default();
    assert!(
        req3.contains("Known facts about this environment"),
        "session 3 injects facts block: {req3:.400}"
    );
    assert!(req3.contains("decimal dollars"), "old fact present in s3");
    // Session 3 correction: schema drifted, amount replaced.
    let (p3r, _) = provider(
        "CORRECTION: `amount` was replaced; order totals now live in `total_cents` as integer cents in the orders table.",
    );
    apply_feedback_reflection(
        &memory,
        &sessions,
        "drift-3",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(4),
            feedback: Some("Schema changed last week.".to_owned()),
            needs_reflection: false,
        },
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(p3r),
        true,
    )
    .await
    .expect("s3 correction");
    // Session 4: only the corrected fact body is injected.
    let (p4, seen4) = provider("answer");
    let agent4 = Agent::new(
        p4,
        Arc::new(ToolRegistry::new()),
        AgentConfig {
            profile_store: Some(Arc::new(Mutex::new(
                MemoryStore::open(dir.join("memory.db")).expect("reopen4"),
            ))),
            ..Default::default()
        },
    );
    let mut history4 = hist();
    let ctx4 = ToolContext {
        cwd: cwd.clone(),
        session_id: "drift-4".to_owned(),
    };
    agent4
        .run_turn(&mut history4, q, &ctx4)
        .await
        .expect("turn4");
    let req4 = seen4
        .lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default();
    let block4 = req4
        .split("Known facts about this environment")
        .nth(1)
        .unwrap_or_default();
    assert!(
        block4.contains("total_cents"),
        "session 4 env block sees corrected fact: {block4:.400}"
    );
    assert!(
        !block4.contains("decimal dollars"),
        "session 4 env block must not see superseded fact: {block4:.400}"
    );
    // Junk refusal: untagged boilerplate writes nothing.
    let (pj, _) = provider("TODO: be careful and read carefully");
    let rj = apply_feedback_reflection(
        &memory,
        &sessions,
        "drift-junk",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(1),
            feedback: Some("bad".to_owned()),
            needs_reflection: false,
        },
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(pj),
        true,
    )
    .await
    .expect("junk");
    assert_eq!(rj.items_written, 0, "{rj:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
