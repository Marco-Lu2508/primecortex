//! T54 unknown-outcome verdict tests: free-text feedback with
//! no structured pass/fail. The reflection judges the outcome
//! itself (`OUTCOME:` line); utility counters stay untouched.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{
    FeedbackReflectionMode, SessionStore, SessionVerdict, apply_feedback_reflection,
    record_session_verdict,
};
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
        "scripted-outcome"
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
                prompt_tokens: Some(5),
                completion_tokens: Some(5),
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

fn tmp_cwd(tag: &str) -> String {
    let d = std::env::temp_dir().join(format!("pc-t54-{tag}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d.to_string_lossy().into_owned()
}

fn hist() -> Vec<Message> {
    vec![
        Message::user("Which column holds the order total?"),
        Message {
            role: primecortex_types::Role::Assistant,
            content: vec![primecortex_types::ContentPart::Text {
                text: "The amount column.".to_owned(),
            }],
        },
    ]
}

const CORRECTION_REPLY: &str = "OUTCOME: failed\n\
CORRECTION: `amount` is wrong; use `total_cents` for order totals in this shop.";

#[tokio::test]
async fn unknown_outcome_correction_stores_fact_counters_untouched() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = tmp_cwd("corr");
    // Seed a rendered lesson so counter movement is observable.
    let mut lesson = primecortex_memory::Lesson::new(
        "When running tests use ./ci/test.sh --fast because tools helper imports need PYTHONPATH setup.",
        primecortex_memory::lessons::LessonProvenance::verified("t54", "s", 1_700_000_000),
    );
    lesson.scope_glob = "ci/**".to_owned();
    let lesson_id = memory.upsert_lesson(&lesson).expect("insert");
    sessions
        .record_turn_injections(&[primecortex_core::TurnInjection {
            seq: 0,
            session_id: "unk-1".to_owned(),
            turn_index: 1,
            step: 0,
            kind: "lesson".to_owned(),
            item_id: lesson_id.clone(),
            chars: 10,
            provenance: "store".to_owned(),
            included: true,
            created_at: 0,
        }])
        .expect("record");
    let verdict = SessionVerdict {
        outcome: None,
        steps: None,
        feedback: Some("INCORRECT. The right answer uses total_cents.".to_owned()),
        needs_reflection: false,
    };
    let report = record_session_verdict(&memory, &sessions, "unk-1", verdict.clone(), &[], None)
        .expect("record unknown");
    assert!(report.applied, "{report:?}");
    assert!(
        report.classified.is_empty(),
        "unknown touches no counters: {report:?}"
    );
    let row = memory.session_verdict("unk-1").expect("row").expect("row");
    assert_eq!(row.passed, None, "row outcome unknown: {row:?}");
    let (rev, captured) = provider(CORRECTION_REPLY);
    let fr = apply_feedback_reflection(
        &memory,
        &sessions,
        "unk-1",
        &verdict,
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev),
        true,
    )
    .await
    .expect("reflect");
    assert!(fr.ran, "{fr:?}");
    assert!(fr.items_written >= 1, "correction stored: {fr:?}");
    // Prompt asks the reviewer to judge.
    let user = {
        let calls = captured.lock().expect("lock");
        calls[0].messages[0].plain_text()
    };
    assert!(user.contains("unknown"), "unknown prompt: {user:.300}");
    // Counters untouched by both verdict and reviewer OUTCOME.
    let util = memory.lesson_utility(&lesson_id).expect("util");
    assert_eq!(util.rendered, 0, "{util:?}");
    assert_eq!(util.helpful + util.harmful, 0, "{util:?}");
    let stored = memory
        .get(&fr.fact_ids[0])
        .expect("fact")
        .expect("fact row");
    assert!(stored.text.contains("total_cents"), "{}", stored.text);
    // Reviewer judgment recorded for reporting only.
    let row2 = memory
        .session_verdict("unk-1")
        .expect("row2")
        .expect("row2");
    assert_eq!(row2.judged_outcome, Some(false), "{row2:?}");
    assert_eq!(row2.passed, None, "caller outcome stays unknown: {row2:?}");
    // Idempotence: second reflection call does nothing new.
    let (rev2, _) = provider(CORRECTION_REPLY);
    let fr2 = apply_feedback_reflection(
        &memory,
        &sessions,
        "unk-1",
        &verdict,
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev2),
        true,
    )
    .await
    .expect("second");
    assert_eq!(
        fr2.items_written, fr.items_written,
        "no double store (dedupe): {fr2:?} vs {fr:?}"
    );
}

#[tokio::test]
async fn unknown_passed_judgment_stores_nothing() {
    let memory = MemoryStore::in_memory().expect("memory");
    let sessions = SessionStore::in_memory().expect("sessions");
    let cwd = tmp_cwd("pass");
    let (rev, _) = provider("OUTCOME: passed");
    let fr = apply_feedback_reflection(
        &memory,
        &sessions,
        "unk-pass",
        &SessionVerdict {
            outcome: None,
            steps: None,
            feedback: Some("CORRECT! Well done.".to_owned()),
            needs_reflection: false,
        },
        &hist(),
        &cwd,
        FeedbackReflectionMode::Auto,
        Some(rev),
        true,
    )
    .await
    .expect("reflect");
    assert!(fr.ran, "{fr:?}");
    assert_eq!(fr.items_written, 0, "{fr:?}");
    assert!(memory.all_lessons().expect("l").is_empty());
}
