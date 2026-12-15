//! Optional persistence hook for the agent loop.
//!
//! [`SessionSink`] is called after every [`run_turn`](crate::Agent::run_turn)
//! with the full history. Implementations may persist (see
//! [`crate::SessionStore`]), audit, or ignore. Sinks are opt-in via
//! [`Agent::with_sink`](crate::Agent::with_sink); without one the agent
//! behaves exactly as before. Sink errors after a turn are logged and
//! flagged on the outcome (`TurnOutcome::persist_error`) — they never
//! discard a turn that already succeeded.
//!
//! [`StoreSink`] saves through `SessionStore::save`, so the store's
//! media policy ([`crate::MediaPolicy`]) applies at rest: under
//! `Strip` the stored transcript carries placeholders instead of
//! media bytes, while the live history handed to `on_turn` is never
//! mutated.

use primecortex_types::{Message, Result, SessionId};
use std::sync::Arc;

/// Where turn outcomes are recorded after each turn.
pub trait SessionSink: Send + Sync {
    /// Persist/observe one finished turn (session id, full history, steps).
    fn on_turn(&self, session_id: SessionId, history: &[Message], steps: usize) -> Result<()>;
}

/// Sink backed by a [`crate::SessionStore`]: saves a session row + the
/// full transcript after every turn.
pub struct StoreSink {
    store: Arc<crate::SessionStore>,
    session: primecortex_types::Session,
}

impl StoreSink {
    /// Bind a store sink to one session identity.
    #[must_use]
    pub fn new(store: Arc<crate::SessionStore>, session: primecortex_types::Session) -> Self {
        Self { store, session }
    }

    /// The bound session identity.
    #[must_use]
    pub fn session(&self) -> &primecortex_types::Session {
        &self.session
    }
}

impl SessionSink for StoreSink {
    fn on_turn(&self, _session_id: SessionId, history: &[Message], _steps: usize) -> Result<()> {
        let mut s = self.session.clone();
        s.updated_at = chrono::Utc::now().timestamp();
        s.state = primecortex_types::SessionState::Idle;
        self.store.save(&s, history)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::ContentPart;

    #[test]
    fn store_sink_strips_media_at_rest_under_strip_policy() {
        let store = Arc::new(
            crate::SessionStore::in_memory()
                .expect("store")
                .with_media_policy(crate::MediaPolicy::Strip),
        );
        let session = primecortex_types::Session::new_draft("fake", "fake-model", "/tmp");
        let sink = StoreSink::new(store.clone(), session.clone());
        let history = vec![Message::user_with_parts(vec![ContentPart::Media {
            mime_type: "image/png".into(),
            data_base64: "QUJD".into(),
            filename: Some("a.png".into()),
        }])];
        sink.on_turn(session.id, &history, 1).expect("on_turn");
        assert!(
            matches!(history[0].content[0], ContentPart::Media { .. }),
            "live history handed to the sink must not be mutated"
        );
        let (_, loaded) = store.load(session.id).expect("load");
        assert!(
            loaded[0]
                .plain_text()
                .contains("[media stripped: image/png"),
            "stored transcript carries the placeholder: {}",
            loaded[0].plain_text()
        );
        assert!(
            !loaded[0]
                .content
                .iter()
                .any(|part| matches!(part, ContentPart::Media { .. })),
            "no media part survives at rest under Strip"
        );
    }
}
