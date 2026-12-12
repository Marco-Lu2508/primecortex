//! Async runtime wiring for the TUI.
//!
//! The event loop (built in `main.rs`) polls crossterm keys, maps them
//! to [`super::state::Key`] and calls [`TuiRuntime::handle_key`]; between
//! keys it calls [`TuiRuntime::poll_worker`] to drain turn events.
//!
//! A turn runs in a spawned task that owns the transcript `history` and
//! hands it back in the completion message. The agent is rebuilt per
//! turn through a factory (see [`TuiRuntime::new`]) so its sink always
//! matches the session being continued. Observer/approver callbacks
//! only enqueue channel messages — they never touch the terminal.

use super::state::{Effect, Key, TuiState, TurnEvent, compact_json, messages_to_lines};
use primecortex_core::{Agent, AsyncApprover, SessionSink, SessionStore, TurnObserver};
use primecortex_types::{Message, Session, SessionId};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Messages the turn task / approver send into the event loop.
#[derive(Debug)]
pub enum WorkerMsg {
    /// An observer event for the state machine.
    Event(TurnEvent),
    /// A gated tool needs the user's `y`/`n` answer.
    ApprovalAsk {
        /// Tool name being gated.
        tool: String,
        /// JSON arguments (summarised for display by the runtime).
        arguments: serde_json::Value,
        /// Responder the approver awaits.
        responder: oneshot::Sender<bool>,
    },
    /// The turn task finished and returned the mutated history.
    TurnDone {
        /// Full history after the turn (ownership back to the loop).
        history: Vec<Message>,
        /// `true` when the agent returned an outcome (incl. cancelled).
        ok: bool,
        /// One-line transcript summary, or the error text when `!ok`.
        summary: String,
        /// Session that now owns the transcript.
        session_id: SessionId,
    },
}

/// `TurnObserver` that forwards deltas/tool boundaries into the loop.
/// Drops (never blocks) when the channel is full: deltas are cosmetic.
struct ChannelObserver {
    tx: mpsc::Sender<WorkerMsg>,
}

impl TurnObserver for ChannelObserver {
    fn on_text_delta(&self, delta: &str) {
        let _ = self
            .tx
            .try_send(WorkerMsg::Event(TurnEvent::TextDelta(delta.to_owned())));
    }

    fn on_tool_started(&self, tool: &str, arguments: &serde_json::Value) {
        let _ = self.tx.try_send(WorkerMsg::Event(TurnEvent::ToolStarted {
            name: tool.to_owned(),
            args_summary: compact_json(arguments),
        }));
    }

    fn on_tool_finished(&self, tool: &str, is_error: bool) {
        let _ = self.tx.try_send(WorkerMsg::Event(TurnEvent::ToolFinished {
            name: tool.to_owned(),
            is_error,
        }));
    }

    fn on_thinking_delta(&self, delta: &str) {
        let _ = self
            .tx
            .try_send(WorkerMsg::Event(TurnEvent::ThinkingDelta(delta.to_owned())));
    }
}

/// `AsyncApprover` that parks the agent turn until the event loop
/// answers via the state machine (`y`/`n`, Esc, Ctrl-C, quit).
struct ChannelApprover {
    tx: mpsc::Sender<WorkerMsg>,
}

#[async_trait::async_trait]
impl AsyncApprover for ChannelApprover {
    async fn approve(&self, _session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
        let (responder, answer) = oneshot::channel();
        let msg = WorkerMsg::ApprovalAsk {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
            responder,
        };
        if self.tx.send(msg).await.is_err() {
            return false;
        }
        answer.await.unwrap_or(false)
    }
}

/// Builds one agent per turn bound to `session` (sink + observer +
/// approver wired to `tx`). Supplied by the binary entrypoint.
pub type AgentFactory = Arc<dyn Fn(Session, mpsc::Sender<WorkerMsg>) -> Agent + Send + Sync>;

/// Creates a fresh draft session (provider slug/model + cwd known by the
/// entrypoint). Supplied alongside [`AgentFactory`].
pub type NewSessionFactory = Arc<dyn Fn() -> Session + Send + Sync>;

/// Persistence sink for the TUI agents: same rule as the CLI repl sink —
/// the title derives from the first user message once a turn lands.
struct TuiPersistSink {
    store: Arc<SessionStore>,
    session: Session,
}

impl SessionSink for TuiPersistSink {
    fn on_turn(
        &self,
        _session_id: SessionId,
        history: &[Message],
        _steps: usize,
    ) -> primecortex_types::Result<()> {
        let mut session = self.session.clone();
        if session.title.is_none()
            && let Some(first) = history
                .iter()
                .find(|m| m.role == primecortex_types::Role::User)
        {
            let title: String = first.plain_text().chars().take(80).collect();
            if !title.is_empty() {
                session.title = Some(title);
            }
        }
        session.updated_at = chrono::Utc::now().timestamp();
        session.state = primecortex_types::SessionState::Idle;
        self.store.save(&session, history)
    }
}

/// Wrap with sink + observer + keyboard approver (interactive default).
#[must_use]
pub fn tui_agent(
    agent: Agent,
    store: Arc<SessionStore>,
    session: Session,
    tx: mpsc::Sender<WorkerMsg>,
) -> Agent {
    let sink: Arc<dyn SessionSink> = Arc::new(TuiPersistSink { store, session });
    let observer: primecortex_core::SharedTurnObserver =
        Arc::new(ChannelObserver { tx: tx.clone() });
    let approver: primecortex_core::SharedAsyncApprover =
        Arc::new(ChannelApprover { tx: tx.clone() });
    agent
        .with_sink(sink)
        .with_observer(observer)
        .with_async_approver(approver)
}

/// Wrap with sink + observer only; the caller installs its own (sync)
/// approver on `agent` first (`--approve-all` / `--deny-gated` modes,
/// where the async keyboard approver must not win over the flag).
#[must_use]
pub fn tui_agent_without_approver(
    agent: Agent,
    store: Arc<SessionStore>,
    session: Session,
    tx: mpsc::Sender<WorkerMsg>,
) -> Agent {
    let sink: Arc<dyn SessionSink> = Arc::new(TuiPersistSink { store, session });
    let observer: primecortex_core::SharedTurnObserver = Arc::new(ChannelObserver { tx });
    agent.with_sink(sink).with_observer(observer)
}

/// The live TUI machine: state + handles needed to execute effects.
pub struct TuiRuntime {
    state: TuiState,
    store: Arc<SessionStore>,
    cwd: String,
    agent_factory: AgentFactory,
    new_session: NewSessionFactory,
    /// Session the next turn continues (draft until its first turn is
    /// persisted by the sink; replaced on load/new).
    current_session: Session,
    /// Transcript of `current_session` (owned by the next turn task).
    history: Vec<Message>,
    /// Approver responder parked while a gated tool waits.
    pending_responder: Option<oneshot::Sender<bool>>,
    /// Token of the in-flight turn (if any).
    turn_cancel: Option<CancellationToken>,
    /// Coordinator channel into the event loop.
    tx: mpsc::Sender<WorkerMsg>,
    rx: mpsc::Receiver<WorkerMsg>,
    /// Set when an effect asked to quit.
    quit_requested: bool,
    /// Model override from `/model` (wins over the session's model on
    /// the next turn spawn).
    model_override: Option<String>,
    /// Reasoning effort override from `/reasoning`.
    reasoning_override: Option<String>,
    /// Personality override from `/personality`.
    personality_override: Option<String>,
}

impl TuiRuntime {
    /// Build the runtime. `initial_session`/`initial_history` resume a
    /// stored session; with `None` a fresh draft becomes current (its
    /// store row appears only after the first turn).
    pub fn new(
        store: Arc<SessionStore>,
        cwd: String,
        agent_factory: AgentFactory,
        new_session: NewSessionFactory,
        initial_session: Option<Session>,
        initial_history: Vec<Message>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(256);
        let current_session = initial_session.clone().unwrap_or_else(|| new_session());
        let mut state = TuiState::new();
        if let Some(session) = &initial_session {
            let lines = messages_to_lines(&initial_history);
            state.load_transcript(session.id, lines);
        }
        Self {
            state,
            store,
            cwd,
            agent_factory,
            new_session,
            current_session,
            history: initial_history,
            pending_responder: None,
            turn_cancel: None,
            tx,
            rx,
            quit_requested: false,
            model_override: None,
            reasoning_override: None,
            personality_override: None,
        }
    }

    /// Current state for rendering.
    #[must_use]
    pub fn state(&self) -> &TuiState {
        &self.state
    }

    /// Mutable access to TUI metadata fields (`cwd`, `profile`, `tool_names`).
    pub fn state_mut(&mut self) -> &mut TuiState {
        &mut self.state
    }

    /// Whether the event loop should exit now.
    #[must_use]
    pub fn should_quit(&self) -> bool {
        self.quit_requested || self.state.quit
    }

    /// Refresh the session list mirror from the store.
    pub fn refresh_sessions(&mut self) {
        match self.store.list() {
            Ok(sessions) => self.state.apply_event(TurnEvent::SessionsLoaded(sessions)),
            Err(e) => self
                .state
                .apply_event(TurnEvent::Notice(format!("could not list sessions: {e}"))),
        }
    }

    /// Handle one mapped key: run the reducer, execute its effects.
    pub fn handle_key(&mut self, key: Key) {
        let effects = self.state.apply_key(key);
        self.execute(effects);
    }

    /// Handle one translated mouse event (wheel / pane clicks).
    pub fn handle_mouse(&mut self, kind: super::state::MouseKind) {
        let effects = self.state.apply_mouse(kind);
        self.execute(effects);
    }

    /// Seed the state labels the reducer cannot derive itself:
    /// tool names for `/tools`, current model + reasoning for the
    /// header. Called once by the binary entrypoint.
    pub fn set_labels(&mut self, tool_names: Vec<String>, model: String, reasoning: String) {
        self.state.tool_names = tool_names;
        self.state.model = model;
        self.state.reasoning_effort = reasoning;
    }

    /// Current `/model` override (for the entrypoint's next factory
    /// call to build a provider with the new model, if it polls).
    #[must_use]
    pub fn model_override(&self) -> Option<&str> {
        self.model_override.as_deref()
    }

    /// Current `/reasoning` override.
    #[must_use]
    pub fn reasoning_override(&self) -> Option<&str> {
        self.reasoning_override.as_deref()
    }

    /// Current `/personality` override.
    #[must_use]
    pub fn personality_override(&self) -> Option<&str> {
        self.personality_override.as_deref()
    }

    /// Drain pending worker messages without blocking (event-loop tick).
    pub fn poll_worker(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            self.handle_worker_msg(msg);
        }
    }

    fn handle_worker_msg(&mut self, msg: WorkerMsg) {
        match msg {
            WorkerMsg::Event(event) => self.state.apply_event(event),
            WorkerMsg::ApprovalAsk {
                tool,
                arguments,
                responder,
            } => {
                // The agent asks sequentially, so nothing should be
                // parked already; deny defensively if it ever happens.
                if let Some(old) = self.pending_responder.take() {
                    let _ = old.send(false);
                }
                let summary = compact_json(&arguments);
                self.pending_responder = Some(responder);
                self.state.apply_event(TurnEvent::ApprovalRequested {
                    tool,
                    arguments_summary: summary,
                });
            }
            WorkerMsg::TurnDone {
                history,
                ok,
                summary,
                session_id,
            } => {
                self.history = history;
                self.turn_cancel = None;
                if ok {
                    self.state.apply_event(TurnEvent::TurnFinished { summary });
                } else {
                    self.state
                        .apply_event(TurnEvent::TurnFailed { message: summary });
                }
                self.state
                    .apply_event(TurnEvent::SessionActivated { session_id });
                self.refresh_sessions();
            }
        }
    }

    fn execute(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::SubmitTurn(text) => self.spawn_turn(text),
                Effect::CancelTurn => {
                    if let Some(token) = self.turn_cancel.take() {
                        token.cancel();
                    }
                }
                Effect::AnswerApproval(allowed) => {
                    if let Some(responder) = self.pending_responder.take() {
                        let _ = responder.send(allowed);
                    }
                }
                Effect::LoadSession(id) => self.load_session(id),
                Effect::RefreshSessions => self.refresh_sessions(),
                Effect::ShowSessions => self.refresh_sessions(),
                Effect::SetModel(name) => {
                    self.model_override = Some(name.clone());
                    self.current_session.model.clone_from(&name);
                    self.state.model = name;
                }
                Effect::SetPersonality(name) => {
                    self.personality_override = Some(name.clone());
                    self.state.personality = name;
                }
                Effect::SetReasoning(effort) => {
                    self.reasoning_override = Some(effort.clone());
                    self.state.reasoning_effort = effort;
                }
                Effect::ForkSession(id) => self.fork_session(id),
                Effect::DeleteSession(id) => self.delete_session(id),
                Effect::NewSession => {
                    self.current_session = (self.new_session)();
                    self.history.clear();
                    self.state.start_new_session();
                }
                Effect::Quit => {
                    self.quit_requested = true;
                    if let Some(token) = self.turn_cancel.take() {
                        token.cancel();
                    }
                    if let Some(responder) = self.pending_responder.take() {
                        let _ = responder.send(false);
                    }
                }
            }
        }
    }

    fn load_session(&mut self, id: SessionId) {
        match self.store.load(id) {
            Ok((session, messages)) => {
                let lines = messages_to_lines(&messages);
                self.history = messages;
                self.current_session = session.clone();
                self.state.load_transcript(session.id, lines);
            }
            Err(e) => {
                self.state.apply_event(TurnEvent::Notice(format!(
                    "could not open session {id}: {e}"
                )));
            }
        }
    }

    fn fork_session(&mut self, id: SessionId) {
        match self.store.fork(id, None) {
            Ok((session, messages)) => {
                let lines = messages_to_lines(&messages);
                self.history = messages;
                self.current_session = session.clone();
                self.state.load_transcript(session.id, lines);
                self.state.apply_event(TurnEvent::Notice(format!(
                    "forked session {id} -> {}",
                    session.id
                )));
                self.refresh_sessions();
            }
            Err(e) => {
                self.state.apply_event(TurnEvent::Notice(format!(
                    "could not fork session {id}: {e}"
                )));
            }
        }
    }

    fn delete_session(&mut self, id: SessionId) {
        match self.store.delete(id) {
            Ok(()) => {
                self.state
                    .apply_event(TurnEvent::Notice(format!("deleted session {id}")));
                if self.current_session.id == id {
                    self.current_session = (self.new_session)();
                    self.history.clear();
                    self.state.start_new_session();
                }
                self.refresh_sessions();
            }
            Err(e) => {
                self.state.apply_event(TurnEvent::Notice(format!(
                    "could not delete session {id}: {e}"
                )));
            }
        }
    }

    fn spawn_turn(&mut self, text: String) {
        let session = self.current_session.clone();
        let agent = (self.agent_factory)(session.clone(), self.tx.clone());
        let tx = self.tx.clone();
        let token = CancellationToken::new();
        self.turn_cancel = Some(token.clone());
        let mut history = std::mem::take(&mut self.history);
        let cwd = self.cwd.clone();
        let session_id = session.id;
        tokio::spawn(async move {
            let ctx = primecortex_tools::ToolContext {
                cwd,
                session_id: session_id.to_string(),
            };
            let (ok, summary) = match agent
                .run_turn_cancellable(&mut history, text, &ctx, token)
                .await
            {
                Ok(outcome) => {
                    let summary = if outcome.cancelled {
                        "[cancelled — partial text kept]".to_owned()
                    } else {
                        format!(
                            "[done: steps={} tools={} prompt={} completion={}]",
                            outcome.steps,
                            outcome.tools_run.len(),
                            outcome.usage.prompt_tokens,
                            outcome.usage.completion_tokens
                        )
                    };
                    (true, summary)
                }
                Err(e) => (false, e.to_string()),
            };
            let _ = tx
                .send(WorkerMsg::TurnDone {
                    history,
                    ok,
                    summary,
                    session_id,
                })
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_core::AgentConfig;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::{ToolRegistry, builtin_registry};
    use std::sync::Arc;

    fn fake_factory(store: Arc<SessionStore>) -> AgentFactory {
        Arc::new(move |session: Session, tx| {
            tui_agent(
                Agent::new(
                    Arc::new(FakeProvider::text_only("antwort aus fake")),
                    Arc::new(builtin_registry()),
                    AgentConfig::default(),
                ),
                Arc::clone(&store),
                session,
                tx,
            )
        })
    }

    #[tokio::test]
    async fn runtime_turn_streams_and_persists() {
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let store2 = Arc::clone(&store);
        let new_session: NewSessionFactory =
            Arc::new(|| Session::new_draft("fake", "fake-model", "/tmp"));
        let mut rt = TuiRuntime::new(
            Arc::clone(&store),
            "/tmp".to_owned(),
            fake_factory(store2),
            new_session,
            None,
            Vec::new(),
        );
        for c in "hallo".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        assert!(rt.state().running);
        // Pump worker messages until the turn reports back.
        for _ in 0..100 {
            rt.poll_worker();
            if !rt.state().running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!rt.state().running, "turn must finish");
        let text = rt
            .state()
            .lines
            .iter()
            .filter_map(|l| match l {
                super::super::state::TranscriptLine::Assistant(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(text.contains("antwort aus fake"), "streamed text: {text}");
        // The sink persisted the session; it is active now.
        let active = rt.state().active_session.expect("active session");
        assert_eq!(rt.state().sessions.len(), 1);
        let (_loaded, messages) = store.load(active).expect("load persisted");
        assert!(!messages.is_empty());
    }

    #[tokio::test]
    async fn runtime_approval_park_answers_via_state() {
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let store2 = Arc::clone(&store);
        // shell.run gated tool, scripted once-provider, y must allow.
        let registry: Arc<ToolRegistry> = {
            let mut r = ToolRegistry::new();
            r.register(Arc::new(primecortex_tools::builtins::ShellRunTool));
            Arc::new(r)
        };
        let new_session: NewSessionFactory =
            Arc::new(|| Session::new_draft("fake", "fake-model", "/tmp"));
        let factory: AgentFactory = Arc::new(move |session: Session, tx| {
            tui_agent(
                Agent::new(
                    Arc::new(ShellOnceProvider(std::sync::atomic::AtomicBool::new(false))),
                    Arc::clone(&registry),
                    AgentConfig::default(),
                ),
                Arc::clone(&store2),
                session,
                tx,
            )
        });
        let mut rt = TuiRuntime::new(
            Arc::clone(&store),
            "/tmp".to_owned(),
            factory,
            new_session,
            None,
            Vec::new(),
        );
        for c in "run?".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        // Wait until the approval question is parked in the state.
        for _ in 0..200 {
            rt.poll_worker();
            if rt.state().pending_approval.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let pending = rt
            .state()
            .pending_approval
            .clone()
            .expect("approval parked");
        assert_eq!(pending.tool, "shell.run");
        rt.handle_key(Key::Char('y'));
        assert!(rt.state().pending_approval.is_none());
        for _ in 0..200 {
            rt.poll_worker();
            if !rt.state().running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!rt.state().running, "turn must finish after approval");
        let active = rt.state().active_session.expect("active session");
        let (_loaded, messages) = store.load(active).expect("load persisted");
        let joined = messages
            .iter()
            .map(|m| serde_json::to_string(m).unwrap_or_default())
            .collect::<String>();
        assert!(joined.contains("shell.run"), "{joined}");
        assert!(!joined.contains("was not approved"), "{joined}");
    }

    #[tokio::test]
    async fn runtime_model_override_and_delete_active_session() {
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let store2 = Arc::clone(&store);
        let new_session: NewSessionFactory =
            Arc::new(|| Session::new_draft("fake", "fake-model", "/tmp"));
        let mut rt = TuiRuntime::new(
            Arc::clone(&store),
            "/tmp".to_owned(),
            fake_factory(store2),
            new_session,
            None,
            Vec::new(),
        );
        rt.set_labels(
            vec!["fs.read".to_owned()],
            "fake-model".to_owned(),
            "max".to_owned(),
        );
        // /model sets the override + state label.
        for c in "/model gpt-x".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        assert_eq!(rt.model_override(), Some("gpt-x"));
        assert_eq!(rt.state().model, "gpt-x");
        // /tools lists the seeded names.
        for c in "/tools".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        assert!(
            rt.state().lines.iter().any(|l| matches!(
                l,
                super::super::state::TranscriptLine::System(t) if t.contains("fs.read")
            )),
            "tools listing missing"
        );
        // One real turn so a persisted session exists, then /delete + y.
        for c in "hallo".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        for _ in 0..100 {
            rt.poll_worker();
            if !rt.state().running {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let active = rt.state().active_session.expect("active session");
        for c in "/delete".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        assert_eq!(rt.state().pending_delete, Some(active));
        rt.handle_key(Key::Char('y'));
        assert!(rt.state().pending_delete.is_none());
        assert!(store.load(active).is_err(), "session must be deleted");
        assert!(
            rt.state().active_session.is_none(),
            "fresh draft after delete"
        );
    }

    #[test]
    fn runtime_mouse_click_loads_and_wheel_scrolls() {
        // Pure reducer mouse path through the runtime (no IO).
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let store2 = Arc::clone(&store);
        let new_session: NewSessionFactory =
            Arc::new(|| Session::new_draft("fake", "fake-model", "/tmp"));
        let mut rt = TuiRuntime::new(
            Arc::clone(&store),
            "/tmp".to_owned(),
            fake_factory(store2),
            new_session,
            None,
            Vec::new(),
        );
        rt.handle_mouse(super::super::state::MouseKind::ScrollUp);
        assert_eq!(rt.state().scroll, 3);
        rt.handle_mouse(super::super::state::MouseKind::ScrollDown);
        assert_eq!(rt.state().scroll, 0);
    }

    /// Emits one gated `shell.run` call, then plain text (see core tests).
    struct ShellOnceProvider(std::sync::atomic::AtomicBool);

    #[async_trait::async_trait]
    impl primecortex_provider::Provider for ShellOnceProvider {
        fn slug(&self) -> &str {
            "shell-once"
        }
        fn default_model(&self) -> &str {
            "shell-once-model"
        }
        async fn stream(
            &self,
            _req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            use std::sync::atomic::Ordering;
            let mut events = Vec::new();
            if self.0.swap(true, Ordering::SeqCst) {
                events.push(Ok(primecortex_provider::ProviderEvent::TextDelta(
                    "after".to_owned(),
                )));
            } else {
                events.push(Ok(primecortex_provider::ProviderEvent::ToolCall(
                    primecortex_provider::ToolCallRequest {
                        id: "c1".to_owned(),
                        name: "shell.run".to_owned(),
                        arguments: serde_json::json!({"command": "true"}),
                    },
                )));
            }
            events.push(Ok(primecortex_provider::ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
}
