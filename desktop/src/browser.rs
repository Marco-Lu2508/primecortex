//! The built-in browser: real WebView2 tabs docked over the Browser
//! panel of the UI, shared by the user and the agent.
//!
//! All tabs live in one WebView2 environment with its own data
//! directory and CDP port, separate from the app's UI. The backend
//! automates tabs over that port; the control listener (see
//! `control.rs`) opens and closes them.

use crate::UserEvent;
use crate::control::{Reply, TabInfo};
use crate::downloads;
use serde::Serialize;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use tao::event_loop::EventLoopProxy;
use tao::platform::windows::WindowExtWindows as _;
use tao::window::Window;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_BROWSING_DATA_KINDS, COREWEBVIEW2_KEY_EVENT_KIND,
    COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN, COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN,
    COREWEBVIEW2_PHYSICAL_KEY_STATUS, ICoreWebView2, ICoreWebView2_4, ICoreWebView2_13,
    ICoreWebView2Controller, ICoreWebView2Deferral, ICoreWebView2DownloadStartingEventArgs,
    ICoreWebView2Environment, ICoreWebView2Profile2,
};
use webview2_com::{
    AcceleratorKeyPressedEventHandler, CallDevToolsProtocolMethodCompletedHandler,
    ClearBrowsingDataCompletedHandler, DownloadStartingEventHandler, HistoryChangedEventHandler,
    SourceChangedEventHandler, take_pwstr,
};
use windows::core::{BOOL, HSTRING, Interface as _, PWSTR};
use wry::{
    NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows, WebViewExtWindows,
};

/// Profile of the user's own tabs.
pub const USER_PROFILE: &str = "user";
pub const HOME_URL: &str = "https://www.google.com";
/// Off-screen place for agent tabs that are not shown: they keep
/// rendering, so the agent can work while another tab is in front.
const PARKED_X: f64 = -20_000.0;
const PARKED_SIZE: (f64, f64) = (1280.0, 800.0);

/// What a tab's webview reports to the event loop.
#[derive(Debug)]
pub enum TabEvent {
    TargetId(Result<String, String>),
    Title(String),
    Source {
        url: String,
        can_back: bool,
        can_forward: bool,
    },
    Loading(bool),
    /// A popup webview was created and waits in the pending list.
    Adopt,
    /// A browser shortcut was pressed while the page had the focus.
    Shortcut(&'static str),
    /// Answer of the save dialog for a waiting download.
    SaveTo(u64, Option<PathBuf>),
    /// The annotation editor in the page has a result.
    Annotated(String),
    /// The same with the picture of the page (base64 JPEG).
    AnnotationShot(String, String),
    /// Browsing data was cleared; the tab was only opened for that.
    Cleared,
}

struct Tab {
    id: u64,
    profile: String,
    private: bool,
    /// Chat whose agent works in the tab; empty for the user's own.
    chat: String,
    target_id: String,
    title: String,
    url: String,
    can_back: bool,
    can_forward: bool,
    loading: bool,
    /// Address last written to the history.
    visited: String,
    webview: WebView,
}

/// Tab as shown in the UI strip.
#[derive(Serialize)]
struct UiTab<'a> {
    id: u64,
    title: &'a str,
    url: &'a str,
    agent: bool,
    active: bool,
    loading: bool,
    can_back: bool,
    can_forward: bool,
}

struct Popup {
    id: u64,
    /// The tab that opened it.
    opener: u64,
    profile: String,
    private: bool,
    webview: WebView,
}

/// Shared with the callbacks of every tab.
#[derive(Clone)]
struct Host {
    window: Rc<Window>,
    proxy: EventLoopProxy<UserEvent>,
    next_id: Rc<RefCell<u64>>,
    popups: Rc<RefCell<Vec<Popup>>>,
    closed: Rc<RefCell<Vec<(String, bool)>>>,
    downloads: Rc<RefCell<Downloads>>,
    waiting_downloads: Rc<RefCell<HashMap<u64, WaitingDownload>>>,
    /// Secret of the annotation editor that is open; pages without it
    /// are not listened to.
    annotating: Rc<RefCell<Option<String>>>,
}

type WaitingDownload = (
    ICoreWebView2DownloadStartingEventArgs,
    ICoreWebView2Deferral,
);

#[derive(Debug, Clone, Default)]
pub struct Downloads {
    /// Empty: the system's download folder.
    pub dir: String,
    pub ask: bool,
}

pub struct Browser {
    host: Host,
    context: WebContext,
    args: String,
    tabs: Vec<Tab>,
    active: Option<u64>,
    /// The chat on screen. Tabs of other chats stay in the background.
    /// `None` until the UI has said which one it is.
    viewing: Option<String>,
    /// The tab each chat's agent used last.
    last_of_chat: HashMap<String, u64>,
    /// Chats without a running turn: their hidden tabs may pause.
    resting: HashSet<String>,
    /// Panel rectangle (left, top, width, height) in screen pixels;
    /// `None` while it is covered or closed.
    bounds: Option<[f64; 4]>,
    waiting: HashMap<u64, Sender<Reply>>,
}

/// `panel` cut to a window of `width` x `height`: a page never reaches
/// out of the visible area.
fn inside([x, y, w, h]: [f64; 4], width: f64, height: f64) -> [f64; 4] {
    let (x, y) = (x.max(0.0).round(), y.max(0.0).round());
    [
        x,
        y,
        w.round().min(width - x).max(1.0),
        h.round().min(height - y).max(1.0),
    ]
}

/// Whether a tab of `chat` belongs to the chat on screen. Tabs without a
/// chat always do; a subagent's id starts with that of its chat.
fn in_view(chat: &str, viewing: Option<&str>) -> bool {
    chat.is_empty() || viewing.is_none_or(|v| !v.is_empty() && chat.starts_with(v))
}

/// Whether a hidden tab must keep running.
fn works_hidden(profile: &str, chat: &str, resting: &HashSet<String>) -> bool {
    if chat.is_empty() {
        return profile != USER_PROFILE;
    }
    !resting.contains(chat)
}

fn allowed_url(url: &str) -> bool {
    ["http://", "https://", "about:", "blob:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
}

impl Host {
    fn emit(&self, id: u64, event: TabEvent) {
        let _ = self.proxy.send_event(UserEvent::Tab(id, event));
    }

    fn new_id(&self) -> u64 {
        let mut next = self.next_id.borrow_mut();
        *next += 1;
        *next
    }

    /// Settings and callbacks common to normal tabs and popups.
    fn equip<'a>(
        &self,
        builder: WebViewBuilder<'a>,
        id: u64,
        profile: &str,
        private: bool,
    ) -> WebViewBuilder<'a> {
        let (title, load, popup) = (self.clone(), self.clone(), self.clone());
        let popup_profile = profile.to_owned();
        builder
            .with_profile_name(profile)
            .with_incognito(private)
            .with_focused(false)
            .with_bounds(parked())
            .with_navigation_handler(|url| allowed_url(&url))
            .with_ipc_handler({
                let host = self.clone();
                move |req| {
                    let secret = host.annotating.borrow().clone();
                    if let Some(secret) = secret
                        && serde_json::from_str::<serde_json::Value>(req.body())
                            .is_ok_and(|v| v["nonce"] == secret.as_str())
                    {
                        *host.annotating.borrow_mut() = None;
                        host.emit(id, TabEvent::Annotated(req.body().to_owned()));
                    }
                }
            })
            .with_document_title_changed_handler(move |t| title.emit(id, TabEvent::Title(t)))
            .with_on_page_load_handler(move |event, _| {
                load.emit(
                    id,
                    TabEvent::Loading(matches!(event, PageLoadEvent::Started)),
                );
            })
            // `window.open` and target=_blank become tabs. The webview is
            // handed back to the opener, so login popups can report home.
            .with_new_window_req_handler(move |url, features| {
                if !allowed_url(&url) {
                    return NewWindowResponse::Deny;
                }
                let opener = id;
                let id = popup.new_id();
                let builder =
                    WebViewBuilder::new().with_environment(features.opener.environment.clone());
                let built = popup
                    .equip(builder, id, &popup_profile, private)
                    .build_as_child(&*popup.window);
                let Ok(webview) = built else {
                    return NewWindowResponse::Deny;
                };
                let core = webview.webview();
                popup.popups.borrow_mut().push(Popup {
                    id,
                    opener,
                    profile: popup_profile.clone(),
                    private,
                    webview,
                });
                popup.emit(id, TabEvent::Adopt);
                NewWindowResponse::Create { webview: core }
            })
    }

    /// Address/history events and the CDP target id.
    fn observe(
        &self,
        id: u64,
        profile: &str,
        core: &ICoreWebView2,
        controller: &ICoreWebView2Controller,
    ) {
        let report = {
            let host = self.clone();
            move |view: Option<ICoreWebView2>| {
                if let Some(view) = view {
                    host.emit(id, source_of(&view));
                }
            }
        };
        let on_history = report.clone();
        let starting = self.clone();
        let mut token = 0i64;
        // SAFETY: COM calls on the UI thread with a live webview.
        unsafe {
            let _ = core.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |view, args| {
                    let mut new_page = BOOL(0);
                    if let Some(args) = args {
                        let _ = args.IsNewDocument(&mut new_page);
                    }
                    // The address changes before the page is there; until
                    // then the tab still has the title of the last one.
                    if new_page.as_bool() {
                        starting.emit(id, TabEvent::Loading(true));
                    }
                    report(view);
                    Ok(())
                })),
                &mut token,
            );
            let _ = core.add_HistoryChanged(
                &HistoryChangedEventHandler::create(Box::new(move |view, _| {
                    on_history(view);
                    Ok(())
                })),
                &mut token,
            );
        }
        // Shortcuts while the page has the focus.
        let host = self.clone();
        let on_key = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
            let Some(args) = args else { return Ok(()) };
            let (mut key, mut kind) = (0u32, COREWEBVIEW2_KEY_EVENT_KIND(0));
            let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
            // SAFETY: out-pointers live for the calls.
            unsafe {
                args.VirtualKey(&mut key)?;
                args.KeyEventKind(&mut kind)?;
                args.PhysicalKeyStatus(&mut status)?;
            }
            let pressed = kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN;
            if pressed && let Some(name) = shortcut_name(key, down(0x11), down(0x10), down(0x12)) {
                // SAFETY: live event arguments.
                unsafe { args.SetHandled(true)? };
                // Holding the keys must not open one tab after another.
                if !status.WasKeyDown.as_bool() {
                    host.emit(id, TabEvent::Shortcut(name));
                }
            }
            Ok(())
        }));
        // SAFETY: as above.
        let _ = unsafe { controller.add_AcceleratorKeyPressed(&on_key, &mut token) };
        if let Ok(core) = core.cast::<ICoreWebView2_4>() {
            let host = self.clone();
            // The agent does not wait in a dialog for the user.
            let may_ask = profile == USER_PROFILE;
            let on_download = DownloadStartingEventHandler::create(Box::new(move |_, args| {
                args.map_or(Ok(()), |args| host.place_download(id, args, may_ask))
            }));
            // SAFETY: as above.
            let _ = unsafe { core.add_DownloadStarting(&on_download, &mut token) };
        }
        let (done, failed) = (self.clone(), self.clone());
        let handler =
            CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |code, json| {
                let result = code.map_err(|e| e.to_string()).and_then(|()| {
                    serde_json::from_str::<serde_json::Value>(&json)
                        .ok()
                        .and_then(|v| v["targetInfo"]["targetId"].as_str().map(str::to_owned))
                        .ok_or_else(|| "no target id".to_owned())
                });
                done.emit(id, TabEvent::TargetId(result));
                Ok(())
            }));
        // SAFETY: as above.
        let sent = unsafe {
            core.CallDevToolsProtocolMethod(
                &HSTRING::from("Target.getTargetInfo"),
                &HSTRING::from("{}"),
                &handler,
            )
        };
        if let Err(e) = sent {
            failed.emit(id, TabEvent::TargetId(Err(e.to_string())));
        }
    }
}

impl Host {
    /// Apply the settings to a file that is about to be saved.
    fn place_download(
        &self,
        id: u64,
        args: ICoreWebView2DownloadStartingEventArgs,
        may_ask: bool,
    ) -> windows::core::Result<()> {
        let mut settings = self.downloads.borrow().clone();
        settings.ask &= may_ask;
        if !settings.ask && settings.dir.is_empty() {
            return Ok(());
        }
        let mut path = PWSTR::null();
        // SAFETY: live event arguments; `take_pwstr` frees the string.
        let suggested = PathBuf::from(unsafe {
            args.ResultFilePath(&mut path)?;
            take_pwstr(path)
        });
        let name = suggested.file_name().unwrap_or_default().to_string_lossy();
        let place = if settings.dir.is_empty() {
            suggested.clone()
        } else {
            let dir = PathBuf::from(&settings.dir);
            // Unusable folder: keep WebView2's choice, never lose the file.
            if std::fs::create_dir_all(&dir).is_err() {
                return Ok(());
            }
            downloads::free_path(&dir, &name)
        };
        if settings.ask {
            // SAFETY: live event arguments.
            let deferral = unsafe { args.GetDeferral()? };
            let download = self.new_id();
            self.waiting_downloads
                .borrow_mut()
                .insert(download, (args, deferral));
            downloads::ask_for_place(self.window.hwnd(), place, self.proxy.clone(), id, download);
        } else {
            // SAFETY: as above.
            unsafe { args.SetResultFilePath(&HSTRING::from(place.as_path()))? };
        }
        Ok(())
    }
}

fn source_of(view: &ICoreWebView2) -> TabEvent {
    let mut url = PWSTR::null();
    let (mut back, mut forward) = (BOOL(0), BOOL(0));
    // SAFETY: out-pointers live for the calls; `take_pwstr` frees the string.
    let url = unsafe {
        let _ = view.CanGoBack(&mut back);
        let _ = view.CanGoForward(&mut forward);
        match view.Source(&mut url) {
            Ok(()) => take_pwstr(url),
            Err(_) => String::new(),
        }
    };
    TabEvent::Source {
        url,
        can_back: back.as_bool(),
        can_forward: forward.as_bool(),
    }
}

fn parked() -> Rect {
    Rect {
        position: LogicalPosition::new(PARKED_X, 0.0).into(),
        size: LogicalSize::new(PARKED_SIZE.0, PARKED_SIZE.1).into(),
    }
}

impl Browser {
    pub fn new(
        window: Rc<Window>,
        proxy: EventLoopProxy<UserEvent>,
        data_dir: PathBuf,
        cdp_port: u16,
    ) -> Self {
        Self {
            host: Host {
                window,
                proxy,
                next_id: Rc::new(RefCell::new(0)),
                popups: Rc::new(RefCell::new(Vec::new())),
                closed: Rc::default(),
                downloads: Rc::default(),
                waiting_downloads: Rc::default(),
                annotating: Rc::default(),
            },
            context: WebContext::new(Some(data_dir)),
            // No --remote-allow-origins: web pages cannot reach the port.
            args: format!(
                "--disable-features=msWebOOUI,msPdfOOUI,CalculateNativeWinOcclusion \
                 --disable-background-timer-throttling \
                 --disable-renderer-backgrounding \
                 --remote-debugging-port={cdp_port}"
            ),
            tabs: Vec::new(),
            active: None,
            viewing: None,
            last_of_chat: HashMap::new(),
            resting: HashSet::new(),
            bounds: None,
            waiting: HashMap::new(),
        }
    }

    /// Open a tab and bring it to the front.
    pub fn open(&mut self, profile: &str, private: bool, url: Option<&str>) -> Result<u64, String> {
        self.open_for(profile, private, url, "")
    }

    fn open_for(
        &mut self,
        profile: &str,
        private: bool,
        url: Option<&str>,
        chat: &str,
    ) -> Result<u64, String> {
        let id = self.host.new_id();
        let environment: Option<ICoreWebView2Environment> =
            self.tabs.first().map(|t| t.webview.environment());
        let builder = match environment {
            Some(env) => WebViewBuilder::new().with_environment(env),
            None => WebViewBuilder::new_with_web_context(&mut self.context)
                .with_additional_browser_args(self.args.as_str()),
        };
        let webview = self
            .host
            .equip(builder, id, profile, private)
            .with_url(url.filter(|u| allowed_url(u)).unwrap_or("about:blank"))
            .build_as_child(&*self.host.window)
            .map_err(|e| format!("The browser could not start: {e}"))?;
        self.insert(id, profile.to_owned(), private, chat, webview);
        Ok(id)
    }

    /// Open a tab for the backend; the reply follows once the tab has
    /// its CDP target id. Returns whether the user sees the tab.
    pub fn open_for_backend(
        &mut self,
        profile: &str,
        private: bool,
        chat: &str,
        reply: Sender<Reply>,
    ) -> bool {
        match self.open_for(profile, private, None, chat) {
            Ok(id) => {
                self.waiting.insert(id, reply);
                self.active == Some(id)
            }
            Err(e) => {
                let _ = reply.send(Reply::err(e));
                false
            }
        }
    }

    /// The agent goes on in `id`. The tab comes to the front when the
    /// user is looking at its chat.
    fn agent_uses(&mut self, id: u64) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else {
            return;
        };
        if !tab.chat.is_empty() {
            self.last_of_chat.insert(tab.chat.clone(), id);
        }
        if in_view(&tab.chat, self.viewing.as_deref()) {
            self.active = Some(id);
        }
        self.layout();
    }

    pub fn activate_for_backend(&mut self, id: u64) {
        self.agent_uses(id);
    }

    /// The user looks at another chat: show the tab of its agent.
    pub fn view_chat(&mut self, chat: &str) {
        if self.viewing.as_deref() == Some(chat) {
            return;
        }
        self.viewing = Some(chat.to_owned());
        let last = self.last_of_chat.get(chat).copied();
        if let Some(id) = last.filter(|id| self.tabs.iter().any(|t| t.id == *id)) {
            self.active = Some(id);
        }
        self.layout();
    }

    pub fn chat_works(&mut self, chat: &str, working: bool) {
        if working {
            self.resting.remove(chat);
        } else {
            self.resting.insert(chat.to_owned());
        }
        self.layout();
    }

    fn insert(&mut self, id: u64, profile: String, private: bool, chat: &str, webview: WebView) {
        let controller = webview.controller();
        self.host
            .observe(id, &profile, &webview.webview(), &controller);
        self.tabs.push(Tab {
            id,
            profile,
            private,
            chat: chat.to_owned(),
            target_id: String::new(),
            title: String::new(),
            url: String::new(),
            can_back: false,
            can_forward: false,
            loading: false,
            visited: String::new(),
            webview,
        });
        self.agent_uses(id);
    }

    /// Apply a tab event; `true` when the UI strip must be refreshed.
    pub fn on_event(&mut self, id: u64, event: TabEvent) -> bool {
        if matches!(event, TabEvent::Adopt) {
            let popup = {
                let mut popups = self.host.popups.borrow_mut();
                popups
                    .iter()
                    .position(|p| p.id == id)
                    .map(|i| popups.remove(i))
            };
            if let Some(p) = popup {
                let opener = self.tabs.iter().find(|t| t.id == p.opener);
                let chat = opener.map(|t| t.chat.clone()).unwrap_or_default();
                self.insert(p.id, p.profile, p.private, &chat, p.webview);
                return self.active == Some(id);
            }
            return false;
        }
        if let TabEvent::SaveTo(download, place) = event {
            self.finish_download(download, place);
            return false;
        }
        let Some(tab) = self.tabs.iter_mut().find(|t| t.id == id) else {
            return false;
        };
        match event {
            TabEvent::TargetId(result) => {
                let reply = match result {
                    Ok(target) => {
                        tab.target_id.clone_from(&target);
                        Reply {
                            target_id: Some(target),
                            ..Reply::ok()
                        }
                    }
                    Err(e) => Reply::err(format!("The tab has no automation id: {e}")),
                };
                if let Some(tx) = self.waiting.remove(&id) {
                    let _ = tx.send(reply);
                }
                return false;
            }
            TabEvent::Title(title) => tab.title = title,
            TabEvent::Source {
                url,
                can_back,
                can_forward,
            } => {
                tab.url = url;
                tab.can_back = can_back;
                tab.can_forward = can_forward;
            }
            TabEvent::Loading(loading) => tab.loading = loading,
            TabEvent::Cleared => {
                self.close(id);
                return true;
            }
            // Handled by the app or before this match.
            TabEvent::Adopt
            | TabEvent::Shortcut(_)
            | TabEvent::SaveTo(..)
            | TabEvent::Annotated(_)
            | TabEvent::AnnotationShot(..) => return false,
        }
        true
    }

    pub fn activate(&mut self, id: u64) {
        if self.tabs.iter().any(|t| t.id == id) {
            self.active = Some(id);
            self.layout();
        }
    }

    pub fn close(&mut self, id: u64) {
        let Some(index) = self.tabs.iter().position(|t| t.id == id) else {
            return;
        };
        let closed_tab = self.tabs.remove(index);
        self.last_of_chat.retain(|_, tab| *tab != id);
        if closed_tab.profile == USER_PROFILE
            && !closed_tab.url.is_empty()
            && closed_tab.url != "about:blank"
        {
            let mut stack = self.host.closed.borrow_mut();
            stack.push((closed_tab.url.clone(), closed_tab.private));
            while stack.len() > 20 {
                stack.remove(0);
            }
        }
        if let Some(tx) = self.waiting.remove(&id) {
            let _ = tx.send(Reply::err("The tab was closed."));
        }
        if self.active == Some(id) {
            self.active = self
                .tabs
                .get(index)
                .or_else(|| self.tabs.last())
                .map(|t| t.id);
        }
        self.layout();
    }

    pub fn close_profile(&mut self, profile: &str) {
        let ids: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.profile == profile)
            .map(|t| t.id)
            .collect();
        for id in ids {
            self.close(id);
        }
    }

    pub fn id_of(&self, target_id: &str) -> Option<u64> {
        let found = |t: &&Tab| !target_id.is_empty() && t.target_id == target_id;
        self.tabs.iter().find(found).map(|t| t.id)
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|t| Some(t.id) == self.active)
    }

    /// Load `url` in the active tab, or in a new one without tabs.
    pub fn navigate(&mut self, url: &str) -> Result<(), String> {
        if !allowed_url(url) {
            return Err("Only web addresses can be opened here.".into());
        }
        match self.active_tab() {
            Some(tab) => tab.webview.load_url(url).map_err(|e| e.to_string()),
            None => self.open(USER_PROFILE, false, Some(url)).map(|_| ()),
        }
    }

    /// A tab in front; opens the start page when there is none, or only
    /// tabs in which other chats work in the background.
    pub fn ensure_tab(&mut self) -> Result<(), String> {
        if self.active.is_none() {
            self.open(USER_PROFILE, false, Some(HOME_URL))?;
        }
        Ok(())
    }

    pub fn history(&self, action: &str) {
        let Some(tab) = self.active_tab() else {
            return;
        };
        let core = tab.webview.webview();
        // SAFETY: COM calls on the UI thread with a live webview.
        let _ = unsafe {
            match action {
                "back" => core.GoBack(),
                "forward" => core.GoForward(),
                "reload" => core.Reload(),
                "reload_hard" => {
                    let ignored =
                        CallDevToolsProtocolMethodCompletedHandler::create(Box::new(|_, _| Ok(())));
                    core.CallDevToolsProtocolMethod(
                        &HSTRING::from("Page.reload"),
                        &HSTRING::from(r#"{"ignoreCache":true}"#),
                        &ignored,
                    )
                }
                "devtools" => core.OpenDevToolsWindow(),
                _ => Ok(()),
            }
        };
    }

    pub fn set_bounds(&mut self, bounds: Option<[f64; 4]>) {
        self.bounds = bounds;
        self.layout();
    }

    /// Show the active tab in the panel. Hidden tabs in which an agent
    /// works are parked off-screen and keep running: a tab that is not
    /// visible is not drawn, and the agent would wait for it forever.
    /// Other hidden tabs are suspended.
    fn layout(&self) {
        let window = self.host.window.inner_size();
        for tab in &self.tabs {
            let shown = self.bounds.filter(|_| Some(tab.id) == self.active);
            let (rect, visible) = match shown {
                Some(panel) => {
                    let [x, y, w, h] = inside(panel, window.width.into(), window.height.into());
                    let rect = Rect {
                        position: PhysicalPosition::new(x, y).into(),
                        size: PhysicalSize::new(w, h).into(),
                    };
                    (rect, true)
                }
                None => (
                    parked(),
                    works_hidden(&tab.profile, &tab.chat, &self.resting),
                ),
            };
            let _ = tab.webview.set_bounds(rect);
            let _ = tab.webview.set_visible(visible);
        }
    }

    /// Reopen the most recently closed user tab (Ctrl+Shift+T).
    pub fn reopen_closed(&mut self) -> Result<(), String> {
        let next = self.host.closed.borrow_mut().pop();
        match next {
            Some((url, private)) => self.open(USER_PROFILE, private, Some(&url)).map(|_| ()),
            None => Ok(()),
        }
    }

    /// Clear the user's cookies, cache and so on since `since_ms` (Unix
    /// time, 0: everything). `kinds` are the names of the settings page.
    pub fn clear_data(&mut self, kinds: &[String], since_ms: u64) -> Result<(), String> {
        let kinds = kinds.iter().fold(0, |all, kind| all | data_kind(kind));
        if kinds == 0 {
            return Ok(());
        }
        // The data belongs to the profile, which only a tab can reach.
        let open = self.tabs.iter().find(|t| t.profile == USER_PROFILE);
        let (id, temporary) = match open {
            Some(t) => (t.id, false),
            None => (self.open(USER_PROFILE, false, None)?, true),
        };
        let host = self.host.clone();
        let done = ClearBrowsingDataCompletedHandler::create(Box::new(move |_| {
            if temporary {
                host.emit(id, TabEvent::Cleared);
            }
            Ok(())
        }));
        let tab = self.tabs.iter().find(|t| t.id == id).ok_or("no tab")?;
        // SAFETY: COM calls on the UI thread with a live webview.
        unsafe {
            tab.webview
                .webview()
                .cast::<ICoreWebView2_13>()
                .and_then(|core| core.Profile())
                .and_then(|p| p.cast::<ICoreWebView2Profile2>())
                .and_then(|p| {
                    p.ClearBrowsingDataInTimeRange(
                        COREWEBVIEW2_BROWSING_DATA_KINDS(kinds),
                        since_ms as f64 / 1000.0,
                        // Year 9999.
                        253_402_300_799.0,
                        &done,
                    )
                })
                .map_err(|e| e.to_string())
        }
    }

    pub fn set_downloads(&self, downloads: Downloads) {
        *self.host.downloads.borrow_mut() = downloads;
    }

    fn finish_download(&self, download: u64, place: Option<PathBuf>) {
        let waiting = self.host.waiting_downloads.borrow_mut().remove(&download);
        let Some((args, deferral)) = waiting else {
            return;
        };
        // SAFETY: the deferral kept the arguments alive.
        unsafe {
            let _ = match place {
                Some(path) => args.SetResultFilePath(&HSTRING::from(path.as_path())),
                None => args.SetCancel(true),
            };
            let _ = deferral.Complete();
        }
    }

    /// Run the annotation editor in the page in front. It answers with
    /// `secret`; running it again closes it.
    pub fn annotate(&self, script: &str, secret: &str) {
        if let Some(tab) = self.active_tab() {
            *self.host.annotating.borrow_mut() = Some(secret.to_owned());
            let _ = tab.webview.evaluate_script(script);
        }
    }

    /// Add the picture of the page to an annotation, marks included.
    pub fn picture_annotation(&self, id: u64, record: String) {
        let Some(tab) = self.tabs.iter().find(|t| t.id == id) else {
            return;
        };
        let host = self.host.clone();
        let sent = record.clone();
        let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |_, json| {
            let shot = serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|v| v["data"].as_str().map(str::to_owned));
            let event = TabEvent::AnnotationShot(sent.clone(), shot.unwrap_or_default());
            host.emit(id, event);
            Ok(())
        }));
        // SAFETY: COM call on the UI thread with a live webview.
        let started = unsafe {
            tab.webview.webview().CallDevToolsProtocolMethod(
                &HSTRING::from("Page.captureScreenshot"),
                &HSTRING::from(r#"{"format":"jpeg","quality":85}"#),
                &done,
            )
        };
        if started.is_err() {
            self.host
                .emit(id, TabEvent::AnnotationShot(record, String::new()));
        }
    }

    /// Take the marks away once the picture is there.
    pub fn end_annotation(&self, id: u64) {
        if let Some(tab) = self.tabs.iter().find(|t| t.id == id) {
            let _ = tab
                .webview
                .evaluate_script("window[Symbol.for(\"pc.annotate\")]?.close()");
        }
    }

    /// Address and title of a page the user has just reached; each page
    /// is reported once, with its own title.
    pub fn new_visit(&mut self, id: u64) -> Option<(String, String)> {
        let tab = self.tabs.iter_mut().find(|t| t.id == id)?;
        let new = tab.profile == USER_PROFILE
            && !tab.private
            && !tab.loading
            && tab.url.starts_with("http")
            && tab.url != tab.visited;
        new.then(|| {
            tab.visited.clone_from(&tab.url);
            (tab.url.clone(), tab.title.clone())
        })
    }

    /// Copy of the active tab's URL (Ctrl+Shift+C).
    pub fn active_url(&self) -> String {
        self.active_tab().map(|t| t.url.clone()).unwrap_or_default()
    }

    /// Id of the front tab.
    pub fn active_id(&self) -> Option<u64> {
        self.active
    }

    /// Tabs for the backend.
    pub fn list(&self) -> Vec<TabInfo> {
        self.tabs
            .iter()
            .filter(|t| !t.target_id.is_empty())
            .map(|t| TabInfo {
                target_id: t.target_id.clone(),
                profile: t.profile.clone(),
                title: t.title.clone(),
                url: t.url.clone(),
                active: Some(t.id) == self.active,
            })
            .collect()
    }

    /// Tabs for the UI, as JSON.
    pub fn ui_state(&self) -> String {
        let tabs: Vec<UiTab<'_>> = self
            .tabs
            .iter()
            .map(|t| UiTab {
                id: t.id,
                title: &t.title,
                url: if t.url == "about:blank" { "" } else { &t.url },
                agent: t.private,
                active: Some(t.id) == self.active,
                loading: t.loading,
                can_back: t.can_back,
                can_forward: t.can_forward,
            })
            .collect();
        serde_json::to_string(&tabs).unwrap_or_else(|_| "[]".into())
    }
}

/// Whether a virtual key is currently down (SAFETY: user32 read-only).
fn down(vk: i32) -> bool {
    // SAFETY: GetAsyncKeyState with a plain VK code.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(vk) < 0 }
}

/// Names of the kinds of browsing data on the settings page.
fn data_kind(name: &str) -> i32 {
    use webview2_com::Microsoft::Web::WebView2::Win32 as w;
    match name {
        "cookies" => w::COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_SITE.0,
        "cache" => w::COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE.0,
        "history" => {
            w::COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY.0
                | w::COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY.0
        }
        _ => 0,
    }
}

/// Browser shortcuts; everything else stays with the page.
fn shortcut_name(key: u32, ctrl: bool, shift: bool, alt: bool) -> Option<&'static str> {
    Some(match (ctrl, shift, alt, key) {
        (true, false, false, 0x54) => "new_tab",            // T
        (true, false, false, 0x57) => "close_tab",          // W
        (true, true, false, 0x54) => "reopen_tab",          // T
        (true, false, false, 0x4C) => "focus_url",          // L
        (true, false, false, 0x4B) => "command_menu",       // K
        (false, false, true, 0x25) => "back",               // Left
        (false, false, true, 0x27) => "forward",            // Right
        (true, false, false, 0x52) => "reload",             // R
        (true, true, false, 0x52) => "reload_hard",         // R
        (true, true, false, 0x43) => "copy_url",            // C
        (true, true, false, 0xBE) => "toggle_annotate",     // Period
        (false, false, false, 0x7A) => "toggle_fullscreen", // F11
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_keep_their_own_shortcuts() {
        assert_eq!(shortcut_name(0x54, true, false, false), Some("new_tab"));
        assert_eq!(shortcut_name(0x54, false, false, false), None);
        // AltGr is Ctrl+Alt.
        assert_eq!(shortcut_name(0x4C, true, false, true), None);
        assert_eq!(shortcut_name(0x43, true, false, false), None, "copy");
    }

    #[test]
    fn only_the_chat_on_screen_brings_its_tab_to_the_front() {
        assert!(in_view("", Some("chat-b")), "the user's own tab");
        assert!(in_view("chat-a", None), "the UI has not started yet");
        assert!(in_view("chat-a", Some("chat-a")));
        assert!(in_view("chat-a-run1", Some("chat-a")), "a subagent");
        assert!(!in_view("chat-a", Some("chat-b")));
        assert!(!in_view("chat-a", Some("")), "no chat is open");
    }

    #[test]
    fn a_working_agent_keeps_its_hidden_tab_running() {
        let resting = HashSet::from(["done".to_owned()]);
        assert!(works_hidden(USER_PROFILE, "busy", &resting));
        assert!(!works_hidden(USER_PROFILE, "done", &resting));
        assert!(!works_hidden(USER_PROFILE, "", &resting));
        assert!(works_hidden("agent", "", &resting));
    }

    #[test]
    fn a_page_never_reaches_out_of_the_window() {
        let window = (1920.0, 1080.0);
        let cut = |panel| inside(panel, window.0, window.1);
        assert_eq!(
            cut([1036.0, 128.0, 884.0, 952.0]),
            [1036.0, 128.0, 884.0, 952.0]
        );
        assert_eq!(
            cut([1036.0, 128.0, 1400.0, 2000.0]),
            [1036.0, 128.0, 884.0, 952.0]
        );
        assert_eq!(cut([2000.0, 0.0, 400.0, 400.0])[2], 1.0);
    }
}
