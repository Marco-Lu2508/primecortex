//! Async runtime wiring for the TUI.
//!
//! The event loop (in `main.rs`) runs `tokio::select!` on crossterm events
//! and [`TuiRuntime::recv_worker`] — zero idle polling CPU and sub-millisecond
//! key/mouse/streaming response.

use super::preview;
use super::state::{
    Effect, Key, TuiMcpItem, TuiMemoryItem, TuiPluginItem, TuiProviderItem, TuiScheduleItem,
    TuiSkillItem, TuiState, TurnEvent, compact_json, messages_to_lines,
};
use primecortex_core::{Agent, AsyncApprover, SessionSink, SessionStore, TurnObserver};
use primecortex_memory::MemoryStore;
use primecortex_orchestrate::{JobStore as _, PluginStore};
use primecortex_provider::catalog::{
    CustomProviderSpec, PROVIDER_CATALOG, ProvidersConfig, WireKind, find_provider, mask_key,
};
use primecortex_skills::SkillRegistry;
use primecortex_tools::McpConfig;
use primecortex_types::{MemoryEntry, MemoryKind, Message, Session, SessionId};
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Messages the turn task / approver / hub tasks send into the event loop.
#[derive(Debug)]
pub enum WorkerMsg {
    Event(TurnEvent),
    ApprovalAsk {
        tool: String,
        arguments: serde_json::Value,
        responder: oneshot::Sender<bool>,
    },
    TurnDone {
        history: Vec<Message>,
        ok: bool,
        summary: String,
        session_id: SessionId,
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
    },
    /// A `spawn_blocking` save finished; applied on the loop thread.
    BlockingDone(BlockingOutcome),
    /// A confined file preview finished (blocking read + git status).
    FilePreviewLoaded {
        path: String,
        content: String,
        git_status: String,
    },
    /// A git-diff preview finished (blocking git subprocesses).
    GitDiffLoaded {
        content: String,
        git_status: String,
    },
    /// A blocking session load finished.
    SessionLoaded {
        id: SessionId,
        result: Result<(Session, Vec<Message>), String>,
    },
    /// A blocking session fork finished.
    SessionForked {
        from: SessionId,
        result: Result<(Session, Vec<Message>), String>,
    },
    /// A blocking session delete finished.
    SessionDeleted {
        id: SessionId,
        result: Result<(), String>,
    },
}

/// Provider activation applied when a blocking save completes.
#[derive(Debug, Clone)]
pub struct ActivatedProvider {
    /// Provider slug/id just saved + activated.
    pub provider_id: String,
    /// Effective model chosen for the activation.
    pub model: String,
    /// Provider-config status label (key presence etc.).
    pub key_status: String,
}

/// Outcome of one `spawn_blocking` save, applied in `handle_worker_msg`.
#[derive(Debug, Default)]
pub struct BlockingOutcome {
    /// Text for the modal status line (`None` keeps the old text).
    pub modal_status: Option<String>,
    /// Transient notice line (`None` = no notice).
    pub notice: Option<String>,
    /// Provider activation to apply (`None` = keep current provider).
    pub activated: Option<ActivatedProvider>,
    /// Provider id whose activation to clear when it is current.
    pub deactivate: Option<String>,
    /// Refresh hub data after applying (saves that change listings).
    pub refresh_hub: bool,
    /// Compacted history to adopt (CLI-20: computed off-loop).
    pub compacted_history: Option<Vec<Message>>,
}

impl BlockingOutcome {
    fn modal(status: String) -> Self {
        Self {
            modal_status: Some(status),
            refresh_hub: true,
            ..Self::default()
        }
    }

    fn notice(text: String) -> Self {
        Self {
            notice: Some(text),
            ..Self::default()
        }
    }
}

/// Run `work` on a blocking thread when a tokio runtime is present
/// (production event loop + `#[tokio::test]`), else inline.
///
/// The inline fallback keeps headless unit tests deterministic:
/// outside a runtime there is no event loop to block, and the
/// closure's channel send lands in the buffered worker channel for
/// the test's next `poll_worker`.
fn run_blocking<F>(work: F)
where
    F: FnOnce() + Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::spawn_blocking(work);
    } else {
        work();
    }
}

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

    fn on_tool_result(&self, tool: &str, _is_error: bool, output_preview: &str) {
        let _ = self.tx.try_send(WorkerMsg::Event(TurnEvent::ToolOutput {
            name: tool.to_owned(),
            output: output_preview.to_owned(),
        }));
    }

    fn on_steer_applied(&self, steer_text: &str) {
        let _ = self.tx.try_send(WorkerMsg::Event(TurnEvent::SteerApplied(
            steer_text.to_owned(),
        )));
    }
}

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

pub type AgentFactory = Arc<dyn Fn(Session, mpsc::Sender<WorkerMsg>) -> Agent + Send + Sync>;
pub type NewSessionFactory = Arc<dyn Fn() -> Session + Send + Sync>;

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
        // E19: strip transient vision blobs before persisting
        // (shared helper with the web/CLI sinks).
        let clean = crate::strip_transient_vision_blobs(history);
        self.store.save(&session, &clean)
    }
}

#[must_use]
pub fn tui_agent(
    agent: Agent,
    store: Arc<SessionStore>,
    session: Session,
    tx: mpsc::Sender<WorkerMsg>,
) -> Agent {
    let session_id = session.id.to_string();
    let sink: Arc<dyn SessionSink> = Arc::new(TuiPersistSink { store, session });
    let observer: primecortex_core::SharedTurnObserver =
        Arc::new(ChannelObserver { tx: tx.clone() });
    let approver: primecortex_core::SharedAsyncApprover =
        Arc::new(ChannelApprover { tx: tx.clone() });
    agent
        .with_sink(sink)
        .with_observer(observer)
        .with_async_approver(approver)
        // Code Mode gate (A3): last, so the gate captures the TUI
        // async approver installed above.
        .with_codemode_gate(session_id)
}

#[must_use]
pub fn tui_agent_without_approver(
    agent: Agent,
    store: Arc<SessionStore>,
    session: Session,
    tx: mpsc::Sender<WorkerMsg>,
) -> Agent {
    let session_id = session.id.to_string();
    let sink: Arc<dyn SessionSink> = Arc::new(TuiPersistSink { store, session });
    let observer: primecortex_core::SharedTurnObserver = Arc::new(ChannelObserver { tx });
    agent
        .with_sink(sink)
        .with_observer(observer)
        // Code Mode gate (A3): captures the sync approver the
        // factory installed for --approve-all/--deny-gated turns.
        .with_codemode_gate(session_id)
}

/// Live TUI runtime: pure state + persistence/provider/hub handles.
pub struct TuiRuntime {
    state: TuiState,
    store: Arc<SessionStore>,
    data_dir: Option<PathBuf>,
    cwd: String,
    agent_factory: AgentFactory,
    new_session: NewSessionFactory,
    current_session: Session,
    history: Vec<Message>,
    pending_responder: Option<oneshot::Sender<bool>>,
    turn_cancel: Option<CancellationToken>,
    steer_queue: Option<Arc<Mutex<VecDeque<String>>>>,
    subagents: Arc<primecortex_core::SubagentManager>,
    tx: mpsc::Sender<WorkerMsg>,
    rx: mpsc::Receiver<WorkerMsg>,
    quit_requested: bool,
    provider_override: Option<String>,
    model_override: Option<String>,
    reasoning_override: Option<String>,
    personality_override: Option<String>,
}

impl TuiRuntime {
    pub fn new(
        store: Arc<SessionStore>,
        cwd: String,
        agent_factory: AgentFactory,
        new_session: NewSessionFactory,
        initial_session: Option<Session>,
        initial_history: Vec<Message>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(512);
        let current_session = initial_session.clone().unwrap_or_else(|| new_session());
        let mut state = TuiState::new();
        if let Some(session) = &initial_session {
            let lines = messages_to_lines(&initial_history);
            state.load_transcript(session.id, lines);
        }
        Self {
            state,
            store,
            data_dir: None,
            cwd,
            agent_factory,
            new_session,
            current_session,
            history: initial_history,
            pending_responder: None,
            turn_cancel: None,
            steer_queue: None,
            subagents: primecortex_core::SubagentManager::new(),
            tx,
            rx,
            quit_requested: false,
            provider_override: None,
            model_override: None,
            reasoning_override: None,
            personality_override: None,
        }
    }

    /// Attach the persisted data directory (enables `/connect`, `/hub`, theme persistence).
    pub fn set_data_dir(&mut self, dir: PathBuf) {
        if let Ok(cfg) = ProvidersConfig::load(&dir)
            && let Some(t) = cfg.theme
        {
            self.state.theme_slug = t;
        }
        // `/permissions` (read-only) + slash templates read the same
        // loaded rule set / template dirs the agent build used.
        let cwd = if self.state.cwd.is_empty() {
            None
        } else {
            Some(PathBuf::from(&self.state.cwd))
        };
        self.state.data_dir = dir.to_string_lossy().into_owned();
        self.state.permission_lines =
            primecortex_core::PolicyRuleSet::load_default(Some(&dir), cwd.as_deref())
                .map(|set| super::commands::permission_lines_from_set(&set))
                .unwrap_or_default();
        self.state.refresh_user_commands();
        self.data_dir = Some(dir);
        self.refresh_hub_data();
    }

    #[must_use]
    pub fn state(&self) -> &TuiState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut TuiState {
        &mut self.state
    }

    #[must_use]
    pub fn should_quit(&self) -> bool {
        self.quit_requested || self.state.quit
    }

    pub fn refresh_sessions(&mut self) {
        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        run_blocking(move || {
            let event = match store.list() {
                Ok(sessions) => TurnEvent::SessionsLoaded(sessions),
                Err(e) => TurnEvent::Notice(format!("could not list sessions: {e}")),
            };
            let _ = tx.blocking_send(WorkerMsg::Event(event));
        });
    }

    pub fn handle_key(&mut self, key: Key) {
        let effects = self.state.apply_key(key);
        self.execute(effects);
    }

    pub fn handle_mouse(&mut self, kind: super::state::MouseKind) {
        let effects = self.state.apply_mouse(kind);
        self.execute(effects);
    }

    pub fn set_labels(&mut self, tool_names: Vec<String>, model: String, reasoning: String) {
        self.state.tool_names = tool_names;
        self.state.model = model;
        self.state.reasoning_effort = reasoning;
    }

    pub fn set_provider_labels(&mut self, slug: String, key_status: String) {
        self.state.provider_slug = slug;
        self.state.provider_key_status = key_status;
    }

    #[must_use]
    pub fn provider_override(&self) -> Option<&str> {
        self.provider_override.as_deref()
    }

    #[must_use]
    pub fn model_override(&self) -> Option<&str> {
        self.model_override.as_deref()
    }

    #[must_use]
    pub fn reasoning_override(&self) -> Option<&str> {
        self.reasoning_override.as_deref()
    }

    #[must_use]
    pub fn personality_override(&self) -> Option<&str> {
        self.personality_override.as_deref()
    }

    /// Await one worker message and drain any burst already queued.
    pub async fn recv_worker(&mut self) -> bool {
        let Some(first) = self.rx.recv().await else {
            return false;
        };
        self.handle_worker_msg(first);
        self.poll_worker();
        true
    }

    /// Drain pending worker messages without blocking.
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
                prompt_tokens,
                completion_tokens,
                cached_tokens,
            } => {
                self.history = history;
                self.turn_cancel = None;
                self.steer_queue = None;
                if prompt_tokens > 0 || completion_tokens > 0 || cached_tokens > 0 {
                    self.state.apply_event(TurnEvent::UsageUpdated {
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                    });
                }
                self.state
                    .apply_event(TurnEvent::SubagentsLoaded(self.subagents.list()));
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
            WorkerMsg::FilePreviewLoaded {
                path,
                content,
                git_status,
            } => {
                self.state.apply_event(TurnEvent::FilePreviewLoaded {
                    path,
                    content,
                    git_status,
                });
            }
            WorkerMsg::GitDiffLoaded {
                content,
                git_status,
            } => {
                self.state.apply_event(TurnEvent::FilePreviewLoaded {
                    path: "git diff".to_owned(),
                    content,
                    git_status,
                });
            }
            WorkerMsg::BlockingDone(outcome) => {
                if let Some(history) = outcome.compacted_history {
                    self.history = history;
                    let lines = messages_to_lines(&self.history);
                    self.state.load_transcript(self.current_session.id, lines);
                }
                if let Some(status) = outcome.modal_status {
                    self.state.modal_status = status;
                }
                if let Some(notice) = outcome.notice {
                    self.state.apply_event(TurnEvent::Notice(notice));
                }
                if let Some(activated) = outcome.activated {
                    self.provider_override = Some(activated.provider_id.clone());
                    self.model_override = Some(activated.model.clone());
                    self.current_session.provider = activated.provider_id.clone();
                    self.current_session.model = activated.model.clone();
                    self.state.provider_slug = activated.provider_id;
                    self.state.provider_key_status = activated.key_status;
                    self.state.model = activated.model;
                }
                if let Some(id) = outcome.deactivate
                    && self.state.provider_slug == id
                {
                    self.provider_override = None;
                    self.state.provider_key_status = "unset".to_owned();
                }
                if outcome.refresh_hub {
                    self.refresh_hub_data();
                }
            }
            WorkerMsg::SessionLoaded { id, result } => match result {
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
            },
            WorkerMsg::SessionForked { from, result } => match result {
                Ok((session, messages)) => {
                    let lines = messages_to_lines(&messages);
                    self.history = messages;
                    self.current_session = session.clone();
                    self.state.load_transcript(session.id, lines);
                    self.state.apply_event(TurnEvent::Notice(format!(
                        "forked session {from} -> {}",
                        session.id
                    )));
                    self.refresh_sessions();
                }
                Err(e) => {
                    self.state.apply_event(TurnEvent::Notice(format!(
                        "could not fork session {from}: {e}"
                    )));
                }
            },
            WorkerMsg::SessionDeleted { id, result } => match result {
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
            },
        }
    }

    fn execute(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::SubmitTurn(text) => self.spawn_turn(text),
                Effect::SteerTurn(text) => {
                    if let Some(q) = &self.steer_queue
                        && let Ok(mut guard) = q.lock()
                    {
                        guard.push_back(text);
                    } else {
                        self.state
                            .apply_event(TurnEvent::Notice("no active turn to steer".to_owned()));
                    }
                }
                Effect::CancelTurn => {
                    // CLI-6: cancel in place — `turn_cancel` stays
                    // `Some` until TurnDone so spawn_turn cannot
                    // start a second turn on taken history.
                    if let Some(token) = &self.turn_cancel {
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
                Effect::RestoreCheckpoint {
                    session_id,
                    checkpoint_id,
                } => self.restore_checkpoint(session_id, &checkpoint_id),
                Effect::DeleteSession(id) => self.delete_session(id),
                Effect::NewSession => {
                    self.current_session = (self.new_session)();
                    self.history.clear();
                    self.state.start_new_session();
                }
                Effect::RefreshHubData => self.refresh_hub_data(),
                Effect::FetchProviderModels(provider_id) => {
                    self.spawn_fetch_models(provider_id);
                }
                Effect::SaveProvider {
                    id,
                    api_key,
                    base_url,
                    default_model,
                    activate,
                } => self.save_provider(id, api_key, base_url, default_model, activate),
                Effect::RemoveProvider(id) => self.remove_provider(id),
                Effect::ActivateProviderModel { provider_id, model } => {
                    self.activate_provider_model(provider_id, model);
                }
                Effect::PluginInstallCatalog(name) => self.spawn_plugin_install(name),
                Effect::PluginToggle { name, enabled } => {
                    self.spawn_plugin_toggle(name, enabled);
                }
                Effect::PluginRemove(name) => self.spawn_plugin_remove(name),
                Effect::SkillInstallTemplate(name) => self.spawn_skill_install(name),
                Effect::SkillCreate { name, description } => {
                    self.spawn_skill_create(name, description);
                }
                Effect::SkillRemove(name) => self.spawn_skill_remove(name),
                Effect::MemoryAdd { kind, text } => self.spawn_memory_add(kind, text),
                Effect::SetTheme(slug) => {
                    self.state.theme_slug = slug.clone();
                    self.persist_theme(slug);
                }
                Effect::SaveCustomProvider {
                    id,
                    name,
                    wire,
                    base_url,
                    api_key,
                    default_model,
                } => self.save_custom_provider(id, name, wire, base_url, api_key, default_model),
                Effect::PluginCreate { name, description } => {
                    self.spawn_plugin_create(name, description);
                }
                Effect::McpAddServer {
                    name,
                    command_or_url,
                } => self.add_mcp_server(name, command_or_url),
                Effect::ScheduleAddJob {
                    label,
                    cron,
                    prompt,
                } => self.add_schedule_job(label, cron, prompt),
                Effect::LoadFilePreview(path) => self.load_file_preview(&path),
                Effect::LoadGitDiff => self.load_git_diff(),
                Effect::CompactSession => self.compact_session(),
                Effect::CopyLastReply => self.copy_last_reply(),
                Effect::RefreshSubagents => self.refresh_subagents(),
                Effect::StopSubagent(id) => self.stop_subagent(&id),
                Effect::ExportTranscript => self.export_transcript(),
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

    /// Spawn the providers.json save on a blocking thread; the
    /// outcome (incl. activation) is applied on the loop thread.
    fn save_provider(
        &mut self,
        id: String,
        api_key: String,
        base_url: String,
        default_model: String,
        activate: bool,
    ) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let tx = self.tx.clone();
        run_blocking(move || {
            let outcome =
                save_provider_blocking(&dir, id, api_key, base_url, default_model, activate);
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(outcome));
        });
    }

    /// Spawn the custom-provider save on a blocking thread.
    fn save_custom_provider(
        &mut self,
        id: String,
        name: String,
        wire: String,
        base_url: String,
        api_key: String,
        default_model: String,
    ) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let tx = self.tx.clone();
        run_blocking(move || {
            let outcome = save_custom_provider_blocking(
                &dir,
                id,
                name,
                &wire,
                base_url,
                api_key,
                default_model,
            );
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(outcome));
        });
    }

    /// Run `work(dir)` on a blocking thread and report its outcome.
    fn spawn_data_dir_work<F>(&self, work: F)
    where
        F: FnOnce(&Path) -> BlockingOutcome + Send + 'static,
    {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let tx = self.tx.clone();
        run_blocking(move || {
            let outcome = work(&dir);
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(outcome));
        });
    }

    fn spawn_plugin_install(&self, name: String) {
        self.spawn_data_dir_work(move |dir| {
            let status = match PluginStore::install_from_catalog(dir, &name) {
                Ok(_) => format!("installed plugin `{name}`"),
                Err(e) => format!("install failed: {e}"),
            };
            BlockingOutcome::modal(status)
        });
    }

    fn spawn_plugin_toggle(&self, name: String, enabled: bool) {
        self.spawn_data_dir_work(move |dir| {
            let status = match PluginStore::set_enabled(dir, &name, enabled) {
                Ok(_) => format!(
                    "plugin `{name}` {}",
                    if enabled { "enabled" } else { "disabled" }
                ),
                Err(e) => format!("toggle failed: {e}"),
            };
            BlockingOutcome::modal(status)
        });
    }

    fn spawn_plugin_remove(&self, name: String) {
        self.spawn_data_dir_work(move |dir| {
            let status = match PluginStore::remove(dir, &name) {
                Ok(true) => format!("removed plugin `{name}`"),
                Ok(false) => "built-in plugin cannot be removed (toggle off instead)".to_owned(),
                Err(e) => format!("remove failed: {e}"),
            };
            BlockingOutcome::modal(status)
        });
    }

    fn spawn_plugin_create(&self, name: String, description: String) {
        self.spawn_data_dir_work(move |dir| {
            let status = match PluginStore::create_custom(dir, &name, &description) {
                Ok(m) => format!("created plugin `{}`", m.name),
                Err(e) => format!("plugin error: {e}"),
            };
            BlockingOutcome::modal(status)
        });
    }

    fn spawn_skill_install(&self, name: String) {
        let Some(tpl) = SkillRegistry::curated_catalog()
            .iter()
            .find(|s| s.name == name)
            .map(|t| {
                (
                    t.name.to_owned(),
                    t.description.to_owned(),
                    t.when_to_use
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect::<Vec<_>>(),
                    t.instructions.to_owned(),
                )
            })
        else {
            return;
        };
        self.spawn_data_dir_work(move |dir| {
            let sdir = dir.join("skills");
            let _ = std::fs::create_dir_all(&sdir);
            let mut reg = SkillRegistry::load_dir(&sdir).unwrap_or_default();
            let status = match reg.create_template(&sdir, &tpl.0, &tpl.1, tpl.2, &tpl.3) {
                Ok(_) => format!("installed skill `{name}` as candidate"),
                Err(e) => format!("skill install failed: {e}"),
            };
            BlockingOutcome::modal(status)
        });
    }

    fn spawn_skill_create(&self, name: String, description: String) {
        self.spawn_data_dir_work(move |dir| {
            let sdir = dir.join("skills");
            let _ = std::fs::create_dir_all(&sdir);
            let mut reg = SkillRegistry::load_dir(&sdir).unwrap_or_default();
            let body = format!("# {name}\n\n{description}\n");
            let _ = reg.create_template(&sdir, &name, &description, Vec::new(), &body);
            BlockingOutcome {
                refresh_hub: true,
                ..BlockingOutcome::default()
            }
        });
    }

    fn spawn_skill_remove(&self, name: String) {
        self.spawn_data_dir_work(move |dir| {
            let sdir = dir.join("skills");
            let mut reg = SkillRegistry::load_dir(&sdir).unwrap_or_default();
            let status = match reg.remove_from_disk(&sdir, &name) {
                Ok(_) => format!("removed skill `{name}`"),
                Err(e) => format!("remove failed: {e}"),
            };
            BlockingOutcome::modal(status)
        });
    }

    fn spawn_memory_add(&self, kind: String, text: String) {
        self.spawn_data_dir_work(move |dir| {
            let Ok(mem) = MemoryStore::open(dir.join("primecortex.memory.db")) else {
                return BlockingOutcome::default();
            };
            let k = match kind.as_str() {
                "preference" => MemoryKind::Preference,
                "lesson" => MemoryKind::Lesson,
                "procedure" => MemoryKind::Procedure,
                _ => MemoryKind::Fact,
            };
            let entry = MemoryEntry::new(k, text);
            let status = match mem.upsert(&entry) {
                Ok(_) => "memory saved".to_owned(),
                Err(e) => format!("memory error: {e}"),
            };
            BlockingOutcome::modal(status)
        });
    }

    /// Persist the theme slug on a blocking thread (fire-and-forget:
    /// the in-memory slug already changed on the loop thread).
    fn persist_theme(&self, slug: String) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        run_blocking(move || {
            if let Ok(mut cfg) = ProvidersConfig::load(&dir) {
                cfg.theme = Some(slug);
                let _ = cfg.save(&dir);
            }
        });
    }

    fn add_mcp_server(&mut self, name: String, command_or_url: String) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let tx = self.tx.clone();
        run_blocking(move || {
            let status = add_mcp_server_blocking(&dir, &name, &command_or_url);
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(BlockingOutcome::modal(status)));
        });
    }

    fn add_schedule_job(&mut self, label: String, cron: String, prompt: String) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let tx = self.tx.clone();
        run_blocking(move || {
            let status = add_schedule_job_blocking(&dir, &label, &cron, &prompt);
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(BlockingOutcome::modal(status)));
        });
    }

    fn load_file_preview(&mut self, rel: &str) {
        let root = PathBuf::from(&self.cwd);
        let rel = rel.to_owned();
        let tx = self.tx.clone();
        run_blocking(move || {
            let (path, content, git_status) = preview::read_file_preview(&root, &rel);
            let _ = tx.blocking_send(WorkerMsg::FilePreviewLoaded {
                path,
                content,
                git_status,
            });
        });
    }

    fn export_transcript(&mut self) {
        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        let fname = format!("primecortex-transcript-{ts}.md");
        let path = std::path::Path::new(&self.cwd).join(&fname);
        let mut md = format!(
            "# PrimeCortex Transcript\n\nModel: `{}` ({})\n\n",
            self.state.model, self.state.provider_slug
        );
        for line in &self.state.lines {
            match line {
                super::state::TranscriptLine::User(t) => {
                    md.push_str("## User\n\n");
                    md.push_str(t);
                    md.push_str("\n\n");
                }
                super::state::TranscriptLine::Assistant(t) => {
                    md.push_str("## Assistant\n\n");
                    md.push_str(t);
                    md.push_str("\n\n");
                }
                super::state::TranscriptLine::Tool { name, status, args } => {
                    md.push_str(&format!("- Tool `{name}` [{status}]: `{args}`\n"));
                }
                super::state::TranscriptLine::Thinking(t) => {
                    md.push_str(&format!("> thinking: {t}\n\n"));
                }
                super::state::TranscriptLine::System(t) => {
                    md.push_str(&format!("_{t}_\n\n"));
                }
            }
        }
        // The transcript markdown is built from in-memory state on
        // the loop thread (cheap); only the write goes blocking.
        let tx = self.tx.clone();
        run_blocking(move || {
            let outcome = match std::fs::write(&path, md) {
                Ok(()) => {
                    BlockingOutcome::notice(format!("exported transcript to {}", path.display()))
                }
                Err(e) => BlockingOutcome::notice(format!("export failed: {e}")),
            };
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(outcome));
        });
    }

    fn remove_provider(&mut self, id: String) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let tx = self.tx.clone();
        run_blocking(move || {
            let outcome = match ProvidersConfig::load(&dir) {
                Ok(mut cfg) => {
                    cfg.remove_provider(&id);
                    let _ = cfg.save(&dir);
                    BlockingOutcome {
                        modal_status: Some(format!("removed saved key for `{id}`")),
                        deactivate: Some(id),
                        refresh_hub: true,
                        ..BlockingOutcome::default()
                    }
                }
                Err(_) => BlockingOutcome::default(),
            };
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(outcome));
        });
    }

    fn activate_provider_model(&mut self, provider_id: String, model: String) {
        self.provider_override = Some(provider_id.clone());
        self.model_override = Some(model.clone());
        self.current_session.provider = provider_id.clone();
        self.current_session.model = model.clone();
        self.state.provider_slug = provider_id.clone();
        self.state.model = model.clone();
        if let Some(dir) = &self.data_dir
            && let Ok(mut cfg) = ProvidersConfig::load(dir)
        {
            cfg.active_provider = Some(provider_id.clone());
            cfg.active_model = Some(model);
            if let Some(spec) = find_provider(&provider_id) {
                self.state.provider_key_status = cfg.status_label(spec).to_owned();
            } else if cfg.custom_providers.contains_key(&provider_id) {
                self.state.provider_key_status = "custom".to_owned();
            }
            // Persist off the loop thread; UI state above is already
            // applied, so this is fire-and-forget.
            let dir = dir.clone();
            run_blocking(move || {
                let _ = cfg.save(&dir);
            });
        }
    }

    fn spawn_fetch_models(&self, provider_id: String) {
        let cfg = self
            .data_dir
            .as_deref()
            .and_then(|d| ProvidersConfig::load(d).ok())
            .unwrap_or_default();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match cfg.fetch_models_for(&provider_id).await {
                Ok(models) => TurnEvent::LiveModelsFetched {
                    provider_id,
                    models,
                    error: None,
                },
                Err(e) => TurnEvent::LiveModelsFetched {
                    provider_id,
                    models: Vec::new(),
                    error: Some(e.to_string()),
                },
            };
            let _ = tx.send(WorkerMsg::Event(msg)).await;
        });
    }

    pub fn refresh_hub_data(&mut self) {
        let Some(dir) = self.data_dir.clone() else {
            return;
        };
        let slug = self.state.provider_slug.clone();
        let cwd = PathBuf::from(&self.cwd);
        let tx = self.tx.clone();
        run_blocking(move || {
            let (event, files) = compute_hub_data(&dir, &slug, &cwd);
            let _ = tx.blocking_send(WorkerMsg::Event(event));
            let _ = tx.blocking_send(WorkerMsg::Event(TurnEvent::WorkspaceFilesLoaded(files)));
        });
    }
}

/// Compute all hub listings + workspace files (blocking-thread work
/// behind [`TuiRuntime::refresh_hub_data`]).
fn compute_hub_data(dir: &Path, active_slug: &str, cwd: &Path) -> (TurnEvent, Vec<String>) {
    let cfg = ProvidersConfig::load(dir).unwrap_or_default();
    let mut providers: Vec<TuiProviderItem> = cfg
        .custom_providers
        .values()
        .map(|c| TuiProviderItem {
            id: c.id.clone(),
            name: c.name.clone(),
            category: "Custom".to_owned(),
            wire: c.wire.as_str().to_owned(),
            status: if c.api_key.is_empty() {
                "local".to_owned()
            } else {
                "saved".to_owned()
            },
            masked_key: mask_key(&c.api_key),
            base_url: c.base_url.clone(),
            default_model: c.default_model.clone(),
            note: "User custom endpoint".to_owned(),
            active: active_slug == c.id || cfg.active_provider.as_deref() == Some(c.id.as_str()),
            key_optional: true,
        })
        .collect();
    providers.extend(PROVIDER_CATALOG.iter().map(|spec| {
        let status = cfg.status_label(spec).to_owned();
        let key = cfg.effective_key(spec).unwrap_or_default();
        TuiProviderItem {
            id: spec.id.to_owned(),
            name: spec.name.to_owned(),
            category: spec.category.label().to_owned(),
            wire: spec.wire.as_str().to_owned(),
            status,
            masked_key: mask_key(&key),
            base_url: cfg.effective_base_url(spec),
            default_model: cfg.effective_model(spec),
            note: spec.note.to_owned(),
            active: active_slug == spec.id || cfg.active_provider.as_deref() == Some(spec.id),
            key_optional: spec.key_optional,
        }
    }));

    // Plugins: installed/bundled merged with curated catalog
    let installed_plugins = PluginStore::list(dir).unwrap_or_default();
    let bundled_names: BTreeSet<String> =
        PluginStore::bundled().into_iter().map(|p| p.name).collect();
    let mut seen_plugins = BTreeSet::new();
    let mut plugins: Vec<TuiPluginItem> = installed_plugins
        .into_iter()
        .map(|p| {
            seen_plugins.insert(p.name.clone());
            let bundled = bundled_names.contains(&p.name);
            let disk_installed = dir
                .join("plugins")
                .join(&p.name)
                .join("plugin.toml")
                .is_file();
            TuiPluginItem {
                name: p.name,
                version: p.version,
                description: p.description,
                installed: disk_installed,
                enabled: p.enabled,
                bundled,
            }
        })
        .collect();
    for cat in PluginStore::catalog() {
        if !seen_plugins.contains(&cat.name) {
            plugins.push(TuiPluginItem {
                name: cat.name,
                version: cat.version,
                description: cat.description,
                installed: false,
                enabled: false,
                bundled: false,
            });
        }
    }

    // Skills: installed on disk + curated templates
    let sdir = dir.join("skills");
    let reg = if sdir.is_dir() {
        SkillRegistry::load_dir(&sdir).unwrap_or_default()
    } else {
        SkillRegistry::new()
    };
    let mut seen_skills = BTreeSet::new();
    let mut skills: Vec<TuiSkillItem> = Vec::new();
    for name in reg.names() {
        if let Some(doc) = reg.get(&name) {
            seen_skills.insert(doc.name.clone());
            skills.push(TuiSkillItem {
                name: doc.name.clone(),
                description: doc.description.clone(),
                status: format!("{:?}", doc.status).to_ascii_lowercase(),
                installed: true,
            });
        }
    }
    for tpl in SkillRegistry::curated_catalog() {
        if !seen_skills.contains(tpl.name) {
            skills.push(TuiSkillItem {
                name: tpl.name.to_owned(),
                description: tpl.description.to_owned(),
                status: "template".to_owned(),
                installed: false,
            });
        }
    }

    // Memory: newest 60 entries
    let mut memories: Vec<TuiMemoryItem> = Vec::new();
    let mdb = dir.join("primecortex.memory.db");
    if mdb.is_file()
        && let Ok(mem) = MemoryStore::open(&mdb)
        && let Ok(rows) = mem.recent_entries(60)
    {
        for r in rows {
            memories.push(TuiMemoryItem {
                id: r.id.to_string(),
                kind: format!("{:?}", r.kind).to_ascii_lowercase(),
                content: r.text,
            });
        }
    }

    // MCP servers
    let mut mcp_servers: Vec<TuiMcpItem> = Vec::new();
    let mcp_path = dir.join("mcp.toml");
    if mcp_path.is_file()
        && let Ok(text) = std::fs::read_to_string(&mcp_path)
        && let Ok(mcfg) = McpConfig::from_toml(&text)
    {
        for (name, srv) in mcfg.servers {
            let transport = if srv.command.trim().is_empty() {
                "http".to_owned()
            } else {
                srv.command
            };
            mcp_servers.push(TuiMcpItem {
                name,
                transport,
                exposure: format!("{:?}", srv.exposure).to_ascii_lowercase(),
            });
        }
    }

    // Cron schedules (CLI-4: read through the same CortexDB-backed
    // store the ticker fires from — never the legacy JSON shape).
    let mut schedules: Vec<TuiScheduleItem> = Vec::new();
    if (dir.join("schedule.cdb").exists() || dir.join("schedule.json").exists())
        && let Ok(store) = crate::FileJobStore::load(&dir.join("schedule.json"))
        && let Ok(jobs) = store.list()
    {
        for job in jobs {
            let status = if job.is_paused() {
                "paused".to_owned()
            } else {
                "scheduled".to_owned()
            };
            schedules.push(TuiScheduleItem {
                label: job.label,
                cron: job.expression,
                timezone: job.zone,
                status,
            });
        }
    }

    let files = preview::collect_workspace_files(cwd, 400);
    (
        TurnEvent::HubDataLoaded {
            providers,
            plugins,
            skills,
            memories,
            mcp_servers,
            schedules,
        },
        files,
    )
}

impl TuiRuntime {
    fn load_session(&mut self, id: SessionId) {
        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        run_blocking(move || {
            let result = store.load(id).map_err(|e| e.to_string());
            let _ = tx.blocking_send(WorkerMsg::SessionLoaded { id, result });
        });
    }

    fn fork_session(&mut self, id: SessionId) {
        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        run_blocking(move || {
            let result = store.fork(id, None).map_err(|e| e.to_string());
            let _ = tx.blocking_send(WorkerMsg::SessionForked { from: id, result });
        });
    }

    fn delete_session(&mut self, id: SessionId) {
        let store = Arc::clone(&self.store);
        let tx = self.tx.clone();
        run_blocking(move || {
            let result = store.delete(id).map_err(|e| e.to_string());
            let _ = tx.blocking_send(WorkerMsg::SessionDeleted { id, result });
        });
    }

    /// `/undo` confirmed: restore the staged checkpoint's files.
    /// The manifest carries no message index, so the conversation
    /// itself is NOT rolled back — files only, stated in the notice
    /// (same restore the `rollback` command runs).
    fn restore_checkpoint(&mut self, session_id: SessionId, checkpoint_id: &str) {
        // CLI-20: file restore runs off the event loop; the notice
        // lands via BlockingDone like every other blocking outcome.
        let cwd = PathBuf::from(&self.cwd);
        let session_text = session_id.to_string();
        let checkpoint_id = checkpoint_id.to_owned();
        let tx = self.tx.clone();
        run_blocking(move || {
            let store = primecortex_core::CheckpointStore::new(&cwd);
            let notice = match store.restore(&session_text, &checkpoint_id) {
                Ok(manifest) => format!(
                    "restored checkpoint {} ({} entries; files only — conversation unchanged)",
                    manifest.id,
                    manifest.entries.len()
                ),
                Err(e) => format!("could not restore checkpoint {checkpoint_id}: {e}"),
            };
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(BlockingOutcome::notice(notice)));
        });
    }

    fn load_git_diff(&mut self) {
        let root = PathBuf::from(&self.cwd);
        let tx = self.tx.clone();
        run_blocking(move || {
            let (content, git_status) = preview::read_git_diff(&root);
            let _ = tx.blocking_send(WorkerMsg::GitDiffLoaded {
                content,
                git_status,
            });
        });
    }

    fn compact_session(&mut self) {
        let before_msgs = self.history.len();
        if before_msgs <= 6 {
            self.state.apply_event(TurnEvent::Notice(format!(
                "Session already compact ({before_msgs} messages)."
            )));
            return;
        }
        // CLI-20: token estimates + compaction + save run off the
        // event loop; the compacted history is adopted when the
        // BlockingDone outcome lands.
        let history = self.history.clone();
        let store = Arc::clone(&self.store);
        let session = self.current_session.clone();
        let tx = self.tx.clone();
        run_blocking(move || {
            let before_tokens: usize = history
                .iter()
                .map(primecortex_core::estimate_message_tokens)
                .sum();
            let compacted = primecortex_core::compact(history, 8);
            let after_msgs = compacted.len();
            let after_tokens: usize = compacted
                .iter()
                .map(primecortex_core::estimate_message_tokens)
                .sum();
            // E19: persist the blob-stripped form; the adopted
            // in-memory history below keeps the live blobs for the
            // next turn's vision promotion (the sink strips again
            // on the next save).
            let to_persist = crate::strip_transient_vision_blobs(&compacted);
            let _ = store.save(&session, &to_persist);
            let saved = before_tokens.saturating_sub(after_tokens);
            let _ = tx.blocking_send(WorkerMsg::BlockingDone(BlockingOutcome {
                notice: Some(format!(
                    "Compacted {before_msgs} -> {after_msgs} messages (saved ~{saved} tokens)."
                )),
                compacted_history: Some(compacted),
                ..BlockingOutcome::default()
            }));
        });
    }

    fn copy_last_reply(&mut self) {
        let last = self.state.lines.iter().rev().find_map(|l| match l {
            super::state::TranscriptLine::Assistant(t) if !t.trim().is_empty() => Some(t.as_str()),
            _ => None,
        });
        let Some(text) = last else {
            self.state.apply_event(TurnEvent::Notice(
                "No assistant reply to copy yet.".to_owned(),
            ));
            return;
        };
        // Emit OSC-52 clipboard sequence (works locally and over SSH in modern terminals).
        let encoded = encode_base64(text.as_bytes());
        use std::io::Write;
        let _ = write!(std::io::stdout(), "\x1b]52;c;{encoded}\x07");
        let _ = std::io::stdout().flush();
        self.state.apply_event(TurnEvent::Notice(format!(
            "Copied last reply ({} chars) to clipboard via OSC-52.",
            text.chars().count()
        )));
    }

    fn refresh_subagents(&mut self) {
        let items = self.subagents.list();
        self.state
            .apply_event(TurnEvent::SubagentsLoaded(items.clone()));
        if items.is_empty() {
            self.state.apply_event(TurnEvent::Notice(
                "No subagents spawned in this session yet (agent has `subagent.delegate` + `subagent.manage` up to depth 3)."
                    .to_owned(),
            ));
            return;
        }
        let mut lines = vec![format!(
            "Recursive Subagent Tree ({} total, {} running):",
            items.len(),
            self.subagents.active_count()
        )];
        for s in &items {
            let indent = "  ".repeat(usize::from(s.depth.saturating_sub(1)));
            let branch = if s.depth > 1 { "└─ " } else { "├─ " };
            let ro = if s.read_only { " [ro]" } else { "" };
            lines.push(format!(
                "{indent}{branch}{} (d{}/{}) {:?}{} · {} steps · {}ms — {}",
                s.id,
                s.depth,
                s.max_depth,
                s.status,
                ro,
                s.steps,
                s.elapsed_ms,
                s.goal.chars().take(60).collect::<String>()
            ));
        }
        self.state.apply_event(TurnEvent::Notice(lines.join("\n")));
    }

    fn stop_subagent(&mut self, id: &str) {
        match self.subagents.stop(id) {
            Ok(snap) => {
                self.state
                    .apply_event(TurnEvent::SubagentsLoaded(self.subagents.list()));
                self.state.apply_event(TurnEvent::Notice(format!(
                    "Stopped subagent `{}` (and nested children): {:?}.",
                    snap.id, snap.status
                )));
            }
            Err(e) => {
                self.state
                    .apply_event(TurnEvent::Notice(format!("Stop subagent failed: {e}")));
            }
        }
    }

    fn spawn_turn(&mut self, text: String) {
        // CLI-6: a previous turn (running or still stopping after
        // cancel) owns the history — never start a second turn on
        // the empty taken history.
        if self.turn_cancel.is_some() {
            self.state.apply_event(TurnEvent::Notice(
                "previous turn is still stopping — wait for it to finish".to_owned(),
            ));
            return;
        }
        let session = self.current_session.clone();
        let steer_queue = Arc::new(Mutex::new(VecDeque::new()));
        self.steer_queue = Some(Arc::clone(&steer_queue));
        let agent = (self.agent_factory)(session.clone(), self.tx.clone())
            .with_steer_queue(steer_queue)
            .with_subagent_manager(
                Arc::clone(&self.subagents),
                primecortex_core::DEFAULT_SUBAGENT_MAX_DEPTH,
            );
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
            let (ok, summary, prompt_tokens, completion_tokens, cached_tokens) = match agent
                .run_turn_cancellable(&mut history, text, &ctx, token)
                .await
            {
                Ok(outcome) => {
                    let cached = outcome.usage.cache_read_input_tokens;
                    let summary = if outcome.cancelled {
                        "[cancelled — partial text kept]".to_owned()
                    } else if cached > 0 {
                        format!(
                            "[done: steps={} tools={} prompt={} cached={} completion={}]",
                            outcome.steps,
                            outcome.tools_run.len(),
                            outcome.usage.prompt_tokens,
                            cached,
                            outcome.usage.completion_tokens
                        )
                    } else {
                        format!(
                            "[done: steps={} tools={} prompt={} completion={}]",
                            outcome.steps,
                            outcome.tools_run.len(),
                            outcome.usage.prompt_tokens,
                            outcome.usage.completion_tokens
                        )
                    };
                    (
                        true,
                        summary,
                        outcome.usage.prompt_tokens,
                        outcome.usage.completion_tokens,
                        cached,
                    )
                }
                Err(e) => (false, e.to_string(), 0, 0, 0),
            };
            let _ = tx
                .send(WorkerMsg::TurnDone {
                    history,
                    ok,
                    summary,
                    session_id,
                    prompt_tokens,
                    completion_tokens,
                    cached_tokens,
                })
                .await;
        });
    }
}

/// Blocking providers.json save (runs via `spawn_blocking`).
fn save_provider_blocking(
    dir: &Path,
    id: String,
    api_key: String,
    base_url: String,
    default_model: String,
    activate: bool,
) -> BlockingOutcome {
    let mut cfg = ProvidersConfig::load(dir).unwrap_or_default();
    let base_opt = (!base_url.trim().is_empty()).then_some(base_url);
    let model_opt = (!default_model.trim().is_empty()).then_some(default_model);
    match cfg.connect_provider(&id, api_key, base_opt, model_opt, activate) {
        Ok(spec) => {
            let activated = if activate {
                Some(ActivatedProvider {
                    provider_id: spec.id.to_owned(),
                    model: cfg.effective_model(spec),
                    key_status: cfg.status_label(spec).to_owned(),
                })
            } else {
                None
            };
            match cfg.save(dir) {
                Ok(_) => BlockingOutcome {
                    activated,
                    refresh_hub: true,
                    ..BlockingOutcome::default()
                },
                Err(e) => BlockingOutcome::notice(format!("save providers.json failed: {e}")),
            }
        }
        Err(e) => BlockingOutcome::notice(format!("provider error: {e}")),
    }
}

/// Blocking custom-provider save (runs via `spawn_blocking`).
fn save_custom_provider_blocking(
    dir: &Path,
    id: String,
    name: String,
    wire: &str,
    base_url: String,
    api_key: String,
    default_model: String,
) -> BlockingOutcome {
    let wire_kind = match wire {
        "responses" => WireKind::Responses,
        "messages" => WireKind::Messages,
        "gemini" => WireKind::Gemini,
        "vertex" => WireKind::Vertex,
        "azure_foundry" | "foundry" | "azure" => WireKind::AzureFoundry,
        _ => WireKind::ChatCompletions,
    };
    let mut cfg = ProvidersConfig::load(dir).unwrap_or_default();
    let spec = CustomProviderSpec {
        id: id.clone(),
        name,
        wire: wire_kind,
        base_url,
        api_key: api_key.clone(),
        default_model: default_model.clone(),
        enabled: true,
        allowed_models: None,
        only_discovered: false,
    };
    match cfg.save_custom_provider(spec, true) {
        Ok(()) => match cfg.save(dir) {
            Ok(_) => BlockingOutcome {
                modal_status: Some("custom provider saved & activated".to_owned()),
                activated: Some(ActivatedProvider {
                    provider_id: id,
                    model: default_model,
                    key_status: if api_key.is_empty() {
                        "custom".to_owned()
                    } else {
                        "saved".to_owned()
                    },
                }),
                refresh_hub: true,
                ..BlockingOutcome::default()
            },
            Err(e) => BlockingOutcome::notice(format!("save providers.json failed: {e}")),
        },
        Err(e) => BlockingOutcome::notice(format!("custom provider error: {e}")),
    }
}

/// Slugify a user-supplied MCP server name to the bare-key charset
/// `[A-Za-z0-9_-]` (CLI-21): anything else becomes `-`, edges are
/// trimmed, and an all-punctuation name is rejected — a name can
/// never break out of its `[servers.<slug>]` table header.
fn mcp_server_slug(name: &str) -> Option<String> {
    let mapped: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = mapped.trim_matches('-').to_owned();
    if slug.is_empty() { None } else { Some(slug) }
}

/// Split a command line respecting single/double quotes and
/// backslash escapes (CLI-21) — quoted arguments stay intact.
fn split_shell_words(input: &str) -> Result<Vec<String>, String> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == '\\' && q == '"' {
                    match chars.next() {
                        Some(next) => current.push(next),
                        None => current.push(c),
                    }
                } else if c == q {
                    quote = None;
                } else {
                    current.push(c);
                }
            }
            None if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c == '\\' => match chars.next() {
                Some(next) => {
                    current.push(next);
                    started = true;
                }
                None => return Err("trailing backslash in command".to_owned()),
            },
            None => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quote in command".to_owned());
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

/// Persist a TUI-added MCP server (runs via `spawn_blocking`);
/// returns the modal status text. CLI-21: the name is slugified to
/// a bare TOML key, duplicates and unparseable existing files are
/// refused, the command line is tokenized respecting quotes, and
/// the entry is written through `load/save_mcp_config` in the
/// CURRENT schema (a `name`-carrying server table) — never a
/// hand-interpolated `[servers.<raw-name>]` append.
fn add_mcp_server_blocking(dir: &Path, name: &str, command_or_url: &str) -> String {
    use primecortex_tools::mcp_bridge::config::{
        Exposure, McpServerConfig, McpTransport, ProtocolMode,
    };
    let Some(slug) = mcp_server_slug(name) else {
        return "mcp error: server name must contain letters, digits, '-' or '_'".to_owned();
    };
    let mut cfg = match crate::integrations::load_mcp_config(dir) {
        Ok(cfg) => cfg,
        Err(e) => {
            return format!(
                "mcp error: existing mcp.toml does not parse ({e}); refusing to append"
            );
        }
    };
    if cfg.servers.contains_key(&slug) {
        return format!("mcp error: server `{slug}` already exists in mcp.toml");
    }
    let (command, transport, args) =
        if command_or_url.starts_with("http://") || command_or_url.starts_with("https://") {
            (
                String::new(),
                McpTransport::Http {
                    url: command_or_url.to_owned(),
                    auth_header: None,
                    headers: std::collections::HashMap::new(),
                },
                Vec::new(),
            )
        } else {
            let words = match split_shell_words(command_or_url) {
                Ok(words) => words,
                Err(e) => return format!("mcp error: {e}"),
            };
            let Some((cmd, rest)) = words.split_first() else {
                return "mcp error: empty command".to_owned();
            };
            (cmd.clone(), McpTransport::Stdio, rest.to_vec())
        };
    cfg.servers.insert(
        slug.clone(),
        McpServerConfig {
            name: slug.clone(),
            command,
            transport,
            args,
            env: std::collections::HashMap::new(),
            exposure: Exposure::Direct,
            trusted: false,
            mode: ProtocolMode::Auto,
            tools: std::collections::HashMap::new(),
            output_token_limit: None,
        },
    );
    match crate::integrations::save_mcp_config(dir, &cfg) {
        Ok(_) => format!("added MCP `{slug}` to mcp.toml"),
        Err(e) => format!("mcp save error: {e}"),
    }
}

/// Blocking cron-job create (runs via `spawn_blocking`): writes
/// through the CortexDB-backed `FileJobStore` with the CURRENT
/// schema (`expression`/`zone`) — never a legacy-shaped
/// `schedule.json` document the migration cannot parse (CLI-4).
fn add_schedule_job_blocking(dir: &Path, label: &str, cron: &str, prompt: &str) -> String {
    use primecortex_orchestrate::schedule::registry::{Job, JobPayload, JobState};
    let label = label.trim();
    if label.is_empty() {
        return "schedule error: label must not be empty".to_owned();
    }
    if prompt.trim().is_empty() {
        return "schedule error: prompt must not be empty".to_owned();
    }
    let tz = match primecortex_orchestrate::schedule::cron::parse_zone("UTC") {
        Ok(tz) => tz,
        Err(e) => return format!("schedule error: bad zone: {e}"),
    };
    let schedule = match primecortex_orchestrate::CronSchedule::parse(cron) {
        Ok(schedule) => schedule,
        Err(e) => return format!("schedule error: bad cron {cron:?}: {e}"),
    };
    let slug: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    let slug = if slug.is_empty() { "job" } else { &slug };
    let job = Job {
        id: format!("{slug}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
        label: label.to_owned(),
        expression: schedule.expression().to_owned(),
        zone: tz.name().to_owned(),
        schedule,
        tz,
        payload: JobPayload {
            prompt: prompt.to_owned(),
            cwd: None,
            context_from: None,
        },
        state: JobState::Active,
        created_at: chrono::Utc::now(),
    };
    let store = match crate::FileJobStore::load(&dir.join("schedule.json")) {
        Ok(store) => store,
        Err(e) => return format!("schedule store error: {e}"),
    };
    match store.insert(job) {
        Ok(()) => format!("added cron job `{label}`"),
        Err(e) => format!("schedule error: {e}"),
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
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

    /// Code Mode gate on the TUI surface (W2 item 2): `tui_agent`
    /// attaches the gate after installing the channel approver, so
    /// an inner mutating `fs.write` runs when the (test) user
    /// approves both the outer codemode call and the inner write.
    #[tokio::test]
    async fn tui_agent_inner_write_runs_through_the_gate() {
        use primecortex_provider::fake::ScriptedToolProvider;
        use primecortex_tools::ToolContext;

        let dir = std::env::temp_dir().join(format!(
            "pc-tui-gate-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.canonicalize().expect("canonical");
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let provider: Arc<dyn primecortex_provider::Provider> =
            Arc::new(ScriptedToolProvider::one_call(
                "codemode.execute",
                serde_json::json!({
                    "code": r#"invoke("fs.write", #{ path: "inner.txt", content: "via-gate" })"#
                }),
            ));
        let (tx, mut rx) = mpsc::channel(64);
        let drain = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let WorkerMsg::ApprovalAsk { responder, .. } = msg {
                    let _ = responder.send(true);
                }
            }
        });
        let session = Session::new_draft("fake", "fake-model", cwd.to_string_lossy().as_ref());
        let agent = tui_agent(
            Agent::new(
                provider,
                Arc::new(builtin_registry()),
                AgentConfig::default(),
            ),
            store,
            session.clone(),
            tx,
        );
        let ctx = ToolContext {
            cwd: cwd.to_string_lossy().into_owned(),
            session_id: session.id.to_string(),
        };
        let mut history: Vec<Message> = Vec::new();
        let out = agent
            .run_turn(&mut history, "write via codemode", &ctx)
            .await
            .expect("tui turn");
        drain.abort();
        assert!(out.finished_cleanly, "{out:?}");
        assert_eq!(
            std::fs::read_to_string(cwd.join("inner.txt")).expect("inner write ran via gate"),
            "via-gate"
        );
        let _ = std::fs::remove_dir_all(&dir);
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
        let active = rt.state().active_session.expect("active session");
        // The post-turn session-list refresh runs on a blocking
        // thread; poll until it lands (bounded, like the turn wait).
        for _ in 0..100 {
            rt.poll_worker();
            if rt.state().sessions.len() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(rt.state().sessions.len(), 1);
        let (_loaded, messages) = store.load(active).expect("load persisted");
        assert!(!messages.is_empty());
    }

    #[tokio::test]
    async fn runtime_approval_park_answers_via_state() {
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let store2 = Arc::clone(&store);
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
        for c in "/model gpt-x".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        assert_eq!(rt.model_override(), Some("gpt-x"));
        assert_eq!(rt.state().model, "gpt-x");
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
        // Delete runs on a blocking thread; poll until applied.
        for _ in 0..100 {
            rt.poll_worker();
            if store.load(active).is_err() && rt.state().active_session.is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(store.load(active).is_err(), "session must be deleted");
        assert!(
            rt.state().active_session.is_none(),
            "fresh draft after delete"
        );
    }

    #[test]
    fn runtime_mouse_click_loads_and_wheel_scrolls() {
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

    #[test]
    fn runtime_hub_saves_provider_and_installs_plugin_and_skill() {
        let dir = std::env::temp_dir().join(format!("pc-tui-hub-{}", uuid::Uuid::new_v4()));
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
        rt.set_data_dir(dir.clone());
        // Hub refresh runs on a blocking thread; in this headless
        // (no-runtime) test it executes inline and lands in the
        // worker channel for poll_worker to apply.
        rt.poll_worker();
        assert!(rt.state().providers.len() >= 25);
        assert!(!rt.state().plugins.is_empty());
        assert!(!rt.state().skills.is_empty());

        rt.execute(vec![Effect::SaveProvider {
            id: "groq".to_owned(),
            api_key: "gsk-test-123456".to_owned(),
            base_url: String::new(),
            default_model: "llama-3.3-70b-versatile".to_owned(),
            activate: true,
        }]);
        rt.poll_worker();
        assert_eq!(rt.state().provider_slug, "groq");
        assert_eq!(rt.state().model, "llama-3.3-70b-versatile");

        rt.execute(vec![Effect::PluginInstallCatalog("git-flow".to_owned())]);
        assert!(dir.join("plugins/git-flow/plugin.toml").is_file());

        rt.execute(vec![Effect::SkillInstallTemplate("code-review".to_owned())]);
        assert!(dir.join("skills/code-review/SKILL.md").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_file_preview_is_confined_and_applied_via_worker() {
        // Workspace root with one inside file; the secret lives in a
        // sibling temp dir (reachable only via `../` or absolute).
        let root = std::env::temp_dir().join(format!("pc-tui-rt-root-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("mkdir root");
        std::fs::write(root.join("inside.txt"), "inside preview text").expect("write inside");
        let outside =
            std::env::temp_dir().join(format!("pc-tui-rt-outside-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&outside, "outside secret text").expect("write outside");

        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let store2 = Arc::clone(&store);
        let new_session: NewSessionFactory =
            Arc::new(|| Session::new_draft("fake", "fake-model", "/tmp"));
        let mut rt = TuiRuntime::new(
            Arc::clone(&store),
            root.to_string_lossy().into_owned(),
            fake_factory(store2),
            new_session,
            None,
            Vec::new(),
        );

        // Inside file loads through the worker channel.
        rt.execute(vec![Effect::LoadFilePreview("inside.txt".to_owned())]);
        rt.poll_worker();
        assert_eq!(rt.state().file_preview_path, "inside.txt");
        assert_eq!(rt.state().file_preview_content, "inside preview text");

        // `../` escape is refused by confinement (C14), content is
        // the refusal text — never the outside secret.
        let rel = format!(
            "../{}",
            outside.file_name().expect("name").to_string_lossy()
        );
        rt.execute(vec![Effect::LoadFilePreview(rel)]);
        rt.poll_worker();
        assert!(
            rt.state()
                .file_preview_content
                .contains("escapes the workspace"),
            "refusal expected, got: {}",
            rt.state().file_preview_content
        );
        assert!(
            !rt.state().file_preview_content.contains("outside secret"),
            "outside content must never be previewed"
        );

        // Absolute escape likewise.
        rt.execute(vec![Effect::LoadFilePreview(
            outside.to_string_lossy().into_owned(),
        )]);
        rt.poll_worker();
        assert!(
            rt.state()
                .file_preview_content
                .contains("escapes the workspace")
        );

        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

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

    #[test]
    fn runtime_undo_restores_checkpointed_files() {
        let dir = std::env::temp_dir().join(format!(
            "pc-t17b-runtime-undo-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.to_string_lossy().into_owned();
        let session = Session::new_draft("fake", "fake-model", cwd.clone());
        std::fs::write(dir.join("note.txt"), "before\n").expect("seed note");
        let manifest = primecortex_core::CheckpointStore::new(&dir)
            .snapshot(
                &session.id.to_string(),
                "test-tool",
                &["note.txt".to_owned()],
            )
            .expect("snapshot");
        std::fs::write(dir.join("note.txt"), "after\n").expect("mutate note");

        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let store2 = Arc::clone(&store);
        let session_cwd = cwd.clone();
        let new_session: NewSessionFactory =
            Arc::new(move || Session::new_draft("fake", "fake-model", session_cwd.clone()));
        let mut rt = TuiRuntime::new(
            Arc::clone(&store),
            cwd,
            fake_factory(store2),
            new_session,
            Some(session.clone()),
            Vec::new(),
        );
        rt.state_mut().cwd = dir.to_string_lossy().into_owned();
        for c in "/undo".chars() {
            rt.handle_key(Key::Char(c));
        }
        rt.handle_key(Key::Enter);
        assert_eq!(
            rt.state()
                .pending_undo
                .as_ref()
                .map(|p| p.checkpoint_id.as_str()),
            Some(manifest.id.as_str()),
            "undo must stage the latest checkpoint"
        );
        rt.handle_key(Key::Char('y'));
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).expect("read note"),
            "before\n",
            "confirmed undo must restore the checkpointed file"
        );
        // CLI-20: the restore ran off-loop; its notice lands via
        // the BlockingDone outcome on the next worker poll.
        rt.poll_worker();
        assert!(
            rt.state().lines.iter().any(|l| matches!(
                l,
                super::super::state::TranscriptLine::System(t)
                    if t.contains("restored checkpoint") && t.contains("files only")
            )),
            "restore notice line missing: {:?}",
            rt.state().lines
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// CLI-4: a TUI-added cron job lands in the CortexDB store with
    /// the current schema and is listed back — no legacy JSON doc.
    #[test]
    fn tui_schedule_job_persists_through_file_job_store() {
        let dir = std::env::temp_dir().join(format!("pc-cli4-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let status = add_schedule_job_blocking(&dir, "daily", "0 9 * * *", "say hi");
        assert!(status.contains("added cron job"), "{status}");
        let store = crate::FileJobStore::load(&dir.join("schedule.json")).expect("load store");
        let jobs = store.list().expect("list jobs");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].label, "daily");
        assert_eq!(jobs[0].expression, "0 9 * * *");
        assert_eq!(jobs[0].zone, "UTC");
        assert_eq!(jobs[0].payload.prompt, "say hi");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// CLI-21: a hostile server name cannot inject TOML tables,
    /// duplicates are refused, quoted args survive tokenization,
    /// and an unparseable existing file is never appended to.
    #[test]
    fn tui_mcp_add_slugifies_refuses_duplicates_and_quotes() {
        let dir = std::env::temp_dir().join(format!("pc-cli21-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let status =
            add_mcp_server_blocking(&dir, "evil]\n[servers.pwned", "https://example.invalid/mcp");
        assert!(status.contains("added MCP"), "{status}");
        let text = std::fs::read_to_string(dir.join("mcp.toml")).expect("read mcp");
        let cfg = McpConfig::from_toml(&text).expect("mcp.toml parses");
        assert_eq!(cfg.servers.len(), 1, "no injected table: {cfg:?}");
        assert!(!cfg.servers.contains_key("pwned"));
        let dup =
            add_mcp_server_blocking(&dir, "evil]\n[servers.pwned", "https://example.invalid/mcp");
        assert!(dup.contains("already exists"), "{dup}");
        let quoted = add_mcp_server_blocking(&dir, "quoted", "my-cmd \"a b\" 'c d'");
        assert!(quoted.contains("added MCP"), "{quoted}");
        let text = std::fs::read_to_string(dir.join("mcp.toml")).expect("read mcp2");
        let cfg = McpConfig::from_toml(&text).expect("still parses");
        let srv = cfg.servers.get("quoted").expect("quoted server");
        assert_eq!(srv.command, "my-cmd");
        assert_eq!(srv.args, vec!["a b".to_owned(), "c d".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tui_persist_sink_strips_vision_blob_before_save() {
        // E19 (T40-A): the TUI sink must not persist transient
        // base64 vision blobs, exactly like the web sink.
        use primecortex_types::{ContentPart, Role};
        let blob = format!("data:image/png;base64,{}", "QUJD".repeat(64));
        let history = vec![
            Message::user("look at this"),
            Message {
                role: Role::Tool,
                content: vec![ContentPart::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "browser.open".into(),
                    content: serde_json::json!({
                        "verdict": "done",
                        "_vision_image_data_url": blob,
                    }),
                    is_error: false,
                }],
            },
        ];
        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let session = Session::new_draft("fake", "fake-model", "/tmp");
        let sink = TuiPersistSink {
            store: Arc::clone(&store),
            session: session.clone(),
        };
        sink.on_turn(session.id, &history, 1).expect("persist");
        let (_, loaded) = store.load(session.id).expect("load");
        let rendered = serde_json::to_string(&loaded).expect("render");
        assert!(
            !rendered.contains("_vision_image_data_url"),
            "blob key stripped at rest: {rendered}"
        );
        assert!(
            !rendered.contains("QUJDQUJD"),
            "blob payload stripped at rest: {rendered}"
        );
        assert!(rendered.contains("vision_attached"), "{rendered}");
        assert!(rendered.contains("done"), "other content kept: {rendered}");
    }
}
