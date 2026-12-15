//! Async runtime wiring for the TUI.
//!
//! The event loop (in `main.rs`) runs `tokio::select!` on crossterm events
//! and [`TuiRuntime::recv_worker`] — zero idle polling CPU and sub-millisecond
//! key/mouse/streaming response.

use super::state::{
    Effect, Key, TuiMcpItem, TuiMemoryItem, TuiPluginItem, TuiProviderItem, TuiScheduleItem,
    TuiSkillItem, TuiState, TurnEvent, compact_json, messages_to_lines,
};
use primecortex_core::{Agent, AsyncApprover, SessionSink, SessionStore, TurnObserver};
use primecortex_memory::MemoryStore;
use primecortex_orchestrate::PluginStore;
use primecortex_provider::catalog::{
    CustomProviderSpec, PROVIDER_CATALOG, ProvidersConfig, WireKind, find_provider, mask_key,
};
use primecortex_skills::SkillRegistry;
use primecortex_tools::McpConfig;
use primecortex_types::{MemoryEntry, MemoryKind, Message, Session, SessionId};
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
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
        self.store.save(&session, history)
    }
}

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
        match self.store.list() {
            Ok(sessions) => self.state.apply_event(TurnEvent::SessionsLoaded(sessions)),
            Err(e) => self
                .state
                .apply_event(TurnEvent::Notice(format!("could not list sessions: {e}"))),
        }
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
                Effect::PluginInstallCatalog(name) => {
                    if let Some(dir) = &self.data_dir {
                        match PluginStore::install_from_catalog(dir, &name) {
                            Ok(_) => {
                                self.state.modal_status = format!("installed plugin `{name}`");
                            }
                            Err(e) => {
                                self.state.modal_status = format!("install failed: {e}");
                            }
                        }
                        self.refresh_hub_data();
                    }
                }
                Effect::PluginToggle { name, enabled } => {
                    if let Some(dir) = &self.data_dir {
                        match PluginStore::set_enabled(dir, &name, enabled) {
                            Ok(_) => {
                                self.state.modal_status = format!(
                                    "plugin `{name}` {}",
                                    if enabled { "enabled" } else { "disabled" }
                                );
                            }
                            Err(e) => {
                                self.state.modal_status = format!("toggle failed: {e}");
                            }
                        }
                        self.refresh_hub_data();
                    }
                }
                Effect::PluginRemove(name) => {
                    if let Some(dir) = &self.data_dir {
                        match PluginStore::remove(dir, &name) {
                            Ok(true) => {
                                self.state.modal_status = format!("removed plugin `{name}`");
                            }
                            Ok(false) => {
                                self.state.modal_status =
                                    "built-in plugin cannot be removed (toggle off instead)"
                                        .to_owned();
                            }
                            Err(e) => {
                                self.state.modal_status = format!("remove failed: {e}");
                            }
                        }
                        self.refresh_hub_data();
                    }
                }
                Effect::SkillInstallTemplate(name) => {
                    if let Some(dir) = &self.data_dir
                        && let Some(tpl) = SkillRegistry::curated_catalog()
                            .iter()
                            .find(|s| s.name == name)
                    {
                        let sdir = dir.join("skills");
                        let _ = std::fs::create_dir_all(&sdir);
                        let mut reg = SkillRegistry::load_dir(&sdir).unwrap_or_default();
                        let wtu = tpl.when_to_use.iter().map(|s| (*s).to_owned()).collect();
                        match reg.create_template(
                            &sdir,
                            tpl.name,
                            tpl.description,
                            wtu,
                            tpl.instructions,
                        ) {
                            Ok(_) => {
                                self.state.modal_status =
                                    format!("installed skill `{name}` as candidate");
                            }
                            Err(e) => {
                                self.state.modal_status = format!("skill install failed: {e}");
                            }
                        }
                        self.refresh_hub_data();
                    }
                }
                Effect::SkillCreate { name, description } => {
                    if let Some(dir) = &self.data_dir {
                        let sdir = dir.join("skills");
                        let _ = std::fs::create_dir_all(&sdir);
                        let mut reg = SkillRegistry::load_dir(&sdir).unwrap_or_default();
                        let body = format!("# {name}\n\n{description}\n");
                        let _ = reg.create_template(&sdir, &name, &description, Vec::new(), &body);
                        self.refresh_hub_data();
                    }
                }
                Effect::SkillRemove(name) => {
                    if let Some(dir) = &self.data_dir {
                        let sdir = dir.join("skills");
                        let mut reg = SkillRegistry::load_dir(&sdir).unwrap_or_default();
                        match reg.remove_from_disk(&sdir, &name) {
                            Ok(_) => {
                                self.state.modal_status = format!("removed skill `{name}`");
                            }
                            Err(e) => {
                                self.state.modal_status = format!("remove failed: {e}");
                            }
                        }
                        self.refresh_hub_data();
                    }
                }
                Effect::MemoryAdd { kind, text } => {
                    if let Some(dir) = &self.data_dir
                        && let Ok(mem) = MemoryStore::open(dir.join("primecortex.memory.db"))
                    {
                        let k = match kind.as_str() {
                            "preference" => MemoryKind::Preference,
                            "lesson" => MemoryKind::Lesson,
                            "procedure" => MemoryKind::Procedure,
                            _ => MemoryKind::Fact,
                        };
                        let entry = MemoryEntry::new(k, text);
                        match mem.upsert(&entry) {
                            Ok(_) => {
                                self.state.modal_status = "memory saved".to_owned();
                            }
                            Err(e) => {
                                self.state.modal_status = format!("memory error: {e}");
                            }
                        }
                        self.refresh_hub_data();
                    }
                }
                Effect::SetTheme(slug) => {
                    self.state.theme_slug = slug.clone();
                    if let Some(dir) = &self.data_dir
                        && let Ok(mut cfg) = ProvidersConfig::load(dir)
                    {
                        cfg.theme = Some(slug);
                        let _ = cfg.save(dir);
                    }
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
                    if let Some(dir) = &self.data_dir {
                        match PluginStore::create_custom(dir, &name, &description) {
                            Ok(m) => {
                                self.state.modal_status = format!("created plugin `{}`", m.name);
                            }
                            Err(e) => {
                                self.state.modal_status = format!("plugin error: {e}");
                            }
                        }
                        self.refresh_hub_data();
                    }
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

    fn save_provider(
        &mut self,
        id: String,
        api_key: String,
        base_url: String,
        default_model: String,
        activate: bool,
    ) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        let mut cfg = ProvidersConfig::load(dir).unwrap_or_default();
        let base_opt = (!base_url.trim().is_empty()).then_some(base_url);
        let model_opt = (!default_model.trim().is_empty()).then_some(default_model);
        match cfg.connect_provider(&id, api_key, base_opt, model_opt, activate) {
            Ok(spec) => {
                if let Err(e) = cfg.save(dir) {
                    self.state.apply_event(TurnEvent::Notice(format!(
                        "save providers.json failed: {e}"
                    )));
                    return;
                }
                if activate {
                    let chosen_model = cfg.effective_model(spec);
                    self.provider_override = Some(spec.id.to_owned());
                    self.model_override = Some(chosen_model.clone());
                    self.current_session.provider = spec.id.to_owned();
                    self.current_session.model = chosen_model.clone();
                    self.state.provider_slug = spec.id.to_owned();
                    self.state.provider_key_status = cfg.status_label(spec).to_owned();
                    self.state.model = chosen_model;
                }
                self.refresh_hub_data();
            }
            Err(e) => {
                self.state
                    .apply_event(TurnEvent::Notice(format!("provider error: {e}")));
            }
        }
    }

    fn save_custom_provider(
        &mut self,
        id: String,
        name: String,
        wire: String,
        base_url: String,
        api_key: String,
        default_model: String,
    ) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        let wire_kind = match wire.as_str() {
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
            Ok(()) => {
                if let Err(e) = cfg.save(dir) {
                    self.state.apply_event(TurnEvent::Notice(format!(
                        "save providers.json failed: {e}"
                    )));
                    return;
                }
                self.provider_override = Some(id.clone());
                self.model_override = Some(default_model.clone());
                self.current_session.provider = id.clone();
                self.current_session.model = default_model.clone();
                self.state.provider_slug = id;
                self.state.provider_key_status = if api_key.is_empty() {
                    "custom".to_owned()
                } else {
                    "saved".to_owned()
                };
                self.state.model = default_model;
                self.state.modal_status = "custom provider saved & activated".to_owned();
                self.refresh_hub_data();
            }
            Err(e) => {
                self.state
                    .apply_event(TurnEvent::Notice(format!("custom provider error: {e}")));
            }
        }
    }

    fn add_mcp_server(&mut self, name: String, command_or_url: String) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        let slug = name.trim().replace(' ', "-");
        if slug.is_empty() {
            return;
        }
        let path = dir.join("mcp.toml");
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let entry =
            if command_or_url.starts_with("http://") || command_or_url.starts_with("https://") {
                format!("\n[servers.{slug}]\nurl = {:?}\n", command_or_url)
            } else {
                let mut parts = command_or_url.split_whitespace();
                let cmd = parts.next().unwrap_or("");
                let args: Vec<&str> = parts.collect();
                format!("\n[servers.{slug}]\ncommand = {cmd:?}\nargs = {args:?}\n")
            };
        let mut next = existing;
        next.push_str(&entry);
        match std::fs::write(&path, next) {
            Ok(()) => {
                self.state.modal_status = format!("added MCP `{slug}` to mcp.toml");
                self.refresh_hub_data();
            }
            Err(e) => {
                self.state.modal_status = format!("mcp save error: {e}");
            }
        }
    }

    fn add_schedule_job(&mut self, label: String, cron: String, prompt: String) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        let path = dir.join("schedule.json");
        let mut doc: serde_json::Value = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| serde_json::json!({ "jobs": [] }));
        if let Some(arr) = doc.get_mut("jobs").and_then(|j| j.as_array_mut()) {
            arr.push(serde_json::json!({
                "id": uuid::Uuid::new_v4().to_string(),
                "label": label,
                "cron": cron,
                "timezone": "UTC",
                "prompt": prompt,
                "last_status": "scheduled"
            }));
        }
        match serde_json::to_string_pretty(&doc).map(|s| std::fs::write(&path, s)) {
            Ok(Ok(())) => {
                self.state.modal_status = format!("added cron job `{label}`");
                self.refresh_hub_data();
            }
            Ok(Err(e)) => self.state.modal_status = format!("schedule write error: {e}"),
            Err(e) => self.state.modal_status = format!("schedule json error: {e}"),
        }
    }

    fn load_file_preview(&mut self, rel: &str) {
        let base = std::path::Path::new(&self.cwd);
        let full = base.join(rel);
        let content = match std::fs::read(&full) {
            Ok(bytes) => {
                let slice = &bytes[..bytes.len().min(16_384)];
                String::from_utf8_lossy(slice).into_owned()
            }
            Err(e) => format!("failed to read {}: {e}", full.display()),
        };
        let git_status = std::process::Command::new("git")
            .args(["status", "-s"])
            .current_dir(base)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        self.state.apply_event(TurnEvent::FilePreviewLoaded {
            path: rel.to_owned(),
            content,
            git_status,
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
        match std::fs::write(&path, md) {
            Ok(()) => self.state.apply_event(TurnEvent::Notice(format!(
                "exported transcript to {}",
                path.display()
            ))),
            Err(e) => self
                .state
                .apply_event(TurnEvent::Notice(format!("export failed: {e}"))),
        }
    }

    fn remove_provider(&mut self, id: String) {
        let Some(dir) = &self.data_dir else {
            return;
        };
        if let Ok(mut cfg) = ProvidersConfig::load(dir) {
            cfg.remove_provider(&id);
            let _ = cfg.save(dir);
            if self.state.provider_slug == id {
                self.provider_override = None;
                self.state.provider_key_status = "unset".to_owned();
            }
            self.state.modal_status = format!("removed saved key for `{id}`");
            self.refresh_hub_data();
        }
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
            let _ = cfg.save(dir);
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
        let cfg = ProvidersConfig::load(&dir).unwrap_or_default();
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
                active: self.state.provider_slug == c.id
                    || cfg.active_provider.as_deref() == Some(c.id.as_str()),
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
                active: self.state.provider_slug == spec.id
                    || cfg.active_provider.as_deref() == Some(spec.id),
                key_optional: spec.key_optional,
            }
        }));

        // Plugins: installed/bundled merged with curated catalog
        let installed_plugins = PluginStore::list(&dir).unwrap_or_default();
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

        // Cron schedules
        let mut schedules: Vec<TuiScheduleItem> = Vec::new();
        let sched_path = dir.join("schedule.json");
        if sched_path.is_file()
            && let Ok(raw) = std::fs::read_to_string(&sched_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(jobs) = val.get("jobs").and_then(|j| j.as_array())
        {
            for job in jobs {
                schedules.push(TuiScheduleItem {
                    label: job
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or("-")
                        .to_owned(),
                    cron: job
                        .get("cron")
                        .and_then(|v| v.as_str())
                        .unwrap_or("-")
                        .to_owned(),
                    timezone: job
                        .get("timezone")
                        .and_then(|v| v.as_str())
                        .unwrap_or("UTC")
                        .to_owned(),
                    status: job
                        .get("last_status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pending")
                        .to_owned(),
                });
            }
        }

        self.state.apply_event(TurnEvent::HubDataLoaded {
            providers,
            plugins,
            skills,
            memories,
            mcp_servers,
            schedules,
        });
        let files = collect_workspace_files(std::path::Path::new(&self.cwd), 400);
        self.state
            .apply_event(TurnEvent::WorkspaceFilesLoaded(files));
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

    fn load_git_diff(&mut self) {
        let diff = std::process::Command::new("git")
            .args(["diff", "--no-color"])
            .current_dir(&self.cwd)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        let content = if diff.trim().is_empty() {
            "(working tree clean — no unstaged git diff)".to_owned()
        } else {
            diff.chars().take(16_000).collect()
        };
        let git_status = std::process::Command::new("git")
            .args(["status", "--short"])
            .current_dir(&self.cwd)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        self.state.apply_event(TurnEvent::FilePreviewLoaded {
            path: "git diff".to_owned(),
            content,
            git_status,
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
        let before_tokens: usize = self
            .history
            .iter()
            .map(primecortex_core::estimate_message_tokens)
            .sum();
        let compacted = primecortex_core::compact(std::mem::take(&mut self.history), 8);
        let after_msgs = compacted.len();
        let after_tokens: usize = compacted
            .iter()
            .map(primecortex_core::estimate_message_tokens)
            .sum();
        self.history = compacted;
        let _ = self.store.save(&self.current_session, &self.history);
        let lines = messages_to_lines(&self.history);
        self.state.load_transcript(self.current_session.id, lines);
        let saved = before_tokens.saturating_sub(after_tokens);
        self.state.apply_event(TurnEvent::Notice(format!(
            "Compacted {before_msgs} -> {after_msgs} messages (saved ~{saved} tokens)."
        )));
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

fn collect_workspace_files(root: &std::path::Path, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, ".git" | "target" | "node_modules" | ".venv" | "dist") {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().into_owned());
                if out.len() >= limit {
                    out.sort();
                    return out;
                }
            }
        }
    }
    out.sort();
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
        assert_eq!(rt.state().provider_slug, "groq");
        assert_eq!(rt.state().model, "llama-3.3-70b-versatile");

        rt.execute(vec![Effect::PluginInstallCatalog("git-flow".to_owned())]);
        assert!(dir.join("plugins/git-flow/plugin.toml").is_file());

        rt.execute(vec![Effect::SkillInstallTemplate("code-review".to_owned())]);
        assert!(dir.join("skills/code-review/SKILL.md").is_file());

        let _ = std::fs::remove_dir_all(&dir);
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
}
