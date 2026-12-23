#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! PrimeCortex desktop app (`tao` + `wry`).
//!
//! One native window renders the same UI as the web version, served by
//! the bundled backend. On Windows the Browser panel holds real
//! WebView2 tabs (`browser.rs`) that the agent can drive as well; on
//! other systems the panel shows the backend's own Chromium.

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "C" {}

#[cfg(windows)]
mod bar;
#[cfg(windows)]
mod browser;
mod control;
#[cfg(windows)]
mod overlay;
mod sidecar;
mod updater;

use control::{ControlOp, ControlRequest, Reply};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::rc::Rc;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Window, WindowBuilder},
};
use wry::{NewWindowResponse, WebContext, WebView, WebViewBuilder};

#[derive(Debug)]
pub enum UserEvent {
    BackendReady(String),
    BackendFailed(String),
    Ipc(String),
    Control(ControlRequest),
    OpenLink(String),
    UpdateAvailable(updater::UpdateInfo),
    #[cfg(windows)]
    Tab(u64, browser::TabEvent),
    #[cfg(windows)]
    Bar(bar::BarAction),
    #[cfg(windows)]
    Hotkey,
}

/// Messages of the UI (`js/native-browser.js`).
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "type")]
enum IpcMsg {
    #[serde(rename = "browser_bounds")]
    Bounds {
        visible: bool,
        #[serde(default)]
        x: f64,
        #[serde(default)]
        y: f64,
        #[serde(default)]
        w: f64,
        #[serde(default)]
        h: f64,
    },
    /// The panel was opened: show a tab and report the state.
    #[serde(rename = "browser_show")]
    Show,
    #[serde(rename = "browser_navigate")]
    Navigate { url: String },
    #[serde(rename = "browser_action")]
    Action { action: String },
    #[serde(rename = "browser_new_tab")]
    NewTab {
        #[serde(default)]
        url: Option<String>,
    },
    #[serde(rename = "browser_activate")]
    Activate { id: u64 },
    #[serde(rename = "browser_close")]
    Close { id: u64 },
    /// Answer to a download folder question (row B3): chosen path or cancel.
    #[serde(rename = "browser_download_answer")]
    DownloadAnswer {
        #[serde(default)]
        path: Option<String>,
    },
    /// Annotate toggle from the toolbar (row B7/B13 mirrors).
    #[serde(rename = "browser_annotate")]
    Annotate,
    /// "I'm done" on the sign-in bar (row B12).
    #[serde(rename = "browser_signin_done")]
    SigninDone { host: String },
    /// The app is needed, for example for an approval.
    #[serde(rename = "focus_app")]
    FocusApp,
    /// Desktop control changed; drives the floating bar.
    #[cfg(windows)]
    #[serde(rename = "skydive_state")]
    Skydive(bar::BarState),
}

/// Port and token of the running app, for a second launch.
#[derive(Serialize, Deserialize)]
struct Instance {
    port: u16,
    token: String,
}

fn instance_path() -> PathBuf {
    sidecar::app_dir().join("instance.json")
}

/// Hand over to an app that is already running.
fn focus_running_instance() -> bool {
    std::fs::read_to_string(instance_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Instance>(&s).ok())
        .is_some_and(|i| control::send(i.port, &i.token, "focus").is_ok())
}

fn write_instance(instance: &Instance) -> std::io::Result<()> {
    use std::io::Write as _;
    let path = instance_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)?
        .write_all(serde_json::to_string(instance)?.as_bytes())
}

const SPLASH_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  html, body {
    margin: 0; height: 100%;
    background: #0c0d10; color: #f3f4f6;
    font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    display: flex; align-items: center; justify-content: center;
  }
  .box { text-align: center; }
  .logo {
    width: 52px; height: 52px; margin: 0 auto 14px; border-radius: 14px;
    background: linear-gradient(145deg, #d98a5f, #9e5633);
    display: flex; align-items: center; justify-content: center;
    font-weight: 700; font-size: 24px; color: #120d0b;
  }
  .spin {
    width: 22px; height: 22px; margin: 14px auto 0;
    border: 2.5px solid #252934; border-top-color: #d98a5f;
    border-radius: 50%; animation: s 0.75s linear infinite;
  }
  @keyframes s { to { transform: rotate(360deg); } }
  p { color: #969eb0; font-size: 13px; margin: 6px 0 0; }
</style>
</head>
<body>
  <div class="box">
    <div class="logo">P</div>
    <strong>PrimeCortex</strong>
    <p>Starting workspace…</p>
    <div class="spin"></div>
  </div>
</body>
</html>"#;

/// Marks the page as running inside the app.
const DESKTOP_FLAG_JS: &str = if cfg!(windows) {
    "window.__pcDesktop = true; window.__pcNativeBrowser = true;"
} else {
    "window.__pcDesktop = true;"
};

/// Gives the key that allows privileged settings to the app's own page.
/// WebView2 also runs this in frames (agent-made previews) and after a
/// navigation, so the script checks where it is.
fn owner_key_js(key: &str) -> String {
    format!(
        "if (window === window.top && location.hostname === \"{}\") window.__pcOwnerKey = \"{key}\";",
        sidecar::DEFAULT_HOST
    )
}

fn random_key() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn error_html(msg: &str) -> String {
    let m = escape_html(msg);
    let log = escape_html(&sidecar::app_dir().join("backend.log").to_string_lossy());
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><style>
html,body{{margin:0;height:100%;background:#0c0d10;color:#f3f4f6;font-family:Inter,system-ui,sans-serif;display:flex;align-items:center;justify-content:center}}
.card{{max-width:640px;padding:30px;border-radius:14px;background:#14161c;border:1px solid #252934}}
h2{{margin:0 0 8px;color:#d98a5f}}p{{font-size:13px;color:#969eb0;line-height:1.5}}
pre{{white-space:pre-wrap;word-break:break-word;font-size:12px;max-height:50vh;overflow:auto;background:#0c0d10;padding:12px;border-radius:8px}}
</style></head><body><div class="card"><h2>PrimeCortex could not start</h2>
<pre>{m}</pre><p>Log file: {log}</p>
</div></body></html>"#
    )
}

fn load_app_icon() -> Option<tao::window::Icon> {
    let bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?;
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    tao::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

/// Open a link outside the app (systems without the built-in browser).
#[cfg(not(windows))]
fn open_external(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener).arg(url).spawn();
}

fn is_web_url(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn update_banner_js(info: &updater::UpdateInfo) -> String {
    let url = info.download_url.as_deref().unwrap_or(&info.release_url);
    let data = serde_json::json!({ "version": info.latest_version, "url": url });
    format!(
        r#"((d) => {{
  if (document.getElementById("pc-update-banner")) return;
  const b = document.createElement("div");
  b.id = "pc-update-banner";
  b.style.cssText = "position:fixed;bottom:14px;left:50%;transform:translateX(-50%);z-index:99999;background:#1a1816;color:#f3f4f6;border:1px solid #d98a5f;border-radius:10px;padding:10px 14px;font:13px/1.4 system-ui,sans-serif;display:flex;align-items:center;gap:10px;box-shadow:0 8px 24px rgba(0,0,0,.45)";
  const text = document.createElement("span");
  text.textContent = "PrimeCortex " + d.version;
  const link = document.createElement("a");
  link.href = d.url; link.target = "_blank"; link.textContent = "Download";
  link.style.cssText = "color:#d98a5f;font-weight:600;text-decoration:none";
  const close = document.createElement("button");
  close.textContent = "×";
  close.style.cssText = "background:none;border:0;color:#969eb0;cursor:pointer;font-size:15px";
  close.onclick = () => b.remove();
  b.append(text, link, close);
  document.body.appendChild(b);
}})({data})"#
    )
}

struct App {
    window: Rc<Window>,
    webview: WebView,
    #[cfg(windows)]
    browser: browser::Browser,
    /// Created with the first drawing.
    #[cfg(windows)]
    overlay: Option<overlay::Overlay>,
    #[cfg(windows)]
    bar: Option<bar::Bar>,
}

impl App {
    fn focus(&self) {
        self.window.set_minimized(false);
        self.window.set_focus();
    }

    /// Send the tab list to the UI. `reveal` opens the Browser panel.
    #[cfg(windows)]
    fn push_tabs(&self, reveal: bool) {
        let js = format!(
            "window.__pcBrowserState?.({}, {reveal})",
            self.browser.ui_state()
        );
        let _ = self.webview.evaluate_script(&js);
    }

    #[cfg(windows)]
    fn report(&self, result: Result<(), String>) {
        if let Err(e) = result {
            let msg = serde_json::json!(e);
            let _ = self
                .webview
                .evaluate_script(&format!("window.__pcBrowserError?.({msg})"));
        }
    }

    #[cfg(windows)]
    fn ipc(&mut self, msg: IpcMsg) {
        use browser::USER_PROFILE;
        match msg {
            IpcMsg::Bounds {
                visible,
                x,
                y,
                w,
                h,
            } => {
                let shown = visible && w >= 40.0 && h >= 40.0;
                self.browser.set_bounds(shown.then_some((x, y, w, h)));
                return;
            }
            IpcMsg::Show => {
                let r = self.browser.ensure_tab();
                self.report(r);
            }
            IpcMsg::Navigate { url } => {
                let r = self.browser.navigate(&url);
                self.report(r);
            }
            IpcMsg::Action { action } => self.browser.history(&action),
            IpcMsg::NewTab { url } => {
                let url = url.as_deref().unwrap_or("https://www.google.com");
                let r = self.browser.open(USER_PROFILE, false, Some(url));
                self.report(r.map(|_| ()));
            }
            IpcMsg::FocusApp => {
                self.focus();
                return;
            }
            // Handled in `skydive`, which needs the event loop.
            IpcMsg::Skydive(_) => return,
            IpcMsg::Activate { id } => self.browser.activate(id),
            IpcMsg::Close { id } => self.browser.close(id),
            IpcMsg::DownloadAnswer { path } => {
                if let Some(p) = path {
                    self.browser
                        .set_downloads(Some(PathBuf::from(&p)), Some(false));
                    let _ = self.webview.evaluate_script(&format!(
                        "window.__pcBrowserDownloadSaved?.({})",
                        serde_json::json!(p)
                    ));
                }
            }
            IpcMsg::Annotate => {
                let _ = self.webview.evaluate_script(
                    "document.dispatchEvent(new CustomEvent('pc:toggle-annotate'))",
                );
            }
            IpcMsg::SigninDone { host } => {
                let _ = self.webview.evaluate_script(&format!(
                    "window.__pcBrowserSigninDone?.({})",
                    serde_json::json!(host)
                ));
            }
        }
        self.push_tabs(false);
    }

    #[cfg(not(windows))]
    fn ipc(&mut self, msg: IpcMsg) {
        if msg == IpcMsg::FocusApp {
            self.focus();
        }
    }

    /// Show, update or hide the floating bar.
    #[cfg(windows)]
    fn skydive(
        &mut self,
        target: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
        proxy: &EventLoopProxy<UserEvent>,
        state: &bar::BarState,
    ) {
        if state.state == "off" || state.state == "error" {
            // Undo the minimizing below, with the transcript in view.
            if self.bar.as_mut().is_some_and(bar::Bar::hide) || state.state == "error" {
                self.focus();
            }
            return;
        }
        if self.bar.is_none() {
            let dir = sidecar::app_dir().join("bar");
            let made = bar::Bar::new(target, proxy.clone(), dir, ui_debug_port().is_some());
            self.bar = made.ok();
        }
        if self.bar.as_mut().is_some_and(|b| b.show(state)) {
            self.window.set_minimized(true);
        }
    }

    /// Pass a command on to the UI, which runs the call.
    #[cfg(windows)]
    fn skydive_command(&self, command: &serde_json::Value) {
        let _ = self
            .webview
            .evaluate_script(&format!("window.__pcSkydive?.({command})"));
    }

    #[cfg(windows)]
    fn bar_action(&self, action: &bar::BarAction) {
        if let Some(b) = &self.bar {
            match action {
                bar::BarAction::Drag => return b.drag(),
                bar::BarAction::Text { .. } | bar::BarAction::Resume => b.return_focus(),
                _ => {}
            }
        }
        self.skydive_command(&serde_json::json!(action));
    }

    fn open_link(&mut self, url: &str) {
        if !is_web_url(url) {
            return;
        }
        #[cfg(windows)]
        {
            let r = self.browser.open(browser::USER_PROFILE, false, Some(url));
            self.report(r.map(|_| ()));
            self.push_tabs(true);
        }
        #[cfg(not(windows))]
        open_external(url);
    }

    fn control(&mut self, req: ControlRequest) {
        if req.op == ControlOp::Focus {
            self.focus();
            let _ = req.reply.send(Reply::ok());
            return;
        }
        #[cfg(not(windows))]
        let _ = req
            .reply
            .send(Reply::err("no built-in browser on this system"));
        #[cfg(windows)]
        self.browser_control(req);
    }

    /// Drawings need the event loop to create their window.
    #[cfg(windows)]
    fn draw(
        &mut self,
        target: &tao::event_loop::EventLoopWindowTarget<UserEvent>,
        drawing: &overlay::Drawing,
    ) -> Result<(), String> {
        if self.overlay.is_none() {
            if drawing.items.is_empty() {
                return Ok(());
            }
            let dir = sidecar::app_dir().join("overlay");
            self.overlay = Some(overlay::Overlay::new(
                target,
                dir,
                ui_debug_port().is_some(),
            )?);
        }
        if let Some(o) = &mut self.overlay {
            o.show(drawing);
        }
        Ok(())
    }

    #[cfg(windows)]
    fn browser_control(&mut self, req: ControlRequest) {
        let missing = || Reply::err("no such tab");
        let reply = match req.op {
            // Handled in `draw`, which needs the event loop.
            ControlOp::Overlay { .. } => Reply::err("no overlay"),
            ControlOp::Open { profile, private } => {
                self.browser.open_for_backend(&profile, private, req.reply);
                self.push_tabs(true);
                return;
            }
            ControlOp::List => Reply {
                tabs: Some(self.browser.list()),
                ..Reply::ok()
            },
            ControlOp::Activate { target_id } => match self.browser.id_of(&target_id) {
                Some(id) => {
                    self.browser.activate(id);
                    Reply::ok()
                }
                None => missing(),
            },
            ControlOp::Close { target_id } => match self.browser.id_of(&target_id) {
                Some(id) => {
                    self.browser.close(id);
                    Reply::ok()
                }
                None => missing(),
            },
            ControlOp::CloseProfile { profile } => {
                self.browser.close_profile(&profile);
                Reply::ok()
            }
            ControlOp::Skydive { task } => {
                self.skydive_command(&serde_json::json!({ "action": "start", "text": task }));
                Reply::ok()
            }
            ControlOp::Focus => Reply::ok(),
            ControlOp::ClearData {
                profile,
                kinds,
                start_ms,
                end_ms,
            } => match self.browser.clear_data(&profile, kinds, start_ms, end_ms) {
                Ok(n) => Reply {
                    cleared: Some(n),
                    ..Reply::ok()
                },
                Err(e) => Reply::err(e),
            },
            ControlOp::RecordVisit { url, title } => {
                let _ = self.webview.evaluate_script(&format!(
                    "window.__pcBrowserRecordVisit?.({}, {})",
                    serde_json::json!(url),
                    serde_json::json!(title)
                ));
                Reply::ok()
            }
            ControlOp::SetDownloadDir { dir } => {
                self.browser.set_downloads(Some(PathBuf::from(&dir)), None);
                Reply::ok()
            }
            ControlOp::SetAskDownload { ask } => {
                self.browser.set_downloads(None, Some(ask));
                Reply::ok()
            }
            ControlOp::ReloadHard => {
                self.browser.reload_hard();
                Reply::ok()
            }
            ControlOp::OpenDevTools => {
                self.browser.open_devtools();
                Reply::ok()
            }
        };
        let _ = req.reply.send(reply);
        self.push_tabs(false);
    }
}

/// Start the bundled backend off the UI thread; the handle returns
/// through the channel so the app can stop it on exit.
fn start_backend(
    proxy: EventLoopProxy<UserEvent>,
    native: Option<sidecar::NativeBrowserEnv>,
    owner_key: String,
) -> std::sync::Arc<std::sync::Mutex<Option<sidecar::Sidecar>>> {
    let slot = std::sync::Arc::new(std::sync::Mutex::new(None));
    let store = std::sync::Arc::clone(&slot);
    std::thread::spawn(move || {
        let started = sidecar::Sidecar::spawn(native.as_ref(), &owner_key).and_then(|mut s| {
            let ready = s.wait_ready().map(|()| s.url());
            if let Ok(mut guard) = store.lock() {
                *guard = Some(s);
            }
            ready
        });
        let _ = proxy.send_event(match started {
            Ok(url) => UserEvent::BackendReady(url),
            Err(e) => UserEvent::BackendFailed(e),
        });
    });
    slot
}

/// CDP port for the app's own UI; set only by the end-to-end test,
/// which also needs the overlay to be visible in screenshots.
#[cfg(windows)]
fn ui_debug_port() -> Option<u16> {
    std::env::var("PRIMECORTEX_DESKTOP_UI_DEBUG_PORT")
        .ok()?
        .parse()
        .ok()
}

fn main() {
    if focus_running_instance() {
        return;
    }
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let token = random_key();
    let owner_key = random_key();
    let remote = sidecar::remote_server();
    let control_proxy = std::sync::Mutex::new(event_loop.create_proxy());
    let control_port = control::start(token.clone(), move |req| {
        control_proxy
            .lock()
            .is_ok_and(|p| p.send_event(UserEvent::Control(req)).is_ok())
    });
    if let Ok(port) = &control_port {
        let _ = write_instance(&Instance {
            port: *port,
            token: token.clone(),
        });
    }

    let window = Rc::new(
        WindowBuilder::new()
            .with_title("PrimeCortex")
            .with_window_icon(load_app_icon())
            .with_inner_size(LogicalSize::new(1440.0, 900.0))
            .with_min_inner_size(LogicalSize::new(960.0, 640.0))
            .build(&event_loop)
            .expect("create PrimeCortex window"),
    );

    let ipc_proxy = event_loop.create_proxy();
    let link_proxy = event_loop.create_proxy();
    let mut ui_context = WebContext::new(Some(sidecar::app_dir().join("ui")));
    let builder = WebViewBuilder::new_with_web_context(&mut ui_context)
        .with_initialization_script(DESKTOP_FLAG_JS)
        // Empty for a remote server: it has its own login.
        .with_initialization_script(if remote.is_none() {
            owner_key_js(&owner_key)
        } else {
            String::new()
        })
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(req.body().to_owned()));
        })
        .with_new_window_req_handler(move |url, _| {
            let _ = link_proxy.send_event(UserEvent::OpenLink(url));
            NewWindowResponse::Deny
        })
        // The page is our own UI; a prompt could hide behind other apps.
        .with_permission_handler(|kind| match kind {
            wry::PermissionKind::Microphone => wry::PermissionResponse::Allow,
            _ => wry::PermissionResponse::Default,
        })
        .with_html(SPLASH_HTML);
    #[cfg(windows)]
    let builder = match ui_debug_port() {
        Some(port) => {
            use wry::WebViewBuilderExtWindows as _;
            builder.with_additional_browser_args(format!(
                "--disable-features=msWebOOUI,msPdfOOUI --autoplay-policy=no-user-gesture-required --remote-debugging-port={port}"
            ))
        }
        None => builder,
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&*window);
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix as _;
        use wry::WebViewBuilderExtUnix as _;
        builder.build_gtk(window.default_vbox().expect("window box"))
    };
    let webview = webview.expect("create PrimeCortex webview");

    #[cfg(windows)]
    let (browser, native_env) = {
        let cdp_port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_or(0, |a| a.port());
        let browser = browser::Browser::new(
            Rc::clone(&window),
            event_loop.create_proxy(),
            sidecar::app_dir().join("browser"),
            cdp_port,
        );
        let env = control_port
            .as_ref()
            .ok()
            .filter(|_| cdp_port != 0)
            .map(|port| sidecar::NativeBrowserEnv {
                cdp_port,
                control_port: *port,
                token: token.clone(),
            });
        (browser, env)
    };
    #[cfg(not(windows))]
    let native_env = None;

    let backend = match remote {
        Some(url) => {
            let _ = proxy.send_event(UserEvent::BackendReady(url));
            None
        }
        None => Some(start_backend(proxy, native_env, owner_key)),
    };

    let update_proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        if let Some(info) = updater::check_latest_update(env!("CARGO_PKG_VERSION"), 8000) {
            // The banner needs the loaded UI, not the splash screen.
            std::thread::sleep(std::time::Duration::from_secs(6));
            let _ = update_proxy.send_event(UserEvent::UpdateAvailable(info));
        }
    });

    let mut app = App {
        window,
        webview,
        #[cfg(windows)]
        browser,
        #[cfg(windows)]
        overlay: None,
        #[cfg(windows)]
        bar: None,
    };
    let main_window = app.window.id();
    let _bar_proxy = event_loop.create_proxy();
    #[cfg(windows)]
    bar::listen_for_hotkey(event_loop.create_proxy());
    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::BackendReady(url)) => {
                let _ = app.webview.load_url(&url);
            }
            Event::UserEvent(UserEvent::BackendFailed(msg)) => {
                let _ = app.webview.load_html(&error_html(&msg));
            }
            Event::UserEvent(UserEvent::UpdateAvailable(info)) => {
                let _ = app.webview.evaluate_script(&update_banner_js(&info));
            }
            Event::UserEvent(UserEvent::Ipc(raw)) => match serde_json::from_str::<IpcMsg>(&raw) {
                #[cfg(windows)]
                Ok(IpcMsg::Skydive(state)) => app.skydive(_target, &_bar_proxy, &state),
                Ok(msg) => app.ipc(msg),
                Err(_) => {}
            },
            #[cfg(windows)]
            Event::UserEvent(UserEvent::Control(ControlRequest {
                op:
                    ControlOp::Overlay {
                        screen,
                        items,
                        seconds,
                    },
                reply,
            })) => {
                let drawing = overlay::Drawing {
                    screen,
                    items,
                    seconds,
                };
                let _ = reply.send(match app.draw(_target, &drawing) {
                    Ok(()) => Reply::ok(),
                    Err(e) => Reply::err(e),
                });
            }
            Event::UserEvent(UserEvent::Control(req)) => app.control(req),
            Event::UserEvent(UserEvent::OpenLink(url)) => app.open_link(&url),
            #[cfg(windows)]
            Event::UserEvent(UserEvent::Bar(action)) => app.bar_action(&action),
            #[cfg(windows)]
            Event::UserEvent(UserEvent::Hotkey) => {
                app.skydive_command(&serde_json::json!({ "action": "toggle" }));
            }
            #[cfg(windows)]
            Event::UserEvent(UserEvent::Tab(id, event)) => {
                let adopted = matches!(event, browser::TabEvent::Adopt);
                match &event {
                    browser::TabEvent::Shortcut(name) => match name.as_str() {
                        "new_tab" => {
                            let _ = app.browser.open(
                                browser::USER_PROFILE,
                                false,
                                Some("https://www.google.com"),
                            );
                        }
                        "close_tab" => {
                            if let Some(active) = app.browser.active_id() {
                                app.browser.close(active);
                            }
                        }
                        "reopen_tab" => {
                            let _ = app.browser.reopen_closed();
                        }
                        "focus_url" => {
                            let _ = app
                                .webview
                                .evaluate_script("window.__pcBrowserFocusUrl?.()");
                        }
                        "back" => app.browser.history("back"),
                        "forward" => app.browser.history("forward"),
                        "reload" => app.browser.history("reload"),
                        "reload_hard" => app.browser.reload_hard(),
                        "copy_url" => {
                            let u = app.browser.active_url();
                            let _ = app.webview.evaluate_script(&format!(
                                "window.__pcBrowserCopyUrl?.({})",
                                serde_json::json!(u)
                            ));
                        }
                        "toggle_annotate" => {
                            let _ = app.webview.evaluate_script(
                                "document.dispatchEvent(new CustomEvent('pc:toggle-annotate'))",
                            );
                        }
                        "download_ask" => {
                            let _ = app
                                .webview
                                .evaluate_script("window.__pcBrowserDownloadAsk?.()");
                        }
                        _ => {}
                    },
                    browser::TabEvent::Source { url, .. } => {
                        // Person's own visits only (row B1/B2).
                        if app.browser.is_user_tab(id) {
                            let title = app.browser.tab_title(id);
                            let _ = app.webview.evaluate_script(&format!(
                                "window.__pcBrowserRecordVisit?.({}, {})",
                                serde_json::json!(url),
                                serde_json::json!(title)
                            ));
                        }
                    }
                    _ => {}
                }
                if app.browser.on_event(id, event) {
                    app.push_tabs(adopted);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } if window_id == main_window => {
                app.window.set_visible(false);
                let _ = std::fs::remove_file(instance_path());
                if let Some(mut s) = backend
                    .as_ref()
                    .and_then(|b| b.lock().ok().and_then(|mut g| g.take()))
                {
                    s.stop();
                }
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
        #[cfg(windows)]
        if let Some(until) = app.overlay.as_mut().and_then(overlay::Overlay::tick)
            && *control_flow == ControlFlow::Wait
        {
            *control_flow = ControlFlow::WaitUntil(until);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_messages_parse_and_unknown_ones_are_refused() {
        let parse = |s: &str| serde_json::from_str::<IpcMsg>(s).ok();
        assert_eq!(
            parse(r#"{"type":"browser_navigate","url":"https://a.b"}"#),
            Some(IpcMsg::Navigate {
                url: "https://a.b".into()
            })
        );
        assert_eq!(
            parse(r#"{"type":"browser_new_tab"}"#),
            Some(IpcMsg::NewTab { url: None })
        );
        assert!(parse(r#"{"type":"browser_bounds","visible":false}"#).is_some());
        assert!(parse(r#"{"type":"run_shell"}"#).is_none());
    }

    #[test]
    fn the_owner_key_reaches_only_the_apps_own_page() {
        let js = owner_key_js("abc");
        assert!(
            js.starts_with("if (window === window.top && location.hostname === \"127.0.0.1\")")
        );
        assert!(js.ends_with("window.__pcOwnerKey = \"abc\";"));
        assert_eq!(random_key().len(), 64);
        assert_ne!(random_key(), random_key());
    }

    #[test]
    fn banner_and_error_page_escape_their_input() {
        let info = updater::UpdateInfo {
            current_version: "1.0.0".into(),
            latest_version: "\"</script>".into(),
            release_url: "https://example.com".into(),
            download_url: None,
            asset_name: None,
        };
        assert!(update_banner_js(&info).contains(r#"\"</script>"#));
        assert!(error_html("<b>x</b>").contains("&lt;b&gt;x"));
    }
}
