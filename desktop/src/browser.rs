//! The built-in browser: real WebView2 tabs docked over the Browser
//! panel of the UI, shared by the user and the agent.
//!
//! All tabs live in one WebView2 environment with its own data
//! directory and CDP port, separate from the app's UI. The backend
//! automates tabs over that port; the control listener (see
//! `control.rs`) opens and closes them.

use crate::UserEvent;
use crate::control::{Reply, TabInfo};
use serde::Serialize;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event_loop::EventLoopProxy;
use tao::window::Window;
use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2, ICoreWebView2Environment};
use webview2_com::{
    CallDevToolsProtocolMethodCompletedHandler, HistoryChangedEventHandler,
    SourceChangedEventHandler, take_pwstr,
};
use windows::core::{BOOL, HSTRING, PWSTR};
use wry::{
    NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows, WebViewExtWindows,
};

/// Profile of the user's own tabs.
pub const USER_PROFILE: &str = "user";
const HOME_URL: &str = "https://www.google.com";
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
}

struct Tab {
    id: u64,
    profile: String,
    private: bool,
    target_id: String,
    title: String,
    url: String,
    can_back: bool,
    can_forward: bool,
    loading: bool,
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
}

pub struct Browser {
    host: Host,
    context: WebContext,
    args: String,
    tabs: Vec<Tab>,
    active: Option<u64>,
    /// Panel rectangle in CSS pixels; `None` while it is covered or
    /// closed.
    bounds: Option<(f64, f64, f64, f64)>,
    waiting: HashMap<u64, Sender<Reply>>,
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
                    profile: popup_profile.clone(),
                    private,
                    webview,
                });
                popup.emit(id, TabEvent::Adopt);
                NewWindowResponse::Create { webview: core }
            })
    }

    /// Address/history events and the CDP target id.
    fn observe(&self, id: u64, core: &ICoreWebView2) {
        let report = {
            let host = self.clone();
            move |view: Option<ICoreWebView2>| {
                if let Some(view) = view {
                    host.emit(id, source_of(&view));
                }
            }
        };
        let on_history = report.clone();
        let mut token = 0i64;
        // SAFETY: COM calls on the UI thread with a live webview.
        unsafe {
            let _ = core.add_SourceChanged(
                &SourceChangedEventHandler::create(Box::new(move |view, _| {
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
            bounds: None,
            waiting: HashMap::new(),
        }
    }

    /// Open a tab and bring it to the front.
    pub fn open(&mut self, profile: &str, private: bool, url: Option<&str>) -> Result<u64, String> {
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
        self.insert(id, profile.to_owned(), private, webview);
        Ok(id)
    }

    /// Open a tab for the backend; the reply follows once the tab has
    /// its CDP target id.
    pub fn open_for_backend(&mut self, profile: &str, private: bool, reply: Sender<Reply>) {
        match self.open(profile, private, None) {
            Ok(id) => {
                self.waiting.insert(id, reply);
            }
            Err(e) => {
                let _ = reply.send(Reply::err(e));
            }
        }
    }

    fn insert(&mut self, id: u64, profile: String, private: bool, webview: WebView) {
        self.host.observe(id, &webview.webview());
        self.tabs.push(Tab {
            id,
            profile,
            private,
            target_id: String::new(),
            title: String::new(),
            url: String::new(),
            can_back: false,
            can_forward: false,
            loading: false,
            webview,
        });
        self.active = Some(id);
        self.layout();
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
                self.insert(p.id, p.profile, p.private, p.webview);
            }
            return true;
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
            TabEvent::Adopt => {}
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
        self.tabs.remove(index);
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

    /// A user tab in front; opens the start page when there is none.
    pub fn ensure_tab(&mut self) -> Result<(), String> {
        if self.tabs.is_empty() {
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
                _ => Ok(()),
            }
        };
    }

    pub fn set_bounds(&mut self, bounds: Option<(f64, f64, f64, f64)>) {
        self.bounds = bounds;
        self.layout();
    }

    /// Show the active tab in the panel. Hidden agent tabs are parked
    /// off-screen, hidden user tabs are suspended.
    fn layout(&self) {
        for tab in &self.tabs {
            let shown = self.bounds.filter(|_| Some(tab.id) == self.active);
            let (rect, visible) = match shown {
                Some((x, y, w, h)) => (
                    Rect {
                        position: LogicalPosition::new(x, y).into(),
                        size: LogicalSize::new(w, h).into(),
                    },
                    true,
                ),
                None => (parked(), tab.profile != USER_PROFILE),
            };
            let _ = tab.webview.set_bounds(rect);
            let _ = tab.webview.set_visible(visible);
        }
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
