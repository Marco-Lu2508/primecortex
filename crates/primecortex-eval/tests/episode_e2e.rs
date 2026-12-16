//! T57 5-session e2e: session 5's request resembles session
//! 2's, so session 2's corrected feedback appears in session
//! 5's prompt (after the facts block), with storage via the
//! verdict path (no model call needed to store).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{Agent, AgentConfig, SessionStore, SessionVerdict, record_session_verdict};
use primecortex_memory::MemoryStore;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::ToolContext;
use primecortex_types::Message;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

struct Scripted {
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn slug(&self) -> &str {
        "scripted-t57"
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
            Ok(ProviderEvent::TextDelta("answer".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(3),
                completion_tokens: Some(3),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

async fn ask_turn(
    memory_path: &std::path::Path,
    cwd: &str,
    sid: &str,
    q: &str,
    history: Vec<Message>,
) -> String {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let p: Arc<dyn Provider> = Arc::new(Scripted {
        seen: Arc::clone(&seen),
    });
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
    let mut history = history;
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
async fn five_session_episode_reuse_e2e() {
    let dir = std::env::temp_dir().join(format!("pc-t57-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let mem_path = dir.join("memory.db");
    let sess_path = dir.join("sessions.db");
    let memory = MemoryStore::open(&mem_path).expect("memory");
    let sessions = SessionStore::open(&sess_path).expect("sessions");
    let q2 = "Which column holds the order total in dollars for electronics items?";
    let hist2 = vec![
        Message::user(q2),
        Message {
            role: primecortex_types::Role::Assistant,
            content: vec![primecortex_types::ContentPart::Text {
                text: "Use prc_usd directly.".to_owned(),
            }],
        },
    ];
    // Persist session 2 transcript so the verdict path captures it.
    let sess2 = primecortex_types::Session::new_draft("scripted", "m", &cwd);
    let sid2_str = sess2.id.to_string();
    sessions.save(&sess2, &hist2).expect("save s2");
    // S1: unrelated verdict+feedback (episode stored, low relevance).
    let _ = record_session_verdict(
        &memory,
        &sessions,
        "t57-s1",
        SessionVerdict {
            outcome: Some(true),
            steps: Some(2),
            feedback: Some("CORRECT! The menu answer was right.".to_owned()),
            needs_reflection: false,
        },
        &[],
        None,
    )
    .expect("s1 verdict");
    // S2: failed verdict with correction feedback -> episode with correction.
    let rep2 = record_session_verdict(
        &memory,
        &sessions,
        &sid2_str,
        SessionVerdict {
            outcome: None,
            steps: None,
            feedback: Some(
                "INCORRECT. Use total_cents integer cents divided by 100 for dollars; prc_usd is wrong."
                    .to_owned(),
            ),
            needs_reflection: false,
        },
        &[],
        None,
    )
    .expect("s2 verdict");
    assert!(rep2.applied, "{rep2:?}");
    // S3/S4: unrelated turns.
    let _ = ask_turn(
        &mem_path,
        &cwd,
        "t57-s3",
        "What is the café menu today?",
        vec![Message::user("What is the café menu today?")],
    )
    .await;
    let _ = ask_turn(
        &mem_path,
        &cwd,
        "t57-s4",
        "How many reviews are there?",
        vec![Message::user("How many reviews are there?")],
    )
    .await;
    // S5: request resembling S2 -> S2 corrected feedback injected.
    let q5 = "Which column holds the order total in dollars for these items?";
    let req5 = ask_turn(&mem_path, &cwd, "t57-s5", q5, vec![Message::user(q5)]).await;
    let block = req5
        .split("Similar earlier requests in this environment")
        .nth(1)
        .unwrap_or_default();
    assert!(
        block.contains("total_cents"),
        "s5 sees corrected episode: {block:.500}"
    );
    assert!(
        block.contains("prc_usd is wrong"),
        "correction verbatim: {block:.500}"
    );
    // Ordering: episodes header after facts header when both present
    // (facts block may be empty here; header order checked when present).
    if let (Some(f), Some(e)) = (
        req5.find("Known facts about this environment"),
        req5.find("Similar earlier requests in this environment"),
    ) {
        assert!(f < e, "facts before episodes");
    }
    // Idempotence: second s2 verdict is a no-op (episode count stable).
    let before = memory.all_episodes(&cwd).expect("eps").len();
    let rep2b = record_session_verdict(
        &memory,
        &sessions,
        &sid2_str,
        SessionVerdict {
            outcome: None,
            steps: None,
            feedback: Some("INCORRECT again.".to_owned()),
            needs_reflection: false,
        },
        &[],
        None,
    )
    .expect("s2 again");
    assert!(!rep2b.applied, "{rep2b:?}");
    assert_eq!(memory.all_episodes(&cwd).expect("eps").len(), before);
    let _ = std::fs::remove_dir_all(&dir);
}
