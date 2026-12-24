//! State of the main window and what the UI, the backend, the browser tabs
//! and the floating bar ask of it.

use crate::control::{ControlOp, ControlRequest, Reply};
use crate::{ExitFlag, IpcMsg, is_web_url, zoom};
use std::rc::Rc;
use tao::window::{Fullscreen, Window};
use wry::WebView;

#[cfg(windows)]
use crate::{
    Notice, ShellSettings, UserEvent, bar, browser, hotkeys, overlay, popout, sidecar, tray,
    ui_debug_port,
};
#[cfg(windows)]
use std::sync::mpsc::Sender;
#[cfg(windows)]
use std::time::Instant;
#[cfg(windows)]
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
#[cfg(windows)]
use wry::WebViewExtWindows as _;

/// Parts that exist only on Windows.
#[cfg(windows)]
pub struct Native {
    pub proxy: EventLoopProxy<UserEvent>,
    pub browser: browser::Browser,
    pub popouts: popout::Popouts,
    pub hotkeys: hotkeys::Hotkeys,
    pub tray: Option<tray::Tray>,
    /// Created with the first drawing.
    pub overlay: Option<overlay::Overlay>,
    pub bar: Option<bar::Bar>,
    pub settings: ShellSettings,
    /// A live call controls the desktop.
    pub live: bool,
    /// Chat whose `computer.use` controls the desktop.
    pub chat: Option<String>,
    /// The question in the bar and where its answer goes.
    pub asked: Option<(u64, Sender<Reply>)>,
    pub last_question: u64,
}

pub struct App {
    pub window: Rc<Window>,
    pub webview: WebView,
    pub zoom: f64,
    pub base_url: String,
    pub exit: ExitFlag,
    #[cfg(windows)]
    pub native: Native,
}

impl App {
    pub fn focus(&self) {
        self.window.set_visible(true);
        self.window.set_minimized(false);
        self.window.set_focus();
    }

    /// Call `window.<name>(...args)` in the UI if it exists.
    #[cfg(windows)]
    fn call_ui(&self, name: &str, args: &[serde_json::Value]) {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let _ = self
            .webview
            .evaluate_script(&format!("window.{name}?.({})", args.join(",")));
    }

    fn shortcut(&mut self, action: &str) {
        match action {
            "toggle_fullscreen" => {
                let full = self.window.fullscreen().is_none();
                self.window
                    .set_fullscreen(full.then_some(Fullscreen::Borderless(None)));
            }
            "quit" => self.exit = ExitFlag(true),
            action => {
                if let Some(z) = zoom(self.zoom, action) {
                    self.zoom = z;
                    let _ = self.webview.zoom(z);
                }
            }
        }
    }

    pub fn open_link(&mut self, url: &str) {
        if !is_web_url(url) {
            return;
        }
        #[cfg(windows)]
        {
            let r = self
                .native
                .browser
                .open(browser::USER_PROFILE, false, Some(url));
            self.report(r.map(|_| ()));
            self.push_tabs(true);
        }
        #[cfg(not(windows))]
        crate::open_external(url);
    }
}

/// Whether the user is looking at one of this app's windows.
#[cfg(windows)]
fn in_front() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut process = 0;
    // SAFETY: queries only; `process` outlives the call.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&raw mut process)) };
    process == std::process::id()
}

#[cfg(not(windows))]
impl App {
    pub fn ipc(&mut self, msg: IpcMsg) {
        match msg {
            IpcMsg::FocusApp => self.focus(),
            IpcMsg::ShellShortcut { action } => self.shortcut(&action),
            IpcMsg::Other => {}
        }
    }

    pub fn control(&mut self, req: ControlRequest) {
        let reply = if req.op == ControlOp::Focus {
            self.focus();
            Reply::ok()
        } else {
            Reply::err("not available on this system")
        };
        let _ = req.reply.send(reply);
    }
}

#[cfg(windows)]
impl App {
    /// Send the tab list to the UI. `reveal` opens the Browser panel.
    fn push_tabs(&self, reveal: bool) {
        let js = format!(
            "window.__pcBrowserState?.({}, {reveal})",
            self.native.browser.ui_state()
        );
        let _ = self.webview.evaluate_script(&js);
    }

    fn report(&self, result: Result<(), String>) {
        if let Err(e) = result {
            self.call_ui("__pcBrowserError", &[e.into()]);
        }
    }

    fn shell_error(&self, message: String) {
        self.call_ui("__pcShellError", &[message.into()]);
    }

    pub fn ipc(&mut self, target: &EventLoopWindowTarget<UserEvent>, msg: IpcMsg) {
        let browser = &mut self.native.browser;
        let result = match msg {
            IpcMsg::Bounds {
                visible,
                x,
                y,
                w,
                h,
                scale,
            } => {
                let shown = visible && w >= 40.0 && h >= 40.0;
                let pixels = [x, y, w, h].map(|v| v * scale.clamp(0.1, 10.0));
                return browser.set_bounds(shown.then_some(pixels));
            }
            IpcMsg::Show => browser.ensure_tab(),
            IpcMsg::Navigate { url } => browser.navigate(&url),
            IpcMsg::Action { action } => {
                browser.history(&action);
                Ok(())
            }
            IpcMsg::NewTab { url } => {
                let url = url.as_deref().unwrap_or(browser::HOME_URL);
                browser
                    .open(browser::USER_PROFILE, false, Some(url))
                    .map(|_| ())
            }
            IpcMsg::ChatView { id } => {
                browser.view_chat(&id);
                Ok(())
            }
            IpcMsg::Activate { id } => {
                browser.activate(id);
                Ok(())
            }
            IpcMsg::Close { id } => {
                browser.close(id);
                Ok(())
            }
            IpcMsg::ClearData { kinds, since_ms } => browser.clear_data(&kinds, since_ms),
            IpcMsg::Annotate { script, nonce } => return browser.annotate(&script, &nonce),
            IpcMsg::Settings(settings) => return self.apply_settings(*settings),
            IpcMsg::Notify(notice) => return self.notify(&notice),
            IpcMsg::FocusApp => return self.focus(),
            IpcMsg::ShellShortcut { action } => return self.shortcut(&action),
            IpcMsg::Skydive(state) => return self.live_state(target, state),
            IpcMsg::SkydiveLevel { level } => {
                if let Some(bar) = &self.native.bar {
                    bar.level(level);
                }
                return;
            }
            IpcMsg::PopoutOpen { chat_id } => {
                let opened = self.native.popouts.open(
                    target,
                    self.webview.environment(),
                    &self.base_url,
                    &chat_id,
                    self.native.settings.popout_on_top,
                );
                return opened.unwrap_or_else(|e| self.shell_error(e));
            }
        };
        self.report(result);
        self.push_tabs(false);
    }

    fn apply_settings(&mut self, settings: ShellSettings) {
        let old = &self.native.settings;
        if old.skydive_hotkey != settings.skydive_hotkey
            || old.appshot_hotkey != settings.appshot_hotkey
        {
            self.native
                .hotkeys
                .set(&settings.skydive_hotkey, &settings.appshot_hotkey);
        }
        self.native.browser.set_downloads(browser::Downloads {
            dir: settings.download_dir.trim().to_owned(),
            ask: settings.ask_download,
        });
        if let Some(tray) = &self.native.tray {
            tray.set_labels(settings.tray.clone());
        }
        if let Some(bar) = &mut self.native.bar {
            bar.set_titles(settings.bar.clone());
        }
        self.native.settings = settings;
    }

    pub fn notify(&self, notice: &Notice) {
        if !notice.always && in_front() {
            return;
        }
        if let Some(tray) = &self.native.tray {
            tray.toast(&notice.chat_id, &notice.title, &notice.body);
        }
    }

    pub fn tray(&mut self, event: tray::TrayEvent) {
        match event {
            tray::TrayEvent::Open => self.focus(),
            tray::TrayEvent::Settings => {
                self.focus();
                self.call_ui("__pcOpenSettings", &[]);
            }
            tray::TrayEvent::Quit => self.exit = ExitFlag(true),
            tray::TrayEvent::Toast(chat) => {
                self.focus();
                if !chat.is_empty() {
                    self.call_ui("__pcOpenChat", &[chat.into()]);
                }
            }
        }
    }

    /// Take the picture away from the UI thread; reading the text of a
    /// large window can take a second or two.
    pub fn take_appshot(&self) {
        let proxy = self.native.proxy.clone();
        std::thread::spawn(move || {
            let shot = primecortex_desktop_control::capture_front_window();
            let _ = proxy.send_event(UserEvent::Appshot(shot.map_err(|e| e.to_string())));
        });
    }

    pub fn appshot(&self, shot: Result<primecortex_desktop_control::Appshot, String>) {
        match shot {
            Ok(shot) => {
                self.focus();
                let payload = serde_json::json!({
                    "title": shot.title,
                    "text": shot.text,
                    "jpeg": crate::base64(&shot.jpeg),
                });
                self.call_ui("__pcAppshot", &[payload]);
            }
            Err(e) => {
                self.focus();
                self.shell_error(e);
            }
        }
    }

    // ---- Desktop control ----

    fn bar(&mut self, target: &EventLoopWindowTarget<UserEvent>) -> Result<&mut bar::Bar, String> {
        if self.native.bar.is_none() {
            let bar = bar::Bar::new(
                target,
                self.native.proxy.clone(),
                sidecar::app_dir().join("bar"),
                self.native.settings.bar.clone(),
                ui_debug_port().map(|p| p + 1),
            )?;
            self.native.bar = Some(bar);
        }
        self.native.bar.as_mut().ok_or_else(|| "no bar".into())
    }

    fn show_bar(&mut self, target: &EventLoopWindowTarget<UserEvent>, state: bar::BarState) {
        let appeared = match self.bar(target) {
            Ok(bar) => bar.show(state),
            // The bar is how the user stops the agent, so say it.
            Err(e) => return self.shell_error(e),
        };
        if appeared {
            self.window.set_minimized(true);
            if let Some(bar) = &self.native.bar {
                bar.return_focus();
            }
        }
    }

    /// Nobody controls the desktop any more.
    fn hide_bar(&mut self) {
        self.answer(None, false, false);
        if self.native.bar.as_mut().is_some_and(bar::Bar::hide) {
            self.focus();
        }
    }

    fn chat_state() -> bar::BarState {
        bar::BarState {
            state: "acting".into(),
            chat: true,
            ..Default::default()
        }
    }

    /// The live call in the UI reports its state.
    fn live_state(&mut self, target: &EventLoopWindowTarget<UserEvent>, state: bar::BarState) {
        let failed = state.state == "error";
        self.native.live = !failed && state.state != "off";
        if self.native.live {
            self.show_bar(target, state);
        } else if self.native.chat.is_some() {
            self.show_bar(target, Self::chat_state());
        } else {
            self.hide_bar();
            if failed {
                self.focus();
            }
        }
    }

    /// Answer the open question; `id` `None` means whichever it is.
    fn answer(&mut self, id: Option<u64>, approved: bool, always: bool) {
        let Some((asked, reply)) = self.native.asked.take() else {
            return;
        };
        if id.is_some_and(|id| id != asked) {
            self.native.asked = Some((asked, reply));
            return;
        }
        if let Some(bar) = &mut self.native.bar {
            bar.answered(asked);
        }
        let _ = reply.send(Reply {
            approved: Some(approved),
            always: Some(always),
            ..Reply::ok()
        });
    }

    pub fn bar_action(&mut self, action: &bar::BarAction) {
        use bar::BarAction as A;
        match action {
            A::Drag => {
                if let Some(bar) = &self.native.bar {
                    bar.drag();
                }
                return;
            }
            A::Size { height } => {
                if let Some(bar) = &mut self.native.bar {
                    bar.resize(*height);
                }
                return;
            }
            A::Answer {
                id,
                approved,
                always,
            } => {
                // First the focus, then the step that needs it.
                if let Some(bar) = &self.native.bar {
                    bar.return_focus();
                }
                return self.answer(Some(*id), *approved, *always);
            }
            A::Stop | A::End => self.answer(None, false, false),
            A::Text { .. } | A::Resume | A::Mute => {}
        }
        if !matches!(action, A::End)
            && let Some(bar) = &self.native.bar
        {
            bar.return_focus();
        }
        let mut command = serde_json::json!(action);
        if self.native.live {
            self.call_ui("__pcSkydive", &[command]);
        } else if let Some(chat) = &self.native.chat {
            command["session_id"] = chat.as_str().into();
            self.call_ui("__pcChatControl", &[command]);
        }
    }

    pub fn hotkey(&self) {
        self.call_ui("__pcSkydive", &[serde_json::json!({ "action": "toggle" })]);
    }

    pub fn hotkey_taken(&self, keys: &str) {
        self.call_ui("__pcHotkeyTaken", &[keys.into()]);
    }

    fn draw(
        &mut self,
        target: &EventLoopWindowTarget<UserEvent>,
        drawing: &overlay::Drawing,
    ) -> Result<(), String> {
        if self.native.overlay.is_none() {
            if drawing.items.is_empty() {
                return Ok(());
            }
            self.native.overlay = Some(overlay::Overlay::new(
                target,
                sidecar::app_dir().join("overlay"),
                ui_debug_port().is_some(),
            )?);
        }
        if let Some(o) = &mut self.native.overlay {
            o.show(drawing);
        }
        Ok(())
    }

    /// Hide what has run out; the next moment to look again.
    pub fn tick(&mut self) -> Option<Instant> {
        let drawing = self
            .native
            .overlay
            .as_mut()
            .and_then(overlay::Overlay::tick);
        let question = self.native.bar.as_mut().and_then(bar::Bar::tick);
        if question.is_none() {
            self.native.asked = None;
        }
        [drawing, question].into_iter().flatten().min()
    }

    // ---- Requests of the backend ----

    pub fn control(&mut self, target: &EventLoopWindowTarget<UserEvent>, req: ControlRequest) {
        let limit = req.op.time_limit();
        let or_err = |r: Result<(), String>| r.map_or_else(Reply::err, |()| Reply::ok());
        let browser = &mut self.native.browser;
        let on_tab = |found: Option<u64>, act: &mut dyn FnMut(u64)| match found {
            Some(id) => {
                act(id);
                Reply::ok()
            }
            None => Reply::err("no such tab"),
        };
        let reply = match req.op {
            ControlOp::Open {
                profile,
                private,
                chat,
            } => {
                let shown = browser.open_for_backend(&profile, private, &chat, req.reply);
                return self.push_tabs(shown);
            }
            ControlOp::ChatWorks { chat, working } => {
                browser.chat_works(&chat, working);
                Reply::ok()
            }
            ControlOp::List => Reply {
                tabs: Some(browser.list()),
                ..Reply::ok()
            },
            ControlOp::Activate { target_id } => on_tab(browser.id_of(&target_id), &mut |id| {
                browser.activate_for_backend(id);
            }),
            ControlOp::Close { target_id } => {
                on_tab(browser.id_of(&target_id), &mut |id| browser.close(id))
            }
            ControlOp::CloseProfile { profile } => {
                browser.close_profile(&profile);
                Reply::ok()
            }
            ControlOp::Focus => {
                self.focus();
                Reply::ok()
            }
            ControlOp::Skydive { task } => {
                let command = serde_json::json!({ "action": "start", "text": task });
                self.call_ui("__pcSkydive", &[command]);
                Reply::ok()
            }
            ControlOp::Overlay {
                screen,
                items,
                seconds,
            } => {
                let drawing = overlay::Drawing {
                    screen,
                    items,
                    seconds,
                };
                or_err(self.draw(target, &drawing))
            }
            ControlOp::Ask {
                kind,
                app,
                sensitive,
                seconds,
            } => {
                self.answer(None, false, false);
                self.native.last_question += 1;
                let id = self.native.last_question;
                let question = bar::Question {
                    id,
                    kind,
                    app,
                    sensitive,
                    seconds,
                };
                match self.bar(target) {
                    Ok(bar) => bar.ask(question, Instant::now() + limit),
                    Err(e) => {
                        let _ = req.reply.send(Reply::err(e));
                        return;
                    }
                }
                // The reply follows with the answer.
                self.native.asked = Some((id, req.reply));
                return;
            }
            ControlOp::Control { active, session_id } => {
                self.native.chat = active.then_some(session_id);
                if !self.native.live {
                    if active {
                        self.show_bar(target, Self::chat_state());
                    } else {
                        self.hide_bar();
                    }
                }
                Reply::ok()
            }
        };
        let _ = req.reply.send(reply);
        self.push_tabs(false);
    }

    // ---- Browser tabs ----

    pub fn tab_event(&mut self, id: u64, event: browser::TabEvent) {
        use browser::TabEvent as E;
        match event {
            E::Shortcut(name) => return self.tab_shortcut(name),
            E::Annotated(record) => return self.native.browser.picture_annotation(id, record),
            E::AnnotationShot(record, jpeg) => {
                self.native.browser.end_annotation(id);
                let record = serde_json::from_str(&record).unwrap_or_default();
                self.focus();
                return self.call_ui("__pcAnnotation", &[record, jpeg.into()]);
            }
            _ => {}
        }
        let adopted = matches!(event, E::Adopt);
        let shown = self.native.browser.on_event(id, event);
        if shown || adopted {
            if let Some((url, title)) = self.native.browser.new_visit(id) {
                self.call_ui("__pcBrowserRecordVisit", &[url.into(), title.into()]);
            }
            self.push_tabs(adopted && shown);
        }
    }

    fn tab_shortcut(&mut self, name: &str) {
        let browser = &mut self.native.browser;
        match name {
            "new_tab" => {
                let home = Some(browser::HOME_URL);
                let r = browser.open(browser::USER_PROFILE, false, home);
                self.report(r.map(|_| ()));
                self.focus_ui("__pcBrowserFocusUrl", &[]);
            }
            "close_tab" => {
                if let Some(id) = browser.active_id() {
                    browser.close(id);
                }
            }
            "reopen_tab" => {
                let r = browser.reopen_closed();
                self.report(r);
            }
            "focus_url" => self.focus_ui("__pcBrowserFocusUrl", &[]),
            "command_menu" => self.focus_ui("__pcCommandMenu", &[]),
            "copy_url" => {
                let url = browser.active_url().into();
                self.focus_ui("__pcBrowserCopyUrl", &[url]);
            }
            "toggle_annotate" => self.call_ui("__pcAnnotateToggle", &[]),
            "toggle_fullscreen" => self.shortcut(name),
            other => browser.history(other),
        }
        self.push_tabs(false);
    }

    /// The page of the tab has the keyboard until the UI takes it.
    fn focus_ui(&self, name: &str, args: &[serde_json::Value]) {
        let _ = self.webview.focus();
        self.call_ui(name, args);
    }
}
