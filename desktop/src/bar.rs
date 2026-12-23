//! Small floating bar shown while the agent controls the desktop: what it
//! is doing, a field to type into, microphone and stop, and the question
//! a step is waiting for. All texts come translated from the UI.

use serde::{Deserialize, Serialize};
use std::time::Instant;
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::{WindowBuilderExtWindows as _, WindowExtWindows as _};
use tao::window::{Window, WindowBuilder};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, SetForegroundWindow, WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;
use wry::{WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows as _};

use crate::UserEvent;

/// What the bar shows. A live call reports it through the UI; for
/// `computer.use` in a chat the app fills it in.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarState {
    /// `connecting`, `watching`, `acting`, `user`, `stopped`, `error`
    /// or `off`.
    pub state: String,
    /// Last words of the agent.
    pub text: String,
    pub muted: bool,
    /// The keyboard focus stays in the bar.
    pub keep_focus: bool,
    /// A chat is working, not a live call: no microphone.
    pub chat: bool,
}

/// What a step waits for.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Question {
    pub id: u64,
    /// `app` or `review`.
    pub kind: String,
    pub app: String,
    /// `send`, `delete`, `buy` or `security`.
    pub sensitive: String,
    /// A review runs by itself after this time.
    pub seconds: u64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BarAction {
    Text {
        text: String,
    },
    Stop,
    Resume,
    Mute,
    End,
    Drag,
    /// Height the content needs, in CSS pixels.
    Size {
        height: f64,
    },
    Answer {
        id: u64,
        approved: bool,
        #[serde(default)]
        always: bool,
    },
}

const WIDTH: f64 = 580.0;
const HEIGHT: f64 = 76.0;

const PAGE: &str = include_str!("bar.html");

pub struct Bar {
    // The webview must go before its window and context.
    webview: WebView,
    window: Window,
    _context: WebContext,
    shown: bool,
    height: f64,
    pub state: BarState,
    titles: serde_json::Value,
    question: Option<(Question, Instant)>,
}

impl Bar {
    /// `debug_port` is set by the end-to-end test only, which also needs
    /// the bar in its screenshots.
    pub fn new(
        target: &EventLoopWindowTarget<UserEvent>,
        proxy: EventLoopProxy<UserEvent>,
        data_dir: std::path::PathBuf,
        titles: serde_json::Value,
        debug_port: Option<u16>,
    ) -> Result<Self, String> {
        let window = WindowBuilder::new()
            .with_title("PrimeCortex Skydive")
            .with_inner_size(LogicalSize::new(WIDTH, HEIGHT))
            .with_decorations(false)
            .with_undecorated_shadow(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_skip_taskbar(true)
            .with_content_protection(debug_port.is_none())
            .with_visible(false)
            .build(target)
            .map_err(|e| e.to_string())?;
        crate::menu_key::ignore(&window);
        let mut context = WebContext::new(Some(data_dir));
        let mut builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_transparent(true)
            .with_focused(false)
            .with_ipc_handler(move |req| {
                if let Ok(action) = serde_json::from_str(req.body()) {
                    let _ = proxy.send_event(UserEvent::Bar(action));
                }
            })
            .with_html(PAGE);
        if let Some(port) = debug_port {
            builder =
                builder.with_additional_browser_args(format!("--remote-debugging-port={port}"));
        }
        let webview = builder.build(&window).map_err(|e| e.to_string())?;
        Ok(Self {
            webview,
            window,
            _context: context,
            shown: false,
            height: HEIGHT,
            state: BarState::default(),
            titles,
            question: None,
        })
    }

    pub fn set_titles(&mut self, titles: serde_json::Value) {
        self.titles = titles;
        self.render();
    }

    fn render(&self) {
        let view = serde_json::json!({
            "s": self.state,
            "t": self.titles,
            "q": self.question.as_ref().map(|(q, _)| q),
        });
        // The first call may arrive before the page has loaded.
        let _ = self.webview.evaluate_script(&format!(
            "(() => {{ const v = {view}; const go = () => window.render ? render(v) : setTimeout(go, 30); go(); }})()"
        ));
    }

    /// Loudness of the microphone, 0 to 1, for the waveform.
    pub fn level(&self, level: f64) {
        if self.shown {
            let level = level.clamp(0.0, 1.0);
            let _ = self
                .webview
                .evaluate_script(&format!("window.level?.({level:.2})"));
        }
    }

    /// Update the bar; `true` when it just appeared.
    pub fn show(&mut self, state: BarState) -> bool {
        self.state = state;
        self.render();
        self.appear()
    }

    fn appear(&mut self) -> bool {
        if std::mem::replace(&mut self.shown, true) {
            return false;
        }
        if let Some(m) = self
            .window
            .primary_monitor()
            .or_else(|| self.window.current_monitor())
        {
            let (at, screen, own) = (m.position(), m.size(), self.window.outer_size());
            let margin = (64.0 * m.scale_factor()) as i32;
            self.window.set_outer_position(PhysicalPosition::new(
                at.x + (screen.width as i32 - own.width as i32) / 2,
                at.y + screen.height as i32 - own.height as i32 - margin,
            ));
        }
        self.window.set_visible(true);
        true
    }

    /// Returns whether it was visible.
    pub fn hide(&mut self) -> bool {
        self.question = None;
        self.window.set_visible(false);
        std::mem::replace(&mut self.shown, false)
    }

    /// Show a question until `until`.
    pub fn ask(&mut self, question: Question, until: Instant) {
        self.question = Some((question, until));
        self.render();
        self.appear();
    }

    /// Remove question `id`; `false` when it was gone already.
    pub fn answered(&mut self, id: u64) -> bool {
        let mine = self.question.as_ref().is_some_and(|(q, _)| q.id == id);
        if mine {
            self.question = None;
            self.render();
        }
        mine
    }

    /// Drop a question nobody answered in time; the next moment to look.
    pub fn tick(&mut self) -> Option<Instant> {
        let until = self.question.as_ref()?.1;
        if until > Instant::now() {
            return Some(until);
        }
        self.question = None;
        self.render();
        None
    }

    /// Grow or shrink upwards; the lower edge stays where it is.
    pub fn resize(&mut self, height: f64) {
        let height = height.clamp(40.0, 400.0).ceil();
        if (height - self.height).abs() < 1.0 {
            return;
        }
        let by = (height - self.height) * self.window.scale_factor();
        self.height = height;
        self.window.set_inner_size(LogicalSize::new(WIDTH, height));
        if let Ok(at) = self.window.outer_position() {
            self.window
                .set_outer_position(PhysicalPosition::new(at.x, at.y - by.round() as i32));
        }
    }

    pub fn drag(&self) {
        let _ = self.window.drag_window();
    }

    /// Give the keyboard back to the app the user was in, so the agent
    /// does not type into this bar, unless the user wants it to stay.
    pub fn return_focus(&self) {
        if self.state.keep_focus {
            return;
        }
        let mut found = HWND::default();
        // SAFETY: the callback only runs during the call and writes to
        // `found`, which outlives it.
        unsafe {
            let _ = EnumWindows(Some(first_app), LPARAM((&raw mut found) as isize));
            if !found.is_invalid() && found.0 as isize != self.window.hwnd() {
                let _ = SetForegroundWindow(found);
            }
        }
    }
}

/// Windows are listed front to back: take the first normal one that
/// belongs to another process.
unsafe extern "system" fn first_app(window: HWND, out: LPARAM) -> BOOL {
    let mut process = 0u32;
    // SAFETY: queries on a handle provided by the system; `out` points
    // to the caller's variable.
    unsafe {
        GetWindowThreadProcessId(window, Some(&raw mut process));
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE) as u32;
        let normal = process != std::process::id()
            && IsWindowVisible(window).as_bool()
            && !IsIconic(window).as_bool()
            && GetWindowTextLengthW(window) > 0
            && style & WS_EX_TOOLWINDOW.0 == 0;
        if normal {
            *(out.0 as *mut HWND) = window;
        }
        BOOL::from(!normal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_actions_parse_and_unknown_ones_are_refused() {
        let parse = |s: &str| serde_json::from_str::<BarAction>(s).ok();
        assert_eq!(parse(r#"{"action":"stop"}"#), Some(BarAction::Stop));
        let text = parse(r#"{"action":"text","text":"hi"}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&text).unwrap(),
            r#"{"action":"text","text":"hi"}"#
        );
        let answer = parse(r#"{"action":"answer","id":7,"approved":true,"always":true}"#);
        assert_eq!(
            answer,
            Some(BarAction::Answer {
                id: 7,
                approved: true,
                always: true,
            })
        );
        assert!(parse(r#"{"action":"eval","text":"x"}"#).is_none());
    }
}
