//! Turn execution seam: `TurnRunner` trait, UI events, the production
//! `AgentTurnRunner`, and its SSE observer.

use super::routes::attachments::{
    MAX_ATTACHMENT_BYTES, decode_std_base64_limited, load_uploaded_attachment_bytes,
};
use super::*;

/// Runs one user turn against a session history and streams the
/// observable events (text deltas, tool boundaries, approval asks)
/// to `tx`. The production implementation drives the real
/// [`Agent`]; tests drive the fake provider through the same code.
pub trait TurnRunner: Send + Sync {
    /// Run one turn; returns the outcome (text, tools, usage).
    /// `persist` distinguishes real web sessions (sink writes the
    /// store) from the stateless OpenAI surface (never persists
    /// under its ephemeral correlation id).
    #[allow(clippy::too_many_arguments)]
    fn run_turn<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>>;

    /// Run one turn carrying optional user attachments (images, PDFs, Office docs, audio/video).
    /// Default delegates to `run_turn` so test runners stay unchanged.
    #[allow(clippy::too_many_arguments)]
    fn run_turn_with_attachments<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        _attachments: Vec<WebAttachmentInput>,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        self.run_turn(session_id, history, text, events, approvals, cwd, persist)
    }
}

/// One UI-visible turn event (serialized as an SSE frame).
#[derive(Debug, Clone)]
pub enum TurnUiEvent {
    /// Assistant text delta from the provider.
    TextDelta(String),
    /// Reasoning/thinking delta from the provider.
    ThinkingDelta(String),
    /// Reasoning-token count for a step (subset of output
    /// tokens), when the wire reported one. The UI shows it
    /// when the turn streamed no thinking text (encrypted-only).
    ReasoningUsage {
        /// Reasoning tokens consumed so far this turn.
        reasoning_tokens: u64,
    },
    /// A tool call started (approved/allowed).
    ToolStarted {
        /// Tool name.
        tool: String,
        /// JSON arguments (compact display string is produced by JS).
        arguments: serde_json::Value,
    },
    /// A tool call finished.
    ToolFinished {
        /// Tool name.
        tool: String,
        /// Whether the tool reported failure.
        is_error: bool,
    },
    /// Truncated tool execution output preview.
    ToolResult {
        /// Tool name.
        tool: String,
        /// Whether the tool reported failure.
        is_error: bool,
        /// Output preview text.
        preview: String,
    },
    /// A gated tool waits for the user's answer.
    ApprovalRequested {
        /// Approval correlation id (answered via `/approve`).
        approval_id: String,
        /// Tool name being gated.
        tool: String,
        /// JSON arguments awaiting approval.
        arguments: serde_json::Value,
    },
    /// The turn finished cleanly (or cancelled): final summary frame.
    Done {
        /// Full assistant text of the turn.
        text: String,
        /// Tool names run, in order.
        tools_run: Vec<String>,
        /// Model/tool rounds consumed.
        steps: usize,
        /// Whether the model stopped cleanly.
        finished_cleanly: bool,
        /// Machine-readable stop reason (see `TurnOutcome::stop_reason`).
        stop_reason: String,
        /// Whether the turn was cancelled.
        cancelled: bool,
        /// Prompt tokens reported by the provider.
        prompt_tokens: u64,
        /// Completion tokens reported by the provider.
        completion_tokens: u64,
        /// Reasoning tokens reported by the provider (subset of
        /// `completion_tokens`).
        reasoning_tokens: u64,
    },
    /// The turn failed (provider/transport error).
    Error {
        /// Human-readable error text (never credentials).
        message: String,
    },
    /// One Self-Refine feedback round (Hermes-style) arrived.
    SelfRefineFeedback {
        /// Refine round index (1-based).
        round: usize,
        /// Feedback text from the model.
        feedback: String,
        /// Parsed verdict: continue refining?
        continue_: bool,
    },
    /// A paired remote device steered the session (live on SSE).
    RemoteSteer {
        /// Sending device label.
        from: String,
        /// Steer text.
        text: String,
    },
    /// A delegation task card appeared/updated in the timeline.
    DelegationUpdated {
        /// Delegation handle id.
        id: String,
        /// Target agent id.
        agent_id: String,
        /// Lifecycle label (`running`/`completed`/`failed`/`cancelled`).
        status: String,
        /// Worker result text, when finished.
        result: Option<String>,
        /// Failure reason, when failed.
        error: Option<String>,
    },
}

/// Agent-backed [`TurnRunner`]: builds one [`Agent`] per turn with
/// the SSE observer + approval hub wired in, plus an optional
/// persistence sink bound to the session (title derived from the
/// first user message, same rule as the CLI repl sink).
pub struct AgentTurnRunner {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) tools: Arc<ToolRegistry>,
    /// Agent configuration (system prompt, reasoning, guardrails).
    pub cfg: primecortex_core::AgentConfig,
    /// Optional session store for persistence (`None` = ephemeral).
    pub store: Option<Arc<SessionStore>>,
    /// Optional remote hub for live fan-out to paired devices.
    pub remote: Option<Arc<RemoteHub>>,
    /// Optional data directory for live provider/plugin switching.
    pub data_dir: Option<std::path::PathBuf>,
    /// Shared recursive subagent manager (exposed via `/api/subagents`).
    pub subagents: Arc<primecortex_core::SubagentManager>,
    /// The desktop-control app gate (one per server; see `WebState`).
    pub app_gate: Option<Arc<super::app_gate::Gate>>,
    /// Shared proactive inbox store (optional).
    pub inbox: Option<Arc<primecortex_orchestrate::InboxStore>>,
    /// Shared team knowledge sync store (optional).
    pub team_sync: Option<Arc<primecortex_vault::TeamSyncStore>>,
    /// When true (`--fake` flag), never swap to a live provider from `providers.json`.
    pub fake_locked: bool,
}

impl AgentTurnRunner {
    /// Build a runner without persistence (tests, ephemeral mode).
    #[must_use]
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: primecortex_core::AgentConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            cfg,
            store: None,
            remote: None,
            data_dir: None,
            subagents: primecortex_core::SubagentManager::new(),
            app_gate: None,
            inbox: None,
            team_sync: None,
            fake_locked: false,
        }
    }

    /// Attach a shared proactive inbox store so `notify.user` is registered on every turn.
    #[must_use]
    pub fn with_inbox(mut self, inbox: Arc<primecortex_orchestrate::InboxStore>) -> Self {
        self.inbox = Some(inbox);
        self
    }

    /// Attach a shared team knowledge sync store so `team.share` / `team.recall` are registered.
    #[must_use]
    pub fn with_team_sync(mut self, team_sync: Arc<primecortex_vault::TeamSyncStore>) -> Self {
        self.team_sync = Some(team_sync);
        self
    }

    /// Share a [`primecortex_core::SubagentManager`] with the web server state.
    #[must_use]
    pub fn with_subagents_manager(mut self, mgr: Arc<primecortex_core::SubagentManager>) -> Self {
        self.subagents = mgr;
        self
    }

    /// Share the desktop-control app gate with the web server state
    /// (one gate per server, so the bar's answers reach both the
    /// live engine and `computer.use`).
    #[must_use]
    pub fn with_app_gate(mut self, gate: Arc<super::app_gate::Gate>) -> Self {
        self.app_gate = Some(gate);
        self
    }

    /// Lock this runner to its initial fake provider (`--fake` CLI flag).
    #[must_use]
    pub fn with_fake_locked(mut self, locked: bool) -> Self {
        self.fake_locked = locked;
        self
    }

    /// Attach a data dir so Web-UI provider/plugin switches apply live per turn.
    #[must_use]
    pub fn with_data_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.data_dir = Some(dir);
        self
    }

    /// Attach the remote hub so turn events fan out to paired
    /// devices subscribed on this session (live transcript).
    #[must_use]
    pub fn with_remote(mut self, remote: Arc<RemoteHub>) -> Self {
        self.remote = Some(remote);
        self
    }

    /// Attach a session store so web turns persist (production).
    #[must_use]
    pub fn with_store(mut self, store: Arc<SessionStore>) -> Self {
        self.store = Some(store);
        self
    }
}

pub(crate) struct SseObserver {
    pub(crate) tx: mpsc::Sender<TurnUiEvent>,
    /// Optional remote hub + session for live fan-out (None = local only).
    pub(crate) remote: Option<(Arc<RemoteHub>, SessionId)>,
}

impl TurnObserver for SseObserver {
    fn on_text_delta(&self, delta: &str) {
        let ev = TurnUiEvent::TextDelta(delta.to_owned());
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_tool_started(&self, tool: &str, arguments: &serde_json::Value) {
        let ev = TurnUiEvent::ToolStarted {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_tool_finished(&self, tool: &str, is_error: bool) {
        let ev = TurnUiEvent::ToolFinished {
            tool: tool.to_owned(),
            is_error,
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_thinking_delta(&self, delta: &str) {
        let ev = TurnUiEvent::ThinkingDelta(delta.to_owned());
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_reasoning_usage(&self, reasoning_tokens: u32) {
        let ev = TurnUiEvent::ReasoningUsage {
            reasoning_tokens: u64::from(reasoning_tokens),
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_tool_result(&self, tool: &str, is_error: bool, output_preview: &str) {
        let ev = TurnUiEvent::ToolResult {
            tool: tool.to_owned(),
            is_error,
            preview: output_preview.to_owned(),
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_steer_applied(&self, steer_text: &str) {
        let ev = TurnUiEvent::RemoteSteer {
            from: "applied".to_owned(),
            text: steer_text.to_owned(),
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }

    fn on_self_refine_feedback(&self, round: usize, feedback: &str, continue_: bool) {
        let ev = TurnUiEvent::SelfRefineFeedback {
            round,
            feedback: feedback.to_owned(),
            continue_,
        };
        let _ = self.tx.try_send(ev.clone());
        if let Some((hub, sid)) = &self.remote {
            hub.broadcast_blocking(*sid, ev);
        }
    }
}

impl TurnRunner for AgentTurnRunner {
    #[allow(clippy::too_many_arguments)]
    fn run_turn<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        self.run_turn_with_attachments(
            session_id,
            history,
            text,
            Vec::new(),
            events,
            approvals,
            cwd,
            persist,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_turn_with_attachments<'a>(
        &'a self,
        session_id: SessionId,
        history: &'a mut Vec<Message>,
        text: String,
        attachments: Vec<WebAttachmentInput>,
        events: mpsc::Sender<TurnUiEvent>,
        approvals: Arc<ApprovalHub>,
        cwd: &'a str,
        persist: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<TurnOutcome, String>> + Send + 'a>> {
        Box::pin(async move {
            let mut active_provider = Arc::clone(&self.provider);
            let mut active_wire_slug = "chat_completions".to_owned();
            let mut active_provider_id = active_provider.slug().to_owned();
            let mut active_model_id = active_provider.default_model().to_owned();
            let mut active_modalities: Option<Vec<String>> = None;
            let mut cfg = self.cfg.clone();
            // No artificial short turn cap: let long interactive browser/coding workflows run
            // to completion (loop-guard + stall-detector + live Stop button handle stuck states).
            cfg.guardrails.max_steps = cfg.guardrails.max_steps.max(1000);
            let mut turn_tools = (*self.tools).clone();
            let mut visible_tools = Vec::new();
            if let Some(dir) = &self.data_dir {
                primecortex_tools::register_native_plugin_tools(&mut turn_tools, dir);
                primecortex_tools::register_harness_tools(&mut turn_tools, dir);
                if let Some(ref inbox) = self.inbox {
                    inbox.register_tools(&mut turn_tools);
                }
                if let Some(ref team) = self.team_sync {
                    team.register_tools(&mut turn_tools);
                }
                if let Some(extra) = primecortex_tools::HarnessConfig::load(dir).prompt_block() {
                    cfg.system.push_str(&extra);
                }
                let app_cfg = settings_api::AppSettings::load(dir);
                let desktop = primecortex_tools::desktop_app_available();
                if desktop {
                    let gate = self.app_gate.clone().unwrap_or_else(|| {
                        std::sync::Arc::new(super::app_gate::Gate::new(Some(dir.clone())))
                    });
                    let full_access = approvals.mode() == ApprovalMode::FullAuto;
                    super::computer_use::register(
                        &mut turn_tools,
                        app_cfg.skydive_pointer_ms,
                        gate,
                        full_access,
                    );
                    super::skydive_tool::register(&mut turn_tools);
                }
                let full_access = approvals.mode() == ApprovalMode::FullAuto;
                primecortex_tools::allow_user_browser(&session_id.to_string(), full_access);
                cfg.system.push_str(&surface_prompt(desktop, full_access));
                let learns = app_cfg.learn_from_chats && cfg.profile_store.is_some();
                cfg.system.push_str(super::learning::prompt(learns));
                // Requests of other programs and background jobs are not
                // the person talking.
                cfg.learning_paused = !learns || !persist;
                if !cfg.learning_paused && history.is_empty() {
                    super::learning::mark_read(dir, &session_id.to_string());
                }
                visible_tools = surface_tools(desktop, full_access);
                cfg.guardrails.max_steps = app_cfg.max_steps_per_turn.clamp(10, 5_000);
                if !app_cfg.system_prompt_append.trim().is_empty() {
                    cfg.system.push_str("\n\n[User Settings Instructions]\n");
                    cfg.system.push_str(app_cfg.system_prompt_append.trim());
                }
                if app_cfg.share_web_terminal_with_agent
                    && let Ok(open_terms) = primecortex_tools::web_list_sessions()
                    && !open_terms.is_empty()
                {
                    let summary: Vec<String> = open_terms
                        .iter()
                        .map(|t| {
                            format!(
                                "{}(owner={},cwd={},alive={})",
                                t.id, t.owner, t.cwd, t.alive
                            )
                        })
                        .collect();
                    cfg.system.push_str(&format!(
                        "\n\n[Open live PTY terminals: {} — you can inspect or drive them with shell.list, shell.read, shell.write, shell.wait]",
                        summary.join(", ")
                    ));
                }
            }
            if !self.fake_locked
                && let Some(dir) = &self.data_dir
            {
                let mcat = primecortex_provider::models_dev::ModelsDevCatalog::load_cached(dir);
                let oauth_store =
                    primecortex_provider::oauth::OAuthTokenStore::load(dir).unwrap_or_default();
                if let Ok(pcfg) = primecortex_provider::catalog::ProvidersConfig::load(dir)
                    && let Some(r) = pcfg.resolve_active_any(None)
                {
                    let effective_key = if r.api_key.is_empty() {
                        oauth_store
                            .get(&r.id)
                            .map(|t| t.access_token.clone())
                            .unwrap_or_default()
                    } else {
                        r.api_key.clone()
                    };
                    let model_info = primecortex_provider::models_dev::resolve_model_info(
                        Some(&mcat),
                        &r.id,
                        &r.model,
                    );
                    active_wire_slug = match r.wire {
                        primecortex_provider::catalog::WireKind::Gemini => "gemini",
                        primecortex_provider::catalog::WireKind::Vertex => "vertex",
                        primecortex_provider::catalog::WireKind::AzureFoundry => "azure_foundry",
                        primecortex_provider::catalog::WireKind::Messages => "messages",
                        primecortex_provider::catalog::WireKind::Responses => "responses",
                        primecortex_provider::catalog::WireKind::Bedrock => "bedrock",
                        primecortex_provider::catalog::WireKind::ChatCompletions
                        | primecortex_provider::catalog::WireKind::Fake => "chat_completions",
                    }
                    .to_owned();
                    active_provider_id = r.id.clone();
                    active_model_id = r.model.clone();
                    let mut mods = Vec::new();
                    if model_info.attachment {
                        mods.push("image".to_owned());
                        mods.push("pdf".to_owned());
                    }
                    if !mods.is_empty() {
                        active_modalities = Some(mods);
                    }
                    let requested_effort = pcfg
                        .reasoning_effort
                        .as_deref()
                        .unwrap_or(&cfg.reasoning_effort);
                    cfg.reasoning_effort = model_info
                        .reasoning
                        .clamp_level(requested_effort)
                        .unwrap_or_default();
                    active_provider = primecortex_provider::catalog::build_provider_for_wire(
                        &r.id,
                        r.wire,
                        effective_key,
                        r.base_url,
                        r.model,
                        r.region.as_deref(),
                    );
                    // Learning uses the model of the chat, not the one the
                    // server was started with.
                    if cfg.reflector_provider.is_some() {
                        let side = cfg.side_provider.clone();
                        cfg.reflector_provider =
                            Some(side.unwrap_or_else(|| Arc::clone(&active_provider)));
                    }
                }
                // Attach pure-Rust SharedVault (`vault.note`/`search`/`history`/`sync`) + A2A tools.
                let vault_dir = std::env::var("PRIMECORTEX_VAULT_DIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|_| dir.join("vault"));
                let instance = std::env::var("PRIMECORTEX_INSTANCE_ID")
                    .unwrap_or_else(|_| "primecortex".to_owned());
                if let Ok(vault) = primecortex_vault::SharedVault::open(vault_dir.clone(), instance)
                {
                    vault.register_tools(&mut turn_tools);
                }
                primecortex_a2a::register_a2a_tools(&mut turn_tools);
                let mut extra_sections = Vec::new();
                if let Ok(vdb) = primecortex_vault::RustVaultDb::open(&vault_dir) {
                    let digest = vdb.prompt_digest(12, 2400);
                    if !digest.is_empty() {
                        extra_sections.push(digest);
                    }
                }
                extra_sections.push(
                    "## Knowledge & Tool Efficiency\n\
                     - Proactively record newly discovered infrastructure, host details, service topology, user conventions, and reusable solutions in the shared vault via `vault.note` (and `vault.sync` when a Git remote is linked).\n\
                     - When working with many MCP tools or multi-step tool pipelines, prefer `codemode.search` + `codemode.execute` to keep schemas out of context."
                        .to_owned(),
                );
                let addendum = primecortex_orchestrate::PluginStore::active_prompt_addendum(dir);
                if !addendum.is_empty() {
                    extra_sections.push(addendum);
                }
                // Progressive on-demand layered skill disclosure (personal + optional team + workspace).
                // Zero extra Turn-1 tokens for solo users when no team/workspace skills exist!
                let skills_path = dir.join("skills");
                let team_skills_path = std::env::var("PRIMECORTEX_TEAM_SKILLS_DIR")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map(std::path::PathBuf::from)
                    .or_else(|| {
                        let d = dir.join("team-skills");
                        d.is_dir().then_some(d)
                    });
                let ws_skills_path = std::path::Path::new(cwd)
                    .join(".primecortex")
                    .join("skills");
                let ws_opt = ws_skills_path.is_dir().then_some(ws_skills_path.as_path());
                if let Ok(skill_reg) = primecortex_skills::SkillRegistry::load_layered(
                    &skills_path,
                    team_skills_path.as_deref(),
                    ws_opt,
                ) {
                    let scored: Vec<(primecortex_types::Skill, f32)> = skill_reg
                        .select_for_project(&text, Some(cwd))
                        .into_iter()
                        .take(2)
                        .filter_map(|(name, score)| skill_reg.skill(&name).map(|sk| (sk, score)))
                        .collect();
                    let skill_block = primecortex_skills::render_turn_skills(&scored);
                    if !skill_block.is_empty() {
                        extra_sections.push(skill_block);
                    }
                }
                let combined_extra = extra_sections.join("\n\n");
                if !combined_extra.is_empty() {
                    if cfg.system.is_empty() {
                        cfg.system = combined_extra;
                    } else {
                        cfg.system = format!("{}\n\n{combined_extra}", cfg.system);
                    }
                }
            }
            // Route user attachments through capability-driven Pure-Rust multimodal router
            let mut extra_parts: Vec<primecortex_types::ContentPart> = Vec::new();
            if !attachments.is_empty() {
                let wire = primecortex_tools::AttachmentWire::from_slug(
                    &active_wire_slug,
                    &active_provider_id,
                );
                let caps = primecortex_tools::ModelMediaCapabilities::infer(
                    wire,
                    &active_model_id,
                    active_modalities.as_deref(),
                );
                for att in &attachments {
                    let raw_bytes = if let Some(ref b64) = att.data_base64 {
                        decode_std_base64_limited(b64, MAX_ATTACHMENT_BYTES).unwrap_or_default()
                    } else if let Some(ref aid) = att.id
                        && let Some(dir) = &self.data_dir
                    {
                        load_uploaded_attachment_bytes(dir, aid).unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    if raw_bytes.is_empty() {
                        continue;
                    }
                    let routed = primecortex_tools::route_attachment(
                        &att.filename,
                        &att.mime_type,
                        &raw_bytes,
                        &caps,
                    );
                    extra_parts.push(routed.part);
                }
            }
            let mut agent = Agent::new(Arc::clone(&active_provider), Arc::new(turn_tools), cfg)
                .with_visible_tools(&visible_tools);
            let steer_queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
            let cancel_token = tokio_util::sync::CancellationToken::new();
            if let Some(hub) = &self.remote {
                hub.register_live_queue(session_id, Arc::clone(&steer_queue))
                    .await;
                hub.register_cancel(session_id, cancel_token.clone()).await;
            }
            agent = agent.with_steer_queue(steer_queue).with_subagent_manager(
                Arc::clone(&self.subagents),
                primecortex_core::DEFAULT_SUBAGENT_MAX_DEPTH,
            );
            if persist && let Some(store) = &self.store {
                let session = Session {
                    id: session_id,
                    title: None,
                    state: SessionState::Running,
                    provider: active_provider.slug().to_owned(),
                    model: active_provider.default_model().to_owned(),
                    cwd: cwd.to_owned(),
                    created_at: i64::MIN,
                    updated_at: i64::MIN,
                    goal: None,
                };
                agent = agent.with_sink(Arc::new(WebPersistSink {
                    store: Arc::clone(store),
                    session,
                }));
            }
            let observer: primecortex_core::SharedTurnObserver = Arc::new(SseObserver {
                tx: events.clone(),
                remote: self.remote.clone().map(|h| (h, session_id)),
            });
            let _questions = approvals.questions_of_turn(&session_id.to_string());
            let approver: primecortex_core::SharedAsyncApprover = Arc::new(HubApprover {
                hub: approvals,
                events,
            });
            let agent = agent
                .with_observer(observer)
                .with_async_approver(approver)
                // Code Mode gate (A3): inner codemode.execute calls run
                // through this agent's guardrails/hooks/approvers.
                // Attached after the async approver so the gate
                // captures the real approval path.
                .with_codemode_gate(session_id.to_string());
            let ctx = ToolContext {
                cwd: cwd.to_owned(),
                session_id: session_id.to_string(),
            };
            let was_untitled = persist
                && self
                    .store
                    .as_ref()
                    .and_then(|st| st.load(session_id).ok())
                    .is_none_or(|(s, _)| s.title.is_none());
            let title_user_text = if was_untitled {
                text.clone()
            } else {
                String::new()
            };
            primecortex_tools::browser_turn_begins(&ctx.session_id).await;
            let res = agent
                .run_turn_cancellable_with_media(history, text, extra_parts, &ctx, cancel_token)
                .await
                .map_err(|e| e.to_string());
            primecortex_tools::browser_turn_over(&ctx.session_id).await;
            if let Some(hub) = &self.remote {
                hub.unregister_live_queue(session_id).await;
            }
            if was_untitled
                && let Ok(ref turn_out) = res
                && let Some(store) = &self.store
            {
                let assistant_snippet =
                    primecortex_types::truncate_preview(&turn_out.text, TITLE_SNIPPET_CHARS);
                spawn_ai_session_title(
                    Arc::clone(&active_provider),
                    Arc::clone(store),
                    session_id,
                    title_user_text,
                    assistant_snippet,
                );
            }
            res
        })
    }
}

/// Max chars of the assistant reply fed to the AI title generator
/// (word-boundary preview via `truncate_preview`).
pub(crate) const TITLE_SNIPPET_CHARS: usize = 240;

/// One-shot turn timeout guard for tests/callers that want it.
#[must_use]
pub fn turn_timeout() -> Duration {
    Duration::from_secs(TURN_TIMEOUT_SECS)
}

/// Why a watched turn was stopped by the web watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStop {
    /// No event for the whole idle window (approval waits excluded).
    Idle,
    /// The absolute turn cap elapsed.
    AbsoluteCap,
}

impl TurnStop {
    /// Human-readable stop message for the SSE error frame / 408.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            Self::Idle => format!(
                "turn stopped: no activity for {}s (idle watchdog; set PRIMECORTEX_WEB_TURN_IDLE_SECS=0 to disable)",
                web_turn_idle_secs()
            ),
            Self::AbsoluteCap => format!(
                "turn stopped: exceeded the {}s web cap (PRIMECORTEX_WEB_TURN_TIMEOUT_SECS)",
                web_turn_timeout_secs()
            ),
        }
    }
}

/// Whether an event counts as turn activity for the idle watchdog
/// (stream deltas, tool boundaries, approval requests).
#[must_use]
pub fn turn_event_is_activity(event: &TurnUiEvent) -> bool {
    matches!(
        event,
        TurnUiEvent::TextDelta(_)
            | TurnUiEvent::ThinkingDelta(_)
            | TurnUiEvent::ReasoningUsage { .. }
            | TurnUiEvent::ToolStarted { .. }
            | TurnUiEvent::ToolFinished { .. }
            | TurnUiEvent::ToolResult { .. }
            | TurnUiEvent::ApprovalRequested { .. }
            | TurnUiEvent::SelfRefineFeedback { .. }
    )
}

/// Run one turn future under the web watchdog: the absolute cap
/// (`PRIMECORTEX_WEB_TURN_TIMEOUT_SECS`) plus an idle window
/// (`PRIMECORTEX_WEB_TURN_IDLE_SECS`, `0` = disabled) reset by
/// every activity event on `activity_rx`. Time with a pending user
/// approval FOR THIS SESSION (`approvals` entries bound to
/// `session_id`) does not count toward the idle window; other
/// sessions' approvals never pause this turn. Events are forwarded
/// to `forward_rx`'s consumers by the caller (this helper only
/// observes a clone tap channel). Returns the turn result or a
/// [`TurnStop`].
pub async fn run_turn_watched<F>(
    turn_fut: F,
    mut activity_rx: mpsc::Receiver<TurnUiEvent>,
    approvals: &Arc<ApprovalHub>,
    session_id: SessionId,
) -> Result<TurnOutcome, TurnWatchdogError>
where
    F: std::future::Future<Output = Result<TurnOutcome, String>>,
{
    let cap = Duration::from_secs(web_turn_timeout_secs());
    let idle_secs = web_turn_idle_secs();
    tokio::pin!(turn_fut);
    let started = tokio::time::Instant::now();
    let mut last_activity = started;
    loop {
        // Pending-approval time extends the idle deadline: while
        // the user is being asked IN THIS SESSION, the clock
        // effectively pauses. Other sessions' approvals do not
        // pause this turn.
        let approval_waiting = approvals.pending_count_for_session(&session_id.to_string()) > 0;
        let idle_deadline = if idle_secs == 0 || approval_waiting {
            cap
        } else {
            Duration::from_secs(idle_secs)
        };
        let next_deadline = last_activity + idle_deadline;
        let now = tokio::time::Instant::now();
        if now >= started + cap {
            return Err(TurnWatchdogError::Stopped(TurnStop::AbsoluteCap));
        }
        if idle_secs > 0 && !approval_waiting && now >= next_deadline {
            return Err(TurnWatchdogError::Stopped(TurnStop::Idle));
        }
        let wake_in = (started + cap)
            .min(next_deadline)
            .saturating_duration_since(now);
        tokio::select! {
            res = &mut turn_fut => {
                return res.map_err(TurnWatchdogError::Turn);
            }
            ev = activity_rx.recv() => {
                match ev {
                    Some(event) => {
                        if turn_event_is_activity(&event) {
                            last_activity = tokio::time::Instant::now();
                        }
                    }
                    None => {
                        // Tap closed (turn channel dropped): keep
                        // waiting on the turn future itself.
                        match turn_fut.await {
                            Ok(o) => return Ok(o),
                            Err(e) => return Err(TurnWatchdogError::Turn(e)),
                        }
                    }
                }
            }
            _ = tokio::time::sleep(wake_in) => {}
        }
    }
}

/// Error returned by [`run_turn_watched`]: the turn itself failed,
/// or the watchdog stopped it.
#[derive(Debug)]
pub enum TurnWatchdogError {
    /// The turn runner returned this error.
    Turn(String),
    /// The watchdog stopped the turn.
    Stopped(TurnStop),
}

impl std::fmt::Display for TurnWatchdogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Turn(e) => write!(f, "{e}"),
            Self::Stopped(s) => write!(f, "{}", s.message()),
        }
    }
}

impl std::error::Error for TurnWatchdogError {}

/// The tools [`surface_prompt`] names. A model has to see them at once:
/// one that must search for them first may just claim it did the job.
fn surface_tools(desktop: bool, full_access: bool) -> Vec<&'static str> {
    let mut out = vec![
        if full_access {
            "browser.open"
        } else {
            "browser.open_profile"
        },
        "browser.history_search",
        "browser.site_tools",
    ];
    if desktop {
        out.extend(["desktop.skydive", "computer.use"]);
    }
    out
}

/// What the user sees and what the agent can reach from here. Without it
/// models open pages in a hidden browser or ask the user to switch
/// something on first.
fn surface_prompt(desktop: bool, full_access: bool) -> String {
    let open = if full_access {
        "`browser.open`"
    } else {
        "`browser.open_profile` with profile `user`"
    };
    let mut out = format!(
        "\n\n## What the user sees\n\
         When the user asks you to open or do something, do it at once with your tools. Never tell \
         them to click, enable or start something you can do yourself.\n\
         - Website for the user (mail, video, shop, ...): {open}. It appears in the Browser panel \
         beside this chat, in their own browser with their logins. If the page wants a login, call \
         `browser.cua` (when it is not in your list, find it with `tool_search` first) with the \
         action `mark_handoff` and `sign_in: true`: they sign in on the page, and the call returns \
         when they are done. Never ask for a password in the chat.\n\
         - Say that a page is open only when the tool result shows its URL and title.\n\
         - The person may ask where a page was, or leave annotations in the Browser panel: \
         `browser.history_search` finds it, and \
         annotations arrive attached to their next message.\n\
         - A page may offer site tools (WebMCP): `browser.site_tools` lists and calls them.\n\
         - Pages on their own network (router, home server, `localhost`) open and work like any \
         other page. A certificate warning there is normal; tell them if it stops you.\n\
         - If the person takes over the browser, wait: the tools say so.\n\
         - Finish the whole task in this turn, however many steps it takes. Play a game until it is \
         over: when it is the other side's turn, wait and look again. Do not end with an \
         announcement of what you will do next, and do not ask whether to go on."
    );
    if full_access {
        out.push_str(
            "\n- They gave you unrestricted access. Open, download, send, buy or delete what the \
             task needs without asking for permission first.",
        );
    }
    out.push_str(if desktop {
        "\n- This is the desktop app on the user's own computer. Other programs, windows and system \
         settings: `computer.use`.\n\
         - Skydive, or the user wants to watch you control the computer live: call \
         `desktop.skydive` with their request as `task`."
    } else {
        "\n- This is the web version, running on a server. You cannot see or control the user's own \
         computer; that and Skydive exist only in the PrimeCortex desktop app for Windows. Say so in \
         one sentence when they ask for it."
    });
    out
}

/// Provider streaming convenience used by tests that drive the
/// runner directly (keeps the `ProviderEvent` import honest).
#[cfg(test)]
pub(crate) async fn collect_text(provider: &dyn Provider) -> String {
    use primecortex_provider::{CompletionRequest, ProviderEvent};
    let req = CompletionRequest {
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        reasoning_effort: "max".to_owned(),
        max_tokens: None,
        response_format: None,
    };
    let mut stream = match provider.stream(req).await {
        Ok(s) => s,
        Err(_) => return String::new(),
    };
    let mut out = String::new();
    while let Some(event) = stream.next().await {
        if let Ok(ProviderEvent::TextDelta(t)) = event {
            out.push_str(&t);
        }
    }
    out
}

#[cfg(test)]
mod surface_tests {
    use super::{surface_prompt, surface_tools};

    #[test]
    fn the_model_learns_where_the_user_looks_and_what_it_can_reach() {
        let app = surface_prompt(true, true);
        assert!(app.contains("`browser.open`") && app.contains("`desktop.skydive`"));
        assert!(!app.contains("open_profile"));
        // Without full access the approval-gated way is the one to name.
        assert!(surface_prompt(true, false).contains("`browser.open_profile` with profile `user`"));
        let web = surface_prompt(false, true);
        assert!(web.contains("only in the PrimeCortex desktop app"));
        assert!(!web.contains("`desktop.skydive`"));
        for (desktop, full) in [(true, true), (true, false), (false, true), (false, false)] {
            let prompt = surface_prompt(desktop, full);
            for tool in surface_tools(desktop, full) {
                assert!(prompt.contains(&format!("`{tool}`")), "{tool}");
            }
        }
    }
}
