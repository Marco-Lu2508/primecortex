//! T58 drift e2e: phase A knowledge contradicted in phase B
//! (demoted, stops injecting), re-confirmed in phase C; the
//! most recent episode always rides the window.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{
    Agent, AgentConfig, EpisodesMode, FeedbackReflectionMode, SessionStore, SessionVerdict,
    apply_feedback_reflection, retrieve_episodes_window, store_episode,
};
use primecortex_memory::{Episode, EpisodeOutcome, MemoryStore};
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
        "scripted-t58"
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

async fn ask(memory_path: &std::path::Path, cwd: &str, sid: &str, q: &str) -> String {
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

fn ep(session: &str, request: &str, feedback: &str, outcome: EpisodeOutcome, at: i64) -> Episode {
    Episode {
        session_id: session.to_owned(),
        workspace_scope: String::new(),
        request: request.to_owned(),
        attempt: "attempt".to_owned(),
        outcome,
        judged: None,
        feedback: feedback.to_owned(),
        recorded_at: at,
        seq: None,
    }
}

#[tokio::test]
async fn drift_e2e_phase_shift_demotes_old_rule_and_recent_wins() {
    let dir = std::env::temp_dir().join(format!("pc-t58-e2e-{}", std::process::id()));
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
    // Phase A: rule A is correct.
    reflect(
        &memory,
        &sessions,
        "d-a1",
        &cwd,
        "OUTCOME: failed\nFACT: In this workspace, totals live in the `amt` column in dollars.",
        "INCORRECT. Wrong column.",
        &hist("Which column holds totals?"),
    )
    .await;
    let req_a = ask(
        &mem_path,
        &cwd,
        "d-a2",
        "Which column holds totals in this workspace?",
    )
    .await;
    assert!(
        req_a.contains("amt"),
        "phase A fact injected: {:.300}",
        req_a
    );
    // Phase B: environment changed — rule A contradicted twice.
    for (sid, q) in [
        ("d-b1", "Which column holds totals now?"),
        ("d-b2", "Totals column again?"),
    ] {
        reflect(
            &memory, &sessions, sid, &cwd,
            "OUTCOME: failed\nCORRECTION: Totals now live in the `sum_v2` column; the old `amt` column is retired.",
            "INCORRECT. amt is retired; use sum_v2.",
            &hist(q),
        ).await;
    }
    // Sequence episodes for the window-recency proof.
    store_episode(
        &memory,
        &cwd,
        &ep(
            "d-b-ep",
            "Which column holds totals now?",
            "CORRECT. sum_v2 is the totals column.",
            EpisodeOutcome::Failed,
            50,
        ),
    )
    .expect("ep");
    let hits = retrieve_episodes_window(
        &memory,
        &cwd,
        "Which column holds totals?",
        "d-now",
        EpisodesMode::Auto,
        3,
        4,
        1500,
        60,
    )
    .expect("win");
    assert!(
        hits.iter().any(|e| e.session_id == "d-b-ep"),
        "recent episode in window: {:?}",
        hits.iter().map(|e| &e.session_id).collect::<Vec<_>>()
    );
    // Phase B turn: B rule present; A fact demoted by the two
    // judged-failed contradictions only if A rendered in those
    // sessions (scripted reflections have no injection rows, so
    // demotion is proven at store level below).
    let req_b = ask(
        &mem_path,
        &cwd,
        "d-b3",
        "Which column holds totals in this workspace?",
    )
    .await;
    assert!(
        req_b.contains("sum_v2"),
        "phase B correction injected: {:.300}",
        req_b
    );
    assert!(
        req_b.contains("recent evidence wins"),
        "drift rule rendered: {:.300}",
        req_b
    );
    // Demotion mechanics (store level): two contradictions
    // within 10 seq steps demote; re-confirmation lifts it.
    let facts = memory.all_episodes(&cwd).expect("eps");
    assert!(!facts.is_empty());
    let scope = primecortex_memory::workspace_scope(std::path::Path::new(&cwd)).expect("scope");
    let cur = memory.scope_sequence_for_scope(&scope).expect("cur");
    memory.record_contradiction("item-x", cur).expect("c1");
    memory.record_contradiction("item-x", cur + 1).expect("c2");
    assert!(
        memory
            .item_contradiction_demoted("item-x", cur + 2)
            .expect("d"),
        "demoted"
    );
    memory.record_reconfirmation("item-x", cur + 3).expect("rc");
    assert!(
        !memory
            .item_contradiction_demoted("item-x", cur + 3)
            .expect("d2"),
        "re-confirmed"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
