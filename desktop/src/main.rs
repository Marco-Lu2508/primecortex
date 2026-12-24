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

mod app;
#[cfg(windows)]
mod bar;
#[cfg(windows)]
mod browser;
mod control;
#[cfg(windows)]
mod downloads;
#[cfg(windows)]
mod hotkeys;
mod instance;
#[cfg(windows)]
mod menu_key;
#[cfg(windows)]
mod overlay;
mod page;
#[cfg(windows)]
mod popout;
mod sidecar;
#[cfg(windows)]
mod tray;
mod updater;

use app::App;
use control::ControlRequest;
use serde::Deserialize;
use std::rc::Rc;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::WindowBuilder,
};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

#[derive(Debug)]
pub enum UserEvent {
    BackendReady(String),
    BackendFailed(String),
    Ipc(String),
    Control(ControlRequest),
    OpenLink(String),
    UpdateAvailable(updater::UpdateInfo),
    #[cfg(windows)]
    PopoutIpc(tao::window::WindowId, String),
    #[cfg(windows)]
    Tab(u64, browser::TabEvent),
    #[cfg(windows)]
    Bar(bar::BarAction),
    #[cfg(windows)]
    Tray(tray::TrayEvent),
    /// Start or end live desktop control.
    #[cfg(windows)]
    Hotkey,
    #[cfg(windows)]
    HotkeyTaken(String),
    #[cfg(windows)]
    TakeAppshot,
    #[cfg(windows)]
    Appshot(Result<primecortex_desktop_control::Appshot, String>),
}

#[cfg(windows)]
const fn one() -> f64 {
    1.0
}

/// The app ends after the current event.
#[derive(Default)]
pub struct ExitFlag(pub bool);

/// A chat finished or waits for an approval. The UI decides whether to
/// show it and never includes what the approval is about.
#[cfg(windows)]
#[derive(Debug, PartialEq, Deserialize)]
pub struct Notice {
    #[serde(default)]
    chat_id: String,
    title: String,
    body: String,
    /// Also while the app is in front.
    #[serde(default)]
    always: bool,
}

/// Settings and texts of the UI that matter outside of its page.
#[cfg(windows)]
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ShellSettings {
    skydive_hotkey: String,
    appshot_hotkey: String,
    popout_on_top: bool,
    download_dir: String,
    ask_download: bool,
    tray: tray::Labels,
    /// Texts of the floating bar.
    bar: serde_json::Value,
}

/// Messages of the UI.
#[cfg(windows)]
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "type")]
pub enum IpcMsg {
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
        /// Screen pixels per CSS pixel, with the zoom of the UI.
        #[serde(default = "one")]
        scale: f64,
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
    /// The chat on screen; empty for a new one.
    #[serde(rename = "chat_view")]
    ChatView { id: String },
    #[serde(rename = "browser_close")]
    Close { id: u64 },
    #[serde(rename = "browser_clear_data")]
    ClearData {
        kinds: Vec<String>,
        #[serde(default)]
        since_ms: u64,
    },
    /// Open or close the annotation editor in the page in front.
    #[serde(rename = "browser_annotate")]
    Annotate { script: String, nonce: String },
    #[serde(rename = "shell_settings")]
    Settings(Box<ShellSettings>),
    #[serde(rename = "popout_open")]
    PopoutOpen { chat_id: String },
    #[serde(rename = "notify")]
    Notify(Notice),
    #[serde(rename = "shell_shortcut")]
    ShellShortcut { action: String },
    /// The app is needed, for example for an approval.
    #[serde(rename = "focus_app")]
    FocusApp,
    /// A live call that controls the desktop changed its state.
    #[serde(rename = "skydive_state")]
    Skydive(bar::BarState),
    /// Loudness of the microphone while the call listens.
    #[serde(rename = "skydive_level")]
    SkydiveLevel { level: f64 },
}

#[cfg(not(windows))]
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcMsg {
    FocusApp,
    ShellShortcut {
        action: String,
    },
    /// Belongs to a feature this system does not have.
    #[serde(other)]
    Other,
}

const ZOOM_LEVELS: [f64; 11] = [0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

/// Zoom after `action`; `None` when it is something else.
fn zoom(current: f64, action: &str) -> Option<f64> {
    let mut levels = ZOOM_LEVELS.into_iter();
    match action {
        "zoom_in" => Some(levels.find(|z| *z > current + 0.001).unwrap_or(2.0)),
        "zoom_out" => Some(levels.rfind(|z| *z < current - 0.001).unwrap_or(0.5)),
        "zoom_reset" => Some(1.0),
        _ => None,
    }
}

/// The page is our own UI; a prompt could hide behind other apps.
fn permission(kind: wry::PermissionKind) -> wry::PermissionResponse {
    match kind {
        wry::PermissionKind::Microphone => wry::PermissionResponse::Allow,
        _ => wry::PermissionResponse::Default,
    }
}

#[cfg(windows)]
fn base64(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn random_key() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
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
/// which also needs the overlay to be visible in screenshots. The floating
/// bar uses the next port.
#[cfg(windows)]
fn ui_debug_port() -> Option<u16> {
    std::env::var("PRIMECORTEX_DESKTOP_UI_DEBUG_PORT")
        .ok()?
        .parse()
        .ok()
}

fn main() {
    if instance::focus_running() {
        return;
    }
    #[cfg(windows)]
    primecortex_desktop_control::restore_pointer();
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
        let _ = instance::write(&instance::Instance {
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
    #[cfg(windows)]
    menu_key::ignore(&window);

    let ipc_proxy = event_loop.create_proxy();
    let link_proxy = event_loop.create_proxy();
    // Empty for a remote server: it has its own login.
    let owner_key_js = if remote.is_none() {
        page::owner_key_js(&owner_key)
    } else {
        String::new()
    };
    let mut ui_context = WebContext::new(Some(sidecar::app_dir().join("ui")));
    let builder = WebViewBuilder::new_with_web_context(&mut ui_context)
        .with_initialization_script(page::DESKTOP_FLAG_JS)
        .with_initialization_script(owner_key_js.as_str())
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(req.body().to_owned()));
        })
        .with_new_window_req_handler(move |url, _| {
            let _ = link_proxy.send_event(UserEvent::OpenLink(url));
            NewWindowResponse::Deny
        })
        .with_permission_handler(permission)
        .with_html(page::SPLASH_HTML);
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
    let (native, native_env) = {
        let cdp_port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .and_then(|l| l.local_addr())
            .map_or(0, |a| a.port());
        let native = app::Native {
            proxy: event_loop.create_proxy(),
            browser: browser::Browser::new(
                Rc::clone(&window),
                event_loop.create_proxy(),
                sidecar::app_dir().join("browser"),
                cdp_port,
            ),
            popouts: popout::Popouts::new(event_loop.create_proxy(), owner_key_js.clone()),
            hotkeys: hotkeys::Hotkeys::start(event_loop.create_proxy()),
            tray: tray::Tray::new(event_loop.create_proxy()).ok(),
            overlay: None,
            bar: None,
            settings: ShellSettings::default(),
            live: false,
            chat: None,
            asked: None,
            last_question: 0,
        };
        let env = control_port
            .as_ref()
            .ok()
            .filter(|_| cdp_port != 0)
            .map(|port| sidecar::NativeBrowserEnv {
                cdp_port,
                control_port: *port,
                token: token.clone(),
            });
        (native, env)
    };
    #[cfg(not(windows))]
    let native_env = None;

    let backend = match remote {
        Some(url) => {
            let _ = proxy.send_event(UserEvent::BackendReady(url));
            None
        }
        None => Some(start_backend(proxy.clone(), native_env, owner_key)),
    };

    let update_proxy = event_loop.create_proxy();
    std::thread::spawn(move || {
        if let Some(info) = updater::check_latest_update(env!("CARGO_PKG_VERSION"), 8000) {
            // The banner needs the loaded UI, not the splash screen.
            std::thread::sleep(std::time::Duration::from_secs(6));
            let _ = update_proxy.send_event(UserEvent::UpdateAvailable(info));
        }
    });

    let main_window = window.id();
    let mut app = App {
        window,
        webview,
        zoom: 1.0,
        base_url: String::new(),
        exit: ExitFlag::default(),
        #[cfg(windows)]
        native,
    };
    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::BackendReady(url)) => {
                let _ = app.webview.load_url(&url);
                app.base_url = url;
            }
            Event::UserEvent(UserEvent::BackendFailed(msg)) => {
                let _ = app.webview.load_html(&page::error_html(&msg));
            }
            Event::UserEvent(UserEvent::UpdateAvailable(info)) => {
                let _ = app.webview.evaluate_script(&page::update_banner_js(&info));
            }
            Event::UserEvent(UserEvent::OpenLink(url)) => app.open_link(&url),
            Event::UserEvent(UserEvent::Ipc(raw)) => {
                if let Ok(msg) = serde_json::from_str::<IpcMsg>(&raw) {
                    #[cfg(windows)]
                    app.ipc(_target, msg);
                    #[cfg(not(windows))]
                    app.ipc(msg);
                }
            }
            Event::UserEvent(UserEvent::Control(req)) => {
                #[cfg(windows)]
                app.control(_target, req);
                #[cfg(not(windows))]
                app.control(req);
            }
            #[cfg(windows)]
            Event::UserEvent(event) => match event {
                UserEvent::PopoutIpc(id, raw) => {
                    if let Some(notice) = app.native.popouts.message(id, &raw) {
                        app.notify(&notice);
                    }
                }
                UserEvent::Tab(id, event) => app.tab_event(id, event),
                UserEvent::Bar(action) => app.bar_action(&action),
                UserEvent::Tray(event) => app.tray(event),
                UserEvent::Hotkey => app.hotkey(),
                UserEvent::HotkeyTaken(keys) => app.hotkey_taken(&keys),
                UserEvent::TakeAppshot => app.take_appshot(),
                UserEvent::Appshot(shot) => app.appshot(shot),
                _ => {}
            },
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } => {
                if window_id == main_window {
                    app.exit = ExitFlag(true);
                }
                #[cfg(windows)]
                if app.native.popouts.contains(window_id) {
                    app.native.popouts.close(window_id);
                }
            }
            _ => {}
        }
        if app.exit.0 {
            app.window.set_visible(false);
            instance::remove();
            // Take the icon away; Windows would keep it until touched.
            #[cfg(windows)]
            drop(app.native.tray.take());
            if let Some(mut s) = backend
                .as_ref()
                .and_then(|b| b.lock().ok().and_then(|mut g| g.take()))
            {
                s.stop();
            }
            *control_flow = ControlFlow::Exit;
            return;
        }
        #[cfg(windows)]
        if let Some(until) = app.tick() {
            *control_flow = ControlFlow::WaitUntil(until);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_long_and_differ() {
        assert_eq!(random_key().len(), 64);
        assert_ne!(random_key(), random_key());
    }

    #[test]
    fn zoom_moves_one_level_and_stops_at_the_ends() {
        assert_eq!(zoom(1.0, "zoom_in"), Some(1.1));
        assert_eq!(zoom(1.1, "zoom_out"), Some(1.0));
        assert_eq!(zoom(2.0, "zoom_in"), Some(2.0));
        assert_eq!(zoom(0.5, "zoom_out"), Some(0.5));
        assert_eq!(zoom(1.5, "zoom_reset"), Some(1.0));
        assert_eq!(zoom(1.0, "quit"), None);
    }

    #[cfg(windows)]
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
        let zoomed = r#"{"type":"browser_bounds","visible":true,"w":400,"scale":1.5}"#;
        assert!(matches!(
            parse(zoomed),
            Some(IpcMsg::Bounds { scale: 1.5, .. })
        ));
        assert!(parse(r#"{"type":"shell_settings","ask_download":true}"#).is_some());
        assert!(parse(r#"{"type":"skydive_state","state":"acting"}"#).is_some());
        assert!(parse(r#"{"type":"run_shell"}"#).is_none());
    }
}
