//! T53 feedback-reflection tests (core): a failed verdict with
//! feedback distils ≤3 typed items through the T44/T52 gates;
//! facts inject in the next session; corrections supersede;
//! `off` writes nothing; junk is refused.

use super::feedback_config::FeedbackReflectionMode;
use super::feedback_reflect::{FeedbackItemKind, parse_feedback_items};
use super::feedback_store::apply_feedback_reflection;
use super::verdict::SessionVerdict;
use crate::reflect::TurnSignal;
use crate::session_store::SessionStore;
use primecortex_memory::MemoryStore;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_types::Message;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

struct Scripted {
    reply: String,
    captured: Arc<Mutex<Vec<CompletionRequest>>>,
}

#[async_trait::async_trait]
impl Provider for Scripted {
    fn slug(&self) -> &str {
        "scripted-feedback"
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
        if let Ok(mut guard) = self.captured.lock() {
            guard.push(req);
        }
        let events = vec![
            Ok(ProviderEvent::TextDelta(self.reply.clone())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(7),
                completion_tokens: Some(9),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn provider(reply: &str) -> (Arc<dyn Provider>, Arc<Mutex<Vec<CompletionRequest>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let p: Arc<dyn Provider> = Arc::new(Scripted {
        reply: reply.to_owned(),
        captured: Arc::clone(&captured),
    });
    (p, captured)
}

fn history() -> Vec<Message> {
    vec![
        Message::user("Which column holds the order total?"),
        primecortex_types::Message {
            role: primecortex_types::Role::Assistant,
            content: vec![primecortex_types::ContentPart::Text {
                text: "The total is in the `amount` column.".to_owned(),
            }],
        },
    ]
}

const REPLY: &str = "FACT: The orders table stores totals in `total_cents` as integer cents.\n\
CORRECTION: `amount` is wrong; use `total_cents` for order totals.\n\
LESSON: When an order total looks off by 100x, check whether the column is in cents: `total_cents` \
holds integer cents, so divide by 100 for the display value.";

#[tokio::test]
async fn failed_verdict_writes_typed_items_and_fact_injects_next() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = {
        let d = std::env::temp_dir().join(format!("pc-t53-fb-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.to_string_lossy().into_owned()
    };
    let (rev, captured) = provider(REPLY);
    let report = apply_feedback_reflection(
        &memory,
        &sessions,
        "sess-1",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(4),
            feedback: Some("Wrong column: expected total_cents.".to_owned()),
            needs_reflection: false,
        },
        &history(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev),
        true,
    )
    .await
    .expect("apply");
    assert!(report.ran, "{report:?}");
    assert_eq!(report.items_written, 3, "{report:?}");
    assert!(report.lesson_id.is_some(), "{report:?}");
    // Reviewer got transcript + feedback, exactly one call.
    let calls = captured.lock().expect("lock");
    assert_eq!(calls.len(), 1, "exactly one reviewer call");
    let user = calls[0].messages[0].plain_text();
    assert!(user.contains("Wrong column"), "feedback in prompt: {user}");
    drop(calls);
    // Facts stored scoped + retrievable (current validity).
    let facts = super::feedback_facts::collect_env_facts(&memory, &cwd, "order total column", 8);
    assert!(!facts.is_empty(), "typed facts stored: {facts:?}");
    assert!(
        facts.iter().any(|f| f.text.contains("total_cents")),
        "{facts:?}"
    );
    // Lesson stored.
    let lessons = memory.all_lessons().expect("lessons");
    assert_eq!(lessons.len(), 1, "{lessons:?}");
    assert!(
        lessons[0].text.contains("total_cents"),
        "{}",
        lessons[0].text
    );
}

#[test]
fn parse_items_typed_and_capped() {
    let items = parse_feedback_items(REPLY);
    assert_eq!(items.len(), 3, "{items:?}");
    assert_eq!(items[0].kind, FeedbackItemKind::Fact);
    assert_eq!(items[1].kind, FeedbackItemKind::Correction);
    assert_eq!(items[2].kind, FeedbackItemKind::Lesson);
    // Junk / untagged lines refused.
    let junk = parse_feedback_items("TODO: read carefully\n{\"json\": true}");
    assert!(junk.is_empty(), "{junk:?}");
}

#[tokio::test]
async fn passed_without_flag_skips_and_off_writes_nothing() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = {
        let d = std::env::temp_dir().join(format!("pc-t53-fb-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.to_string_lossy().into_owned()
    };
    let (rev, _) = provider(REPLY);
    let skip = apply_feedback_reflection(
        &memory,
        &sessions,
        "sess-ok",
        &SessionVerdict {
            outcome: Some(true),
            steps: Some(2),
            feedback: Some("Correct.".to_owned()),
            needs_reflection: false,
        },
        &history(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev.clone()),
        true,
    )
    .await
    .expect("apply skip");
    assert!(!skip.ran, "passed+auto without flag must skip: {skip:?}");
    let off = apply_feedback_reflection(
        &memory,
        &sessions,
        "sess-off",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(2),
            feedback: Some("Wrong.".to_owned()),
            needs_reflection: true,
        },
        &history(),
        &cwd,
        FeedbackReflectionMode::Off,
        Some(rev),
        true,
    )
    .await
    .expect("apply off");
    assert!(!off.ran, "off writes nothing: {off:?}");
    assert!(memory.all_lessons().expect("l").is_empty());
}

#[tokio::test]
async fn correction_supersedes_older_fact() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = {
        let d = std::env::temp_dir().join(format!("pc-t53-fb-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d.to_string_lossy().into_owned()
    };
    let old_reply = "FACT: The orders table stores totals in `amount` as decimal dollars.";
    let (rev1, _) = provider(old_reply);
    apply_feedback_reflection(
        &memory,
        &sessions,
        "sess-old",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(3),
            feedback: Some("Wrong.".to_owned()),
            needs_reflection: false,
        },
        &history(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev1),
        true,
    )
    .await
    .expect("old");
    eprintln!(
        "OLD facts={:?}",
        super::feedback_facts::collect_env_facts(&memory, &cwd, "orders total", 8)
    );
    let new_reply =
        "CORRECTION: `amount` was replaced; totals now live in `total_cents` in integer cents.";
    let (rev2, _) = provider(new_reply);
    apply_feedback_reflection(
        &memory,
        &sessions,
        "sess-new",
        &SessionVerdict {
            outcome: Some(false),
            steps: Some(3),
            feedback: Some("Schema changed.".to_owned()),
            needs_reflection: false,
        },
        &history(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev2),
        true,
    )
    .await
    .expect("new");
    let facts = super::feedback_facts::collect_env_facts(&memory, &cwd, "orders total", 8);
    assert!(
        facts
            .iter()
            .all(|f| !f.text.contains("`amount` as decimal")),
        "superseded fact must not be current: {facts:?}"
    );
    assert!(
        facts.iter().any(|f| f.text.contains("total_cents")),
        "corrected fact current: {facts:?}"
    );
}

#[test]
fn feedback_prefix_parses_generically() {
    let (passed, steps, feedback) = super::feedback_prefix::parse_feedback_prefix(
        "Feedback (passed=false steps=9): Wrong column, expected total_cents.\nNext question?",
    )
    .expect("prefix");
    assert!(!passed);
    assert_eq!(steps, Some(9));
    assert!(feedback.contains("Wrong column"), "{feedback}");
    assert!(super::feedback_prefix::parse_feedback_prefix("ordinary prompt").is_none());
    // TurnSignal explicit outcome survives the in-session path.
    assert_eq!(
        TurnSignal {
            explicit_outcome: Some(false),
            ..Default::default()
        }
        .label(),
        "failure"
    );
}

#[test]
fn fact_durability_refuses_transient_scan_step_round_readings() {
    use super::fact_durability::{DurabilityVerdict, gate_fact_durability};

    assert_eq!(
        gate_fact_durability("In Scan 31, detected peak at 43.8 MHz had power -47.8 dBm."),
        DurabilityVerdict::Refuse
    );
    assert_eq!(
        gate_fact_durability("Step 4 reported count 17."),
        DurabilityVerdict::Refuse
    );
    assert_eq!(
        gate_fact_durability("Round 12 value was 88.5."),
        DurabilityVerdict::Refuse
    );
}

#[test]
fn transcript_tail_retains_early_discovery_turns_on_long_sessions() {
    let asst = |text: &str| Message {
        role: primecortex_types::Role::Assistant,
        content: vec![primecortex_types::ContentPart::Text {
            text: text.to_owned(),
        }],
    };
    let mut messages = vec![
        Message::user("Fix loader bug"),
        asst("Inspecting src/pkg/core.py and tests/test_pkg.py"),
        Message::user("file contents"),
    ];
    for i in 0..7 {
        messages.push(asst(&format!("step {i} running checks")));
        messages.push(Message::user(format!("ok {i}")));
    }
    let tail = super::feedback_reflect::transcript_tail(&messages);
    assert!(
        tail.contains("src/pkg/core.py"),
        "early discovery turn must remain visible to feedback reflection: {tail}"
    );
}

#[tokio::test]
async fn unclear_outcome_stores_no_hallucinated_facts_or_lessons() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = "/tmp/pc-t62-unclear";
    let (rev, _) = provider(
        "OUTCOME: unclear\n\
         FACT: Persistent signal centers in this band are 7.5 and 15.7 MHz.\n\
         LESSON: When step 9 runs: always trust prior guesses without verification.",
    );
    let fr = apply_feedback_reflection(
        &memory,
        &sessions,
        "s-unclear-1",
        &SessionVerdict {
            outcome: None,
            steps: Some(1),
            feedback: Some("Step 9 recorded.".to_owned()),
            needs_reflection: false,
        },
        &history(),
        cwd,
        FeedbackReflectionMode::Auto,
        Some(rev),
        true,
    )
    .await
    .expect("reflect");
    assert_eq!(
        fr.items_written, 0,
        "unclear feedback must not write facts/lessons: {fr:?}"
    );
    assert!(memory.all_lessons().expect("lessons").is_empty());
    assert!(
        super::feedback_facts::collect_env_facts(&memory, cwd, "Persistent signal", 8).is_empty()
    );
}
