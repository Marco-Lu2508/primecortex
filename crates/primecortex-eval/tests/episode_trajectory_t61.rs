//! T61 episodic trajectory & cumulative-state recall proofs:
//! 1. Full structured attempts (>600 chars, up to 2000 chars) survive
//!    storage and injection even when `envfact` entries fill the
//!    shared `MAX_LEARNED_CONTEXT_CHARS` (6000) budget.
//! 2. Multi-turn sessions preserve early discovery/edit paths and test
//!    commands in `episode_attempt`, not only the final submit turn.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{
    Agent, AgentConfig, Episode, EpisodeOutcome, SessionStore, SessionVerdict,
    record_session_verdict, store_episode,
};
use primecortex_memory::MemoryStore;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::ToolContext;
use primecortex_types::{ContentPart, MemoryEntry, MemoryKind, Message, Role};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

struct CaptureProvider {
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for CaptureProvider {
    fn slug(&self) -> &str {
        "scripted-t61"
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
            Ok(ProviderEvent::TextDelta("ok".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(3),
                completion_tokens: Some(2),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

#[tokio::test]
async fn episodes_survive_when_envfacts_fill_learned_context_budget() {
    let dir = std::env::temp_dir().join(format!("pc-t61-budget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let scope = primecortex_memory::workspace_scope(&dir).expect("scope");
    let mem_path = dir.join("memory.db");
    let sess_path = dir.join("sessions.db");
    let memory = MemoryStore::open(&mem_path).expect("memory");
    let sessions = SessionStore::open(&sess_path).expect("sessions");

    // Seed 8 workspace facts totalling ~4800 chars so they nearly fill
    // the 6000-char shared learned-context pool on their own.
    for i in 0..8 {
        let mut fact = MemoryEntry::new(
            MemoryKind::Fact,
            format!("schema marker note {i}: {}", "a".repeat(540)),
        );
        fact.importance = Some(8);
        fact.tags = vec![format!("envfact:{scope}")];
        memory.upsert(&fact).expect("seed envfact");
    }

    // Seed a stored episode carrying a 1500-char cumulative JSON state
    // whose 13th entry sits near the end of the attempt string.
    let items: Vec<String> = (1..=13)
        .map(|i| {
            format!(
                "{{\"id\": \"node_{i:02}\", \"center\": {:.1}, \"band\": 15.0, \"active\": true, \"power\": -39.0}}",
                i as f64 * 10.5
            )
        })
        .collect();
    let long_attempt = format!("{{\"entries\": [{}]}}", items.join(", "));
    assert!(
        long_attempt.chars().count() > 900 && long_attempt.chars().count() < 1_900,
        "len={}",
        long_attempt.chars().count()
    );
    store_episode(
        &memory,
        &cwd,
        &Episode {
            session_id: "s-prev-state".to_owned(),
            workspace_scope: String::new(),
            request: "schema marker note query".to_owned(),
            attempt: long_attempt,
            outcome: EpisodeOutcome::Unknown,
            judged: None,
            feedback: "Step 12 recorded.".to_owned(),
            recorded_at: 1_700_000_001,
            seq: None,
        },
    )
    .expect("store episode");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Arc::new(CaptureProvider {
            seen: Arc::clone(&seen),
        }),
        Arc::new(primecortex_tools::ToolRegistry::new()),
        AgentConfig {
            profile_store: Some(Arc::new(Mutex::new(
                MemoryStore::open(&mem_path).expect("reopen"),
            ))),
            reflections: Some(Arc::new(
                SessionStore::open(&sess_path).expect("reopen sessions"),
            )),
            ..Default::default()
        },
    );
    let mut history = Vec::new();
    let ctx = ToolContext {
        cwd,
        session_id: "s-curr-state".to_owned(),
    };
    agent
        .run_turn(&mut history, "schema marker note query", &ctx)
        .await
        .expect("turn");
    let rendered = seen
        .lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default();
    assert!(
        rendered.contains("node_13"),
        "full 13-item cumulative attempt must survive storage + envfact budget: {rendered}"
    );
    let rows = sessions
        .turn_injections("s-curr-state")
        .expect("injections");
    let ep_rows: Vec<_> = rows.iter().filter(|r| r.kind == "episode").collect();
    assert!(
        !ep_rows.is_empty() && ep_rows[0].included,
        "episode injection must be logged as included: {rows:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_turn_episode_attempt_preserves_paths_and_tests_before_final_submit() {
    let dir = std::env::temp_dir().join(format!("pc-t61-multiturn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let memory = MemoryStore::open(dir.join("memory.db")).expect("memory");
    let sessions = SessionStore::open(dir.join("sessions.db")).expect("sessions");
    let asst = |text: &str| Message {
        role: Role::Assistant,
        content: vec![ContentPart::Text {
            text: text.to_owned(),
        }],
    };
    let messages = vec![
        Message::user("Fix YAML loader bug in repository"),
        asst(
            "{\"thought\": \"inspect layout\", \"command\": \"find src -type f; cat src/pkg/format_yaml.py\"}",
        ),
        Message::user("FEEDBACK: src/pkg/format_yaml.py lines 1..40"),
        asst(
            "{\"thought\": \"apply patch\", \"command\": \"python3 -c 'patch()' src/pkg/format_yaml.py\"}",
        ),
        Message::user("FEEDBACK: patched"),
        asst(
            "{\"thought\": \"run suite\", \"command\": \"python3 -m pytest tests/test_format.py -k yaml -q\"}",
        ),
        Message::user("FEEDBACK: 12 passed"),
        asst(
            "{\"thought\": \"all pass; submit\", \"command\": \"echo COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT\"}",
        ),
    ];
    let sess = primecortex_types::Session::new_draft("scripted", "m", &cwd);
    let sid = sess.id.to_string();
    sessions.save(&sess, &messages).expect("save");
    record_session_verdict(
        &memory,
        &sessions,
        &sid,
        SessionVerdict {
            outcome: Some(true),
            steps: Some(4),
            feedback: Some("Submission PASSED.".to_owned()),
            needs_reflection: false,
        },
        &[],
        None,
    )
    .expect("verdict");
    let eps = memory.all_episodes(&cwd).expect("episodes");
    let attempt = &eps[0].attempt;
    assert!(
        attempt.contains("src/pkg/format_yaml.py"),
        "early discovered path must survive in multi-turn attempt: {attempt}"
    );
    assert!(
        attempt.contains("pytest tests/test_format.py"),
        "test command must survive in multi-turn attempt: {attempt}"
    );
    assert!(
        attempt.contains("COMPLETE_TASK_AND_SUBMIT_FINAL_OUTPUT"),
        "final action should remain visible too: {attempt}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn episode_request_skips_brief_wrapper_and_trailing_json_schema() {
    let dir = std::env::temp_dir().join(format!("pc-t62-req-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let memory = MemoryStore::open(dir.join("memory.db")).expect("memory");
    let sessions = SessionStore::open(dir.join("sessions.db")).expect("sessions");
    let prompt = format!(
        "=== Brief ===\n{}\n=======================\n\n\
         You are an analyst processing structured readings.\n{}\n\
         --- Entry 10/90 ---\nDetected signal: freq: 8.8 MHz | power: -43.0 dBm | width: 17.4 MHz\n\
         Band: 0.0-168.0 MHz\n\n\
         You MUST respond with valid JSON matching this schema:\n```json\n{}\n```\nRespond ONLY with JSON.",
        "Objective: repeat boilerplate instructions. ".repeat(10),
        "Detailed domain guidance that stays constant across turns. ".repeat(10),
        "{ \"properties\": { \"items\": {} } }".repeat(25),
    );
    let messages = vec![
        Message::user(prompt),
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: "{\"items\": []}".to_owned(),
            }],
        },
    ];
    let sess = primecortex_types::Session::new_draft("scripted", "m", &cwd);
    let sid = sess.id.to_string();
    sessions.save(&sess, &messages).expect("save");
    record_session_verdict(
        &memory,
        &sessions,
        &sid,
        SessionVerdict {
            outcome: None,
            steps: Some(1),
            feedback: Some("Entry 10 recorded.".to_owned()),
            needs_reflection: false,
        },
        &[],
        None,
    )
    .expect("verdict");
    let eps = memory.all_episodes(&cwd).expect("episodes");
    let req = &eps[0].request;
    assert!(
        req.chars().count() <= 600,
        "capped: {}",
        req.chars().count()
    );
    assert!(
        req.contains("8.8 MHz") && req.contains("Entry 10/90"),
        "distinctive instance data must survive instead of brief/schema boilerplate: {req}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn compact_prior_observations_surface_older_raw_requests_without_stale_attempts() {
    let dir = std::env::temp_dir().join(format!("pc-t63-obs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let cwd = dir.to_string_lossy().into_owned();
    let mem_path = dir.join("memory.db");
    let memory = MemoryStore::open(&mem_path).expect("memory");

    for i in 1..=12 {
        store_episode(
            &memory,
            &cwd,
            &Episode {
                session_id: format!("s-obs-{i:02}"),
                workspace_scope: String::new(),
                request: format!("Signal reading #{i}: marker_freq_{i:02}"),
                attempt: format!("stale_echo_{i:02}"),
                outcome: EpisodeOutcome::Unknown,
                judged: None,
                feedback: format!("Step {i} recorded."),
                recorded_at: 1_700_000_000 + i,
                seq: None,
            },
        )
        .expect("store");
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::new(
        Arc::new(CaptureProvider {
            seen: Arc::clone(&seen),
        }),
        Arc::new(primecortex_tools::ToolRegistry::new()),
        AgentConfig {
            profile_store: Some(Arc::new(Mutex::new(
                MemoryStore::open(&mem_path).expect("reopen"),
            ))),
            episodes_k: 1,
            episodes_recent: 4,
            ..Default::default()
        },
    );
    let mut history = Vec::new();
    let ctx = ToolContext {
        cwd,
        session_id: "s-obs-curr".to_owned(),
    };
    agent
        .run_turn(&mut history, "Signal reading #13", &ctx)
        .await
        .expect("turn");
    let rendered = seen
        .lock()
        .expect("lock")
        .first()
        .cloned()
        .unwrap_or_default();
    // Recent 4 (9..12) still render full Attempt; older observations (e.g. 2, 5)
    // surface their raw request marker without echoing their stale attempt.
    assert!(
        rendered.contains("marker_freq_02") && rendered.contains("marker_freq_05"),
        "older observations beyond R=4 must be visible for multi-scan averaging: {rendered}"
    );
    assert!(
        !rendered.contains("stale_echo_02") && !rendered.contains("stale_echo_05"),
        "older observations must omit stale attempt echoes: {rendered}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
