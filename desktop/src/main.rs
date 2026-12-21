#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod api;
mod audio_io;
mod browser_ws;
mod embedded_browser;
mod sidecar;
mod theme;
mod types;
mod ui_browser;
mod ui_chat;
mod ui_panels;
mod ui_sidebar;
mod ui_workspace;
mod voice_ws;

use sidecar::{SidecarHandle, load_config, save_config};
use theme::{apply_theme, palette};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use types::{
    ActiveView, AppEvent, BrowserCommand, BrowserMeta, ChatItem, ChatRole, DesktopConfig,
    SessionSummary, ToolCard,
};
use ui_browser::BrowserUiAction;
use ui_chat::ChatAction;
use ui_panels::PanelAction;
use ui_sidebar::SidebarAction;
use ui_workspace::WorkspaceAction;
use voice_ws::{VoiceBackend, VoiceCommand, VoiceEvent};

struct PrimeCortexApp {
    rt: tokio::runtime::Runtime,
    _sidecar: SidecarHandle,
    cfg: DesktopConfig,
    tx: UnboundedSender<AppEvent>,
    rx: UnboundedReceiver<AppEvent>,
    browser_cmd_tx: Option<UnboundedSender<BrowserCommand>>,

    active_view: ActiveView,
    connected: bool,
    provider: String,
    model: String,
    last_err: Option<String>,
    toast: Option<(String, std::time::Instant)>,

    sessions: Vec<SessionSummary>,
    active_session: Option<String>,
    active_title: String,
    search: String,
    chat_items: Vec<ChatItem>,
    composer: String,
    streaming: bool,
    last_usage: String,
    pending_prompt: Option<String>,

    // Live Chrome state (native GPU texture)
    browser_tex: Option<egui::TextureHandle>,
    browser_meta: BrowserMeta,
    browser_url_bar: String,
    browser_running: bool,
    browser_connected: bool,
    browser_status_msg: String,
    browser_err: Option<String>,

    // Control plane & panels
    loops: serde_json::Value,
    dlq: serde_json::Value,
    cp: serde_json::Value,
    audit: serde_json::Value,
    providers: Vec<serde_json::Value>,
    mcp: Vec<serde_json::Value>,
    skills: Vec<serde_json::Value>,
    tools: Vec<String>,
    contacts: Vec<serde_json::Value>,
    tasks: Vec<serde_json::Value>,
    contact_name: String,
    contact_addr: String,
    task_title: String,
    task_desc: String,
    // Realtime Voice state
    voice_backend: VoiceBackend,
    voice_cmd_tx: Option<UnboundedSender<VoiceCommand>>,
    voice_ev_tx: UnboundedSender<VoiceEvent>,
    voice_ev_rx: UnboundedReceiver<VoiceEvent>,
    voice_connected: bool,
    voice_status: String,
    voice_transcript: Vec<(String, String)>,
    voice_input: String,
    // Native embedded WebView mode (Windows WebView2 / Linux WebKitGTK)
    native_browser_mode: bool,
    #[cfg(feature = "native-webview")]
    native_webview: Option<embedded_browser::EmbeddedBrowser>,
    dlp_input: String,
    dlp_result: serde_json::Value,
    meeting_input: String,
    meeting_persist: bool,
    meeting_result: serde_json::Value,
}

impl PrimeCortexApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let cfg = load_config();
        apply_theme(&cc.egui_ctx, cfg.theme);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (tx, rx) = unbounded_channel();
        let (voice_ev_tx, voice_ev_rx) = unbounded_channel();

        // Auto-start bundled `primecortex web` sidecar when targeting local default URL
        let is_local = cfg.server_url.starts_with("http://127.0.0.1:8765")
            || cfg.server_url.starts_with("http://localhost:8765");
        let sidecar = if is_local {
            SidecarHandle::try_spawn_local("127.0.0.1", 8765).unwrap_or_else(SidecarHandle::none)
        } else {
            SidecarHandle::none()
        };

        let app = Self {
            rt,
            _sidecar: sidecar,
            cfg,
            tx,
            rx,
            browser_cmd_tx: None,
            active_view: ActiveView::Chat,
            connected: false,
            provider: String::new(),
            model: String::new(),
            last_err: None,
            toast: None,
            sessions: Vec::new(),
            active_session: None,
            active_title: String::new(),
            search: String::new(),
            chat_items: Vec::new(),
            composer: String::new(),
            streaming: false,
            last_usage: String::new(),
            pending_prompt: None,
            browser_tex: None,
            browser_meta: BrowserMeta {
                width: 1280,
                height: 800,
                ..Default::default()
            },
            browser_url_bar: "https://example.com".to_owned(),
            browser_running: false,
            browser_connected: false,
            browser_status_msg: "Click Start to launch live Chrome".to_owned(),
            browser_err: None,
            loops: serde_json::Value::Null,
            dlq: serde_json::Value::Null,
            cp: serde_json::Value::Null,
            audit: serde_json::Value::Null,
            providers: Vec::new(),
            mcp: Vec::new(),
            skills: Vec::new(),
            tools: Vec::new(),
            contacts: Vec::new(),
            tasks: Vec::new(),
            contact_name: String::new(),
            contact_addr: String::new(),
            task_title: String::new(),
            task_desc: String::new(),
            voice_backend: VoiceBackend::OpenAiRealtime,
            voice_cmd_tx: None,
            voice_ev_tx,
            voice_ev_rx,
            voice_connected: false,
            voice_status: "Disconnected".to_owned(),
            voice_transcript: Vec::new(),
            voice_input: String::new(),
            native_browser_mode: embedded_browser::native_webview_compiled(),
            #[cfg(feature = "native-webview")]
            native_webview: None,
            dlp_input: String::new(),
            dlp_result: serde_json::Value::Null,
            meeting_input: String::new(),
            meeting_persist: true,
            meeting_result: serde_json::Value::Null,
        };
        app.bootstrap(&cc.egui_ctx);
        app
    }

    fn bootstrap(&self, ctx: &egui::Context) {
        let cfg = self.cfg.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            for attempt in 0..16 {
                api::fetch_health(cfg.clone(), tx.clone(), ctx.clone()).await;
                let probe = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_millis(800))
                    .build()
                    .ok();
                if let Some(c) = probe {
                    let url = format!("{}/health", cfg.server_url.trim_end_matches('/'));
                    if c.get(url)
                        .send()
                        .await
                        .is_ok_and(|r| r.status().is_success())
                    {
                        api::fetch_sessions(cfg.clone(), tx.clone(), ctx.clone()).await;
                        api::fetch_browser_status(cfg.clone(), tx.clone(), ctx.clone()).await;
                        api::fetch_panel_data(cfg.clone(), tx.clone(), ctx.clone()).await;
                        break;
                    }
                }
                if attempt < 15 {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                }
            }
        });
    }

    fn refresh_panels(&self, ctx: &egui::Context) {
        let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
        self.rt.spawn(async move {
            api::fetch_panel_data(cfg, tx, ctx).await;
        });
    }

    fn connect_browser_ws(&mut self, ctx: &egui::Context) {
        if let Some(old) = self.browser_cmd_tx.take() {
            let _ = old.send(BrowserCommand::Disconnect);
        }
        let (cmd_tx, cmd_rx) = unbounded_channel();
        self.browser_cmd_tx = Some(cmd_tx);
        self.browser_err = None;
        let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
        self.rt.spawn(async move {
            browser_ws::run_browser_ws(cfg, cmd_rx, tx, ctx).await;
        });
    }

    fn start_and_connect_browser(&mut self, url: String, ctx: &egui::Context) {
        let (cfg, tx, ctx2) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
        let (cmd_tx, cmd_rx) = unbounded_channel();
        if let Some(old) = self.browser_cmd_tx.replace(cmd_tx) {
            let _ = old.send(BrowserCommand::Disconnect);
        }
        self.browser_err = None;
        self.browser_status_msg = "Starting Chrome…".to_owned();
        self.rt.spawn(async move {
            if api::open_browser(cfg.clone(), url, 1280, 800, tx.clone(), ctx2.clone()).await {
                browser_ws::run_browser_ws(cfg, cmd_rx, tx, ctx2).await;
            }
        });
    }

    fn send_prompt(&mut self, prompt: String, ctx: &egui::Context) {
        let Some(session_id) = self.active_session.clone() else {
            self.pending_prompt = Some(prompt);
            let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
            self.rt.spawn(async move {
                api::create_session(cfg, tx, ctx).await;
            });
            return;
        };
        self.chat_items.push(ChatItem {
            role: ChatRole::User,
            text: prompt.clone(),
            thinking: String::new(),
            tools: Vec::new(),
            approval: None,
            show_thinking: false,
        });
        self.chat_items.push(ChatItem {
            role: ChatRole::Assistant,
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            approval: None,
            show_thinking: false,
        });
        self.streaming = true;
        let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
        self.rt.spawn(async move {
            api::send_chat_turn(cfg, session_id, prompt, tx, ctx).await;
        });
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::Health {
                    ok,
                    provider,
                    model,
                    error,
                    ..
                } => {
                    self.connected = ok;
                    self.provider = provider;
                    self.model = model;
                    self.last_err = error;
                }
                AppEvent::Sessions(list) => self.sessions = list,
                AppEvent::SessionLoaded { id, title, items } => {
                    self.active_session = Some(id);
                    self.active_title = title;
                    self.chat_items = items;
                    self.active_view = ActiveView::Chat;
                }
                AppEvent::SessionCreated { id, title } => {
                    self.active_session = Some(id);
                    self.active_title = title;
                    self.chat_items.clear();
                    self.active_view = ActiveView::Chat;
                    if let Some(p) = self.pending_prompt.take() {
                        self.send_prompt(p, ctx);
                    }
                }
                AppEvent::SessionDeleted(id) => {
                    if self.active_session.as_deref() == Some(id.as_str()) {
                        self.active_session = None;
                        self.active_title.clear();
                        self.chat_items.clear();
                    }
                }
                AppEvent::StreamTextDelta(delta) => {
                    if let Some(last) = self.chat_items.last_mut() {
                        last.text.push_str(&delta);
                    }
                }
                AppEvent::StreamThinkingDelta(delta) => {
                    if let Some(last) = self.chat_items.last_mut() {
                        last.thinking.push_str(&delta);
                    }
                }
                AppEvent::StreamToolStarted { tool, arguments } => {
                    let auto_browser = tool.starts_with("browser.");
                    if let Some(last) = self.chat_items.last_mut() {
                        last.tools.push(ToolCard {
                            tool,
                            arguments,
                            finished: false,
                            is_error: false,
                            preview: String::new(),
                        });
                    }
                    if auto_browser && !self.browser_connected {
                        self.connect_browser_ws(ctx);
                    }
                }
                AppEvent::StreamToolFinished { tool, is_error } => {
                    if let Some(last) = self.chat_items.last_mut()
                        && let Some(tc) = last
                            .tools
                            .iter_mut()
                            .rev()
                            .find(|t| t.tool == tool && !t.finished)
                    {
                        tc.finished = true;
                        tc.is_error = is_error;
                    }
                }
                AppEvent::StreamToolResult {
                    tool,
                    is_error,
                    preview,
                } => {
                    if let Some(last) = self.chat_items.last_mut()
                        && let Some(tc) = last.tools.iter_mut().rev().find(|t| t.tool == tool)
                    {
                        tc.finished = true;
                        tc.is_error = is_error;
                        tc.preview = preview;
                    }
                }
                AppEvent::StreamApproval {
                    approval_id,
                    tool,
                    arguments,
                } => {
                    if let Some(last) = self.chat_items.last_mut() {
                        last.approval = Some(types::ApprovalPrompt {
                            approval_id,
                            tool,
                            arguments,
                            decided: None,
                        });
                    }
                }
                AppEvent::StreamDone {
                    stop_reason,
                    prompt_tokens,
                    completion_tokens,
                } => {
                    self.streaming = false;
                    self.last_usage =
                        format!("{stop_reason} · {prompt_tokens} in / {completion_tokens} out");
                }
                AppEvent::StreamError(msg) => {
                    self.streaming = false;
                    self.toast = Some((msg, std::time::Instant::now()));
                }
                AppEvent::BrowserStatus {
                    running, message, ..
                } => {
                    self.browser_running = running;
                    self.browser_status_msg = message;
                    if running && !self.browser_connected {
                        self.connect_browser_ws(ctx);
                    }
                }
                AppEvent::BrowserConnected(ok) => self.browser_connected = ok,
                AppEvent::BrowserFrame(frame) => {
                    let img = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width, frame.height],
                        &frame.rgba,
                    );
                    match &mut self.browser_tex {
                        Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
                        None => {
                            self.browser_tex = Some(ctx.load_texture(
                                "live_chrome_frame",
                                img,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                }
                AppEvent::BrowserMeta(meta) => {
                    if !meta.url.is_empty() {
                        self.browser_url_bar = meta.url.clone();
                    }
                    self.browser_meta = meta;
                }
                AppEvent::BrowserError(e) => self.browser_err = Some(e),
                AppEvent::Loops(v) => self.loops = v,
                AppEvent::Dlq(v) => self.dlq = v,
                AppEvent::ControlPlane(v) => self.cp = v,
                AppEvent::AuditVerify(v) => self.audit = v,
                AppEvent::DlpResult(v) => self.dlp_result = v,
                AppEvent::MeetingResult(v) => self.meeting_result = v,
                AppEvent::Providers(v) => self.providers = v,
                AppEvent::McpServers(v) => self.mcp = v,
                AppEvent::Skills(v) => self.skills = v,
                AppEvent::Tools(v) => self.tools = v,
                AppEvent::Contacts(v) => self.contacts = v,
                AppEvent::Tasks(v) => self.tasks = v,
                AppEvent::Toast(msg) => self.toast = Some((msg, std::time::Instant::now())),
            }
        }
        while let Ok(vev) = self.voice_ev_rx.try_recv() {
            match vev {
                VoiceEvent::Connected(ok) => self.voice_connected = ok,
                VoiceEvent::Status(s) => self.voice_status = s,
                VoiceEvent::Error(e) => {
                    self.voice_status = e.clone();
                    self.toast = Some((e, std::time::Instant::now()));
                }
                VoiceEvent::Transcript { role, text } => {
                    if let Some((last_role, last_txt)) = self.voice_transcript.last_mut()
                        && *last_role == role
                    {
                        last_txt.push_str(&text);
                    } else {
                        self.voice_transcript.push((role, text));
                    }
                }
            }
        }
    }

    fn handle_browser_actions(&mut self, actions: Vec<BrowserUiAction>, ctx: &egui::Context) {
        for act in actions {
            match act {
                BrowserUiAction::StartAndConnect(url) => self.start_and_connect_browser(url, ctx),
                BrowserUiAction::Reconnect => self.connect_browser_ws(ctx),
                BrowserUiAction::Command(cmd) => {
                    if let Some(tx) = &self.browser_cmd_tx {
                        let _ = tx.send(cmd);
                    }
                }
            }
        }
    }
}

impl eframe::App for PrimeCortexApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events(ctx);
        let p = palette(self.cfg.theme);

        // Toast auto-clear after 5s
        if let Some((_, ts)) = &self.toast
            && ts.elapsed().as_secs() > 5
        {
            self.toast = None;
        }

        // Left sidebar
        egui::SidePanel::left("sidebar")
            .default_width(250.0)
            .min_width(210.0)
            .max_width(340.0)
            .frame(
                egui::Frame::NONE
                    .fill(p.sidebar)
                    .inner_margin(egui::Margin::symmetric(12, 10)),
            )
            .show(ctx, |ui| {
                if let Some(act) = ui_sidebar::render_sidebar(
                    ui,
                    &p,
                    self.active_view,
                    self.active_session.as_deref(),
                    &self.sessions,
                    &mut self.search,
                    self.connected,
                    &self.provider,
                    &self.model,
                ) {
                    match act {
                        SidebarAction::NewChat => {
                            let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                            self.rt.spawn(async move {
                                api::create_session(cfg, tx, ctx).await;
                            });
                        }
                        SidebarAction::SelectSession(id) => {
                            let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                            self.rt.spawn(async move {
                                api::load_session(cfg, id, tx, ctx).await;
                            });
                        }
                        SidebarAction::DeleteSession(id) => {
                            let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                            self.rt.spawn(async move {
                                api::delete_session(cfg, id, tx, ctx).await;
                            });
                        }
                        SidebarAction::SwitchView(v) => {
                            self.active_view = v;
                            if matches!(
                                v,
                                ActiveView::Workspace
                                    | ActiveView::LoopsAndDlq
                                    | ActiveView::ControlPlane
                                    | ActiveView::Settings
                            ) {
                                self.refresh_panels(ctx);
                            }
                            if v == ActiveView::Browser {
                                let (cfg, tx, ctx) =
                                    (self.cfg.clone(), self.tx.clone(), ctx.clone());
                                self.rt.spawn(async move {
                                    api::fetch_browser_status(cfg, tx, ctx).await;
                                });
                            }
                        }
                        SidebarAction::Reconnect => self.bootstrap(ctx),
                    }
                }
            });

        // Right split-pane browser viewport when docked in Chat view
        #[cfg(feature = "native-webview")]
        let mut native_webview_rect: Option<egui::Rect> = None;

        if self.active_view == ActiveView::Chat && self.cfg.split_browser {
            egui::SidePanel::right("split_chrome")
                .default_width(540.0)
                .min_width(340.0)
                .resizable(true)
                .frame(
                    egui::Frame::NONE
                        .fill(p.bg)
                        .inner_margin(egui::Margin::symmetric(10, 10)),
                )
                .show(ctx, |ui| {
                    #[cfg(feature = "native-webview")]
                    {
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(self.native_browser_mode, "Native WebView")
                                .clicked()
                            {
                                self.native_browser_mode = true;
                            }
                            if ui
                                .selectable_label(!self.native_browser_mode, "Agent Live (CDP)")
                                .clicked()
                            {
                                self.native_browser_mode = false;
                            }
                        });
                        if self.native_browser_mode {
                            ui.horizontal(|ui| {
                                let edit = ui.add(
                                    egui::TextEdit::singleline(&mut self.browser_url_bar)
                                        .desired_width((ui.available_width() - 60.0).max(120.0)),
                                );
                                let hit = edit.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                if hit || ui.button("Go").clicked() {
                                    let target = if self.browser_url_bar.starts_with("http://")
                                        || self.browser_url_bar.starts_with("https://")
                                    {
                                        self.browser_url_bar.clone()
                                    } else {
                                        format!("https://{}", self.browser_url_bar)
                                    };
                                    self.browser_url_bar = target.clone();
                                    if let Some(wv) = &mut self.native_webview {
                                        wv.navigate(&target);
                                    }
                                }
                            });
                            let (rect, _) =
                                ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
                            native_webview_rect = Some(rect);
                            return;
                        }
                    }
                    let _ = self.native_browser_mode;
                    let actions = ui_browser::render_browser_panel(
                        ui,
                        &p,
                        self.browser_tex.as_ref(),
                        &self.browser_meta,
                        &mut self.browser_url_bar,
                        self.browser_connected,
                        self.browser_running,
                        &self.browser_status_msg,
                        self.browser_err.as_deref(),
                    );
                    self.handle_browser_actions(actions, ctx);
                });
        }

        #[cfg(feature = "native-webview")]
        {
            if let Some(rect) = native_webview_rect {
                if self.native_webview.is_none() {
                    if let Ok(wv) = embedded_browser::EmbeddedBrowser::create(
                        _frame,
                        &self.browser_url_bar,
                        rect,
                    ) {
                        self.native_webview = Some(wv);
                    }
                } else if let Some(wv) = &mut self.native_webview {
                    wv.sync_bounds(rect, true);
                }
            } else if let Some(wv) = &mut self.native_webview {
                wv.sync_bounds(egui::Rect::NOTHING, false);
            }
        }

        // Main center workspace
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(p.bg)
                    .inner_margin(egui::Margin::symmetric(18, 14)),
            )
            .show(ctx, |ui| {
                if let Some((msg, _)) = &self.toast {
                    egui::Frame::NONE
                        .fill(p.card_alt)
                        .stroke(egui::Stroke::new(1.0_f32, p.accent))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new(msg).size(12.0).color(p.fg));
                        });
                    ui.add_space(6.0);
                }

                match self.active_view {
                    ActiveView::Chat => {
                        let actions = ui_chat::render_chat(
                            ui,
                            &p,
                            &self.active_title,
                            &mut self.chat_items,
                            &mut self.composer,
                            self.streaming,
                            self.cfg.split_browser,
                            &self.last_usage,
                            &self.model,
                        );
                        for act in actions {
                            match act {
                                ChatAction::Send(text) => self.send_prompt(text, ctx),
                                ChatAction::Stop => {
                                    if let Some(id) = self.active_session.clone() {
                                        let cfg = self.cfg.clone();
                                        self.rt.spawn(async move {
                                            api::cancel_turn(cfg, id).await;
                                        });
                                    }
                                }
                                ChatAction::Approve {
                                    approval_id,
                                    approved,
                                    remember,
                                } => {
                                    if let Some(id) = self.active_session.clone() {
                                        let cfg = self.cfg.clone();
                                        self.rt.spawn(async move {
                                            api::answer_approval(
                                                cfg,
                                                id,
                                                approval_id,
                                                approved,
                                                remember,
                                            )
                                            .await;
                                        });
                                    }
                                }
                                ChatAction::ToggleSplitBrowser => {
                                    self.cfg.split_browser = !self.cfg.split_browser;
                                    save_config(&self.cfg);
                                }
                            }
                        }
                    }
                    ActiveView::Browser => {
                        let actions = ui_browser::render_browser_panel(
                            ui,
                            &p,
                            self.browser_tex.as_ref(),
                            &self.browser_meta,
                            &mut self.browser_url_bar,
                            self.browser_connected,
                            self.browser_running,
                            &self.browser_status_msg,
                            self.browser_err.as_deref(),
                        );
                        self.handle_browser_actions(actions, ctx);
                    }
                    ActiveView::Voice => {
                        let actions = ui_workspace::render_voice(
                            ui,
                            &p,
                            &mut self.voice_backend,
                            self.voice_connected,
                            &self.voice_status,
                            &self.voice_transcript,
                            &mut self.voice_input,
                        );
                        self.handle_workspace_actions(actions, ctx);
                    }
                    ActiveView::Workspace => {
                        let actions = ui_workspace::render_workspace(
                            ui,
                            &p,
                            &self.skills,
                            &self.tools,
                            &self.contacts,
                            &self.tasks,
                            &mut self.contact_name,
                            &mut self.contact_addr,
                            &mut self.task_title,
                            &mut self.task_desc,
                        );
                        self.handle_workspace_actions(actions, ctx);
                    }
                    ActiveView::LoopsAndDlq => {
                        let actions = ui_panels::render_loops_dlq(ui, &p, &self.loops, &self.dlq);
                        self.handle_panel_actions(actions, ctx);
                    }
                    ActiveView::ControlPlane => {
                        let actions =
                            ui_panels::render_control_plane(ui, &p, &self.cp, &self.audit);
                        self.handle_panel_actions(actions, ctx);
                    }
                    ActiveView::SafetyAndMeetings => {
                        let actions = ui_panels::render_safety_meetings(
                            ui,
                            &p,
                            &mut self.dlp_input,
                            &self.dlp_result,
                            &mut self.meeting_input,
                            &mut self.meeting_persist,
                            &self.meeting_result,
                        );
                        self.handle_panel_actions(actions, ctx);
                    }
                    ActiveView::Settings => {
                        let actions = ui_panels::render_settings(
                            ui,
                            &p,
                            &mut self.cfg,
                            &self.providers,
                            &self.mcp,
                        );
                        self.handle_panel_actions(actions, ctx);
                    }
                }
            });
    }
}

impl PrimeCortexApp {
    fn handle_workspace_actions(&mut self, actions: Vec<WorkspaceAction>, ctx: &egui::Context) {
        for act in actions {
            match act {
                WorkspaceAction::Refresh => self.refresh_panels(ctx),
                WorkspaceAction::AddContact { name, address } => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::add_contact(cfg, name, address, tx, ctx).await;
                    });
                }
                WorkspaceAction::DeleteContact(id) => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::delete_contact(cfg, id, tx, ctx).await;
                    });
                }
                WorkspaceAction::EnqueueTask { title, description } => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::enqueue_task(cfg, title, description, tx, ctx).await;
                    });
                }
                WorkspaceAction::CompleteTask(id) => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::complete_task(cfg, id, tx, ctx).await;
                    });
                }
                WorkspaceAction::VoiceConnect(backend) => {
                    if let Some(old) = self.voice_cmd_tx.take() {
                        let _ = old.send(VoiceCommand::Disconnect);
                    }
                    let (cmd_tx, cmd_rx) = unbounded_channel();
                    self.voice_cmd_tx = Some(cmd_tx);
                    self.voice_status = format!("Connecting to {}…", backend.label());
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.voice_ev_tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        voice_ws::run_voice_ws(cfg, backend, cmd_rx, tx, ctx).await;
                    });
                }
                WorkspaceAction::VoiceDisconnect => {
                    if let Some(tx) = self.voice_cmd_tx.take() {
                        let _ = tx.send(VoiceCommand::Disconnect);
                    }
                }
                WorkspaceAction::VoiceBargeIn => {
                    if let Some(tx) = &self.voice_cmd_tx {
                        let _ = tx.send(VoiceCommand::BargeIn);
                    }
                }
                WorkspaceAction::VoiceSendText(text) => {
                    self.voice_transcript.push(("you".to_owned(), text.clone()));
                    if let Some(tx) = &self.voice_cmd_tx {
                        let _ = tx.send(VoiceCommand::SendText(text));
                    }
                }
            }
        }
    }

    fn handle_panel_actions(&mut self, actions: Vec<PanelAction>, ctx: &egui::Context) {
        for act in actions {
            match act {
                PanelAction::RefreshPanels => self.refresh_panels(ctx),
                PanelAction::SetLoopStatus { id, status } => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::set_loop_status(cfg, id, status, tx, ctx).await;
                    });
                }
                PanelAction::RetryDlq(key) => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::retry_dlq(cfg, key, tx, ctx).await;
                    });
                }
                PanelAction::RunDlp(text) => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::run_dlp_scan(cfg, text, tx, ctx).await;
                    });
                }
                PanelAction::RunMeeting {
                    transcript,
                    persist,
                } => {
                    let (cfg, tx, ctx) = (self.cfg.clone(), self.tx.clone(), ctx.clone());
                    self.rt.spawn(async move {
                        api::run_meeting_extract(cfg, transcript, persist, tx, ctx).await;
                    });
                }
                PanelAction::SaveAndReconnect => {
                    save_config(&self.cfg);
                    self.bootstrap(ctx);
                }
                PanelAction::ThemeChanged(preset) => {
                    apply_theme(ctx, preset);
                    save_config(&self.cfg);
                }
            }
        }
    }
}

fn load_app_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width: w,
        height: h,
    })
}

fn main() -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("PrimeCortex")
        .with_inner_size([1480.0, 920.0])
        .with_min_inner_size([980.0, 640.0]);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "PrimeCortex",
        options,
        Box::new(|cc| Ok(Box::new(PrimeCortexApp::new(cc)))),
    )
}
