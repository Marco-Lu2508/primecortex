//! Regression tests for `run --session <id>` continuation (W6 T49):
//! a second `run` on the same id must load the first turn's
//! history, send it to the provider, and persist into the SAME
//! session — never a fresh one. Unknown ids exit 2 (no silent
//! fresh session) and `--continue` picks the newest session for
//! the cwd.
//!
//! The binary-level cases (exit codes, `session:` lines, JSON
//! `done`) live in `crates/primecortex-cli/tests/e2e.rs`; these
//! in-process cases assert the provider request itself carries
//! the first turn, which stdout cannot show.

use super::run_session::resolve_run_session;
use super::*;
use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::ToolRegistry;
use primecortex_types::Result as PcResult;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

/// Records every request's plain-text messages, then replies with
/// fixed text (no tools), so a test can prove which history the
/// second turn sent to the provider.
struct RecordingProvider {
    seen: Arc<Mutex<Vec<Vec<String>>>>,
}

impl RecordingProvider {
    fn new() -> (Self, Arc<Mutex<Vec<Vec<String>>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                seen: Arc::clone(&seen),
            },
            seen,
        )
    }
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
    fn slug(&self) -> &str {
        "fake"
    }

    fn default_model(&self) -> &str {
        "fake-model"
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> PcResult<Pin<Box<dyn futures::Stream<Item = PcResult<ProviderEvent>> + Send>>> {
        let texts = req
            .messages
            .iter()
            .map(|m| m.plain_text())
            .collect::<Vec<_>>();
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(texts);
        }
        let events = vec![
            Ok(ProviderEvent::TextDelta("ready".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn seed_session(store: &SessionStore, cwd: &str, title: &str, updated_at: i64) -> Session {
    // `save` clamps `updated_at` up to now, so seeds use far-future
    // timestamps to keep their relative order.
    let mut session = Session::new_draft("fake", "fake-model", cwd);
    session.title = Some(title.to_owned());
    session.updated_at = updated_at;
    store
        .save(&session, &[Message::user(format!("seed {title}"))])
        .expect("seed save");
    session
}

/// One turn through the exact agent shape `cmd_run` builds
/// (PersistingSink + seeded history), then asserts the provider
/// request and the persisted transcript.
#[tokio::test]
async fn continued_turn_reaches_provider_and_persists_same_id() {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let seeded = seed_session(&store, "/work", "first", 4_000_000_000);
    let loaded = store.resume(seeded.id).expect("resume seeds");
    assert_eq!(loaded.1.len(), 1, "seed transcript loads");

    let (provider, seen) = RecordingProvider::new();
    let provider: Arc<dyn Provider> = Arc::new(provider);
    let agent = Agent::new(
        Arc::clone(&provider),
        Arc::new(ToolRegistry::new()),
        AgentConfig::default(),
    )
    .with_sink(Arc::new(PersistingSink {
        store: Arc::clone(&store),
        session: loaded.0.clone(),
    }));
    let mut history = loaded.1;
    let ctx = ToolContext {
        cwd: "/work".to_owned(),
        session_id: seeded.id.to_string(),
    };
    agent
        .run_turn(&mut history, "second prompt".to_owned(), &ctx)
        .await
        .expect("turn runs");

    let seen = seen.lock().expect("lock");
    let first_request = seen.first().expect("provider saw a request");
    assert!(
        first_request.iter().any(|t| t.contains("seed first")),
        "second turn must carry the first turn's messages: {first_request:?}"
    );
    assert!(
        first_request.iter().any(|t| t.contains("second prompt")),
        "second turn must carry the new prompt: {first_request:?}"
    );
    drop(seen);

    let listed = store.list().expect("list");
    assert_eq!(listed.len(), 1, "continuation must not fork a new session");
    assert_eq!(listed[0].id, seeded.id);
    let (_, persisted) = store.load(seeded.id).expect("reload");
    let texts: Vec<String> = persisted.iter().map(Message::plain_text).collect();
    assert!(
        texts.iter().any(|t| t.contains("seed first")),
        "first prompt persisted: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("second prompt")),
        "second prompt persisted: {texts:?}"
    );
}

#[test]
fn resolve_run_session_unknown_id_is_named_error() {
    let store = SessionStore::in_memory().expect("store");
    let fake: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ready"));
    let missing = uuid::Uuid::new_v4();
    let err = resolve_run_session(&store, Some(&missing.to_string()), false, "/work", &fake)
        .expect_err("unknown id must error, never a fresh session");
    let message = err.to_string();
    assert!(message.contains("--session"), "{message}");
    assert!(message.contains(&missing.to_string()), "{message}");
}

#[test]
fn resolve_run_session_continue_picks_newest_for_cwd() {
    let store = SessionStore::in_memory().expect("store");
    let fake: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ready"));
    let older = seed_session(&store, "/work", "older", 4_000_000_000);
    let newer = seed_session(&store, "/work", "newer", 4_000_000_100);
    // Newest overall, but a different cwd: `--continue` must skip it.
    let _other = seed_session(&store, "/elsewhere", "other", 4_000_000_200);

    let (session, history) =
        resolve_run_session(&store, None, true, "/work", &fake).expect("continue");
    assert_eq!(session.id, newer.id, "continue picks newest for the cwd");
    assert_ne!(session.id, older.id);
    assert_eq!(history.len(), 1);
    assert!(
        history[0].plain_text().contains("seed newer"),
        "{history:?}"
    );

    // `--session` beats `--continue` when both are given.
    let (session, _) =
        resolve_run_session(&store, Some(&older.id.to_string()), true, "/work", &fake)
            .expect("explicit wins");
    assert_eq!(session.id, older.id);

    // `--continue` with no session for the cwd: named error, not fresh.
    let empty = SessionStore::in_memory().expect("store");
    let err = resolve_run_session(&empty, None, true, "/work", &fake)
        .expect_err("no session to continue must error");
    assert!(err.to_string().contains("--continue"), "{err}");

    // Neither flag: fresh draft (the historical default).
    let (session, history) =
        resolve_run_session(&store, None, false, "/work", &fake).expect("fresh draft");
    assert!(history.is_empty());
    assert_ne!(session.id, older.id);
    assert_ne!(session.id, newer.id);
}
