//! Optional persistence hook for the agent loop.
//!
//! [`SessionSink`] is called after every [`run_turn`](crate::Agent::run_turn)
//! with the full history. Implementations may persist (see
//! [`crate::SessionStore`]), audit, or ignore. Sinks are opt-in via
//! [`Agent::with_sink`](crate::Agent::with_sink); without one the agent
//! behaves exactly as before. Sink errors after a turn are logged and
//! flagged on the outcome (`TurnOutcome::persist_error`) — they never
//! discard a turn that already succeeded.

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
