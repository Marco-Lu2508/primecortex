//! Small floating bar shown while the agent controls the desktop: what
//! it is doing, a text box, stop and end. The main window is minimized
//! meanwhile, so it does not cover what the agent works on.

use serde::{Deserialize, Serialize};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::platform::windows::{WindowBuilderExtWindows as _, WindowExtWindows as _};
use tao::window::{Window, WindowBuilder};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetMessageW, GetWindowLongPtrW, GetWindowTextLengthW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, MSG, SetForegroundWindow, WM_HOTKEY,
    WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;
use wry::{WebContext, WebView, WebViewBuilder};

use crate::UserEvent;

/// Reported by the UI, which runs the call.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BarState {
    /// `connecting`, `watching`, `acting`, `user`, `stopped`, `error`
    /// or `off`.
    pub state: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub muted: bool,
    /// Translated button titles.
    #[serde(default)]
    pub titles: serde_json::Value,
}

/// Sent by the bar and passed on to the UI.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BarAction {
    Text { text: String },
    Stop,
    Resume,
    Mute,
    End,
    Drag,
}

const SIZE: (f64, f64) = (620.0, 96.0);

const PAGE: &str = r##"<!doctype html><html><head><meta charset="utf-8"><style>
*{box-sizing:border-box}
html,body{margin:0;height:100%;overflow:hidden;background:#17181d;color:#f3f4f6;font:13px/1.4 "Segoe UI",system-ui,sans-serif;user-select:none}
body{display:flex;flex-direction:column;gap:8px;padding:10px 12px;border:1px solid #3a3d47}
.top{display:flex;align-items:center;gap:8px;min-height:22px;cursor:grab}
#dot{width:9px;height:9px;border-radius:50%;background:#8b90a0;flex:none}
#dot.watching{background:#4ade80}#dot.acting{background:#e8834f}#dot.user,#dot.connecting{background:#fbbf24}#dot.stopped,#dot.error{background:#f87171}
#label{font-weight:600;flex:none}
#text{color:#a5abba;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;flex:1}
.row{display:flex;gap:6px}
input{flex:1;min-width:0;height:34px;padding:0 11px;border-radius:8px;border:1px solid #3a3d47;background:#0f1014;color:inherit;font:inherit;outline:none}
input:focus{border-color:#e8834f}
button{height:34px;min-width:38px;padding:0 11px;border-radius:8px;border:1px solid #3a3d47;background:#23252d;color:inherit;font:inherit;font-weight:600;cursor:pointer}
button:hover{background:#2d3039}
button:focus-visible{outline:2px solid #e8834f}
#toggle.stop{background:#7f2b2b;border-color:#a33}
#mute.off{color:#f87171}
</style></head><body>
<div class="top" id="top"><span id="dot"></span><span id="label"></span><span id="text"></span></div>
<div class="row"><input id="input" autocomplete="off" maxlength="2000"><button id="mute"></button><button id="toggle"></button><button id="end"></button></div>
<script>
const $ = (id) => document.getElementById(id);
const send = (m) => window.ipc.postMessage(JSON.stringify(m));
let stopped = false;
window.state = (s) => {
  const t = s.titles || {};
  stopped = s.state === "stopped";
  $("dot").className = s.state;
  $("label").textContent = s.label;
  $("text").textContent = s.text;
  $("input").placeholder = t.placeholder || "";
  $("mute").textContent = (s.muted ? t.unmute : t.mute) || "";
  $("mute").className = s.muted ? "off" : "";
  $("toggle").textContent = (stopped ? t.resume : t.stop) || "";
  $("toggle").className = stopped ? "" : "stop";
  $("end").textContent = t.end || "";
};
$("input").addEventListener("keydown", (e) => {
  const text = $("input").value.trim();
  if (e.key !== "Enter" || !text) return;
  $("input").value = "";
  send({ action: "text", text });
});
$("mute").onclick = () => send({ action: "mute" });
$("toggle").onclick = () => send({ action: stopped ? "resume" : "stop" });
$("end").onclick = () => send({ action: "end" });
$("top").addEventListener("mousedown", () => send({ action: "drag" }));
</script></body></html>"##;

pub struct Bar {
    // The webview must go before its window and context.
    webview: WebView,
    window: Window,
    _context: WebContext,
    shown: bool,
}

impl Bar {
    pub fn new(
        target: &EventLoopWindowTarget<UserEvent>,
        proxy: EventLoopProxy<UserEvent>,
        data_dir: std::path::PathBuf,
        in_captures: bool,
    ) -> Result<Self, String> {
        let window = WindowBuilder::new()
            .with_title("PrimeCortex Skydive")
            .with_inner_size(LogicalSize::new(SIZE.0, SIZE.1))
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top(true)
            .with_skip_taskbar(true)
            .with_content_protection(!in_captures)
            .with_visible(false)
            .build(target)
            .map_err(|e| e.to_string())?;
        let mut context = WebContext::new(Some(data_dir));
        let webview = WebViewBuilder::new_with_web_context(&mut context)
            .with_focused(false)
            .with_ipc_handler(move |req| {
                if let Ok(action) = serde_json::from_str(req.body()) {
                    let _ = proxy.send_event(UserEvent::Bar(action));
                }
            })
            .with_html(PAGE)
            .build(&window)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            webview,
            window,
            _context: context,
            shown: false,
        })
    }

    /// Update the bar; `true` when it just appeared.
    pub fn show(&mut self, state: &BarState) -> bool {
        let json = serde_json::to_string(state).unwrap_or_else(|_| "{}".into());
        let _ = self.webview.evaluate_script(&format!(
            "(() => {{ const go = () => window.state ? state({json}) : setTimeout(go, 30); go(); }})()"
        ));
        if self.shown {
            return false;
        }
        self.shown = true;
        if let Some(m) = self
            .window
            .primary_monitor()
            .or_else(|| self.window.current_monitor())
        {
            let (at, screen, own) = (m.position(), m.size(), self.window.outer_size());
            let margin = (72.0 * m.scale_factor()) as i32;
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
        self.window.set_visible(false);
        std::mem::replace(&mut self.shown, false)
    }

    pub fn drag(&self) {
        let _ = self.window.drag_window();
    }

    /// Give the keyboard back to the app the user was in, so the
    /// agent does not type into this bar.
    pub fn return_focus(&self) {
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

/// Ctrl+Shift+Space starts or ends desktop control from anywhere.
pub fn listen_for_hotkey(proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        let mut msg = MSG::default();
        // SAFETY: the hotkey belongs to this thread, which reads its
        // own message queue until the process ends.
        unsafe {
            let keys = MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT;
            if RegisterHotKey(None, 1, keys, u32::from(VK_SPACE.0)).is_err() {
                return; // Taken by another program; the button still works.
            }
            while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
                if msg.message == WM_HOTKEY && proxy.send_event(UserEvent::Hotkey).is_err() {
                    return;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_actions_round_trip_and_unknown_ones_are_refused() {
        let parse = |s: &str| serde_json::from_str::<BarAction>(s).ok();
        assert_eq!(parse(r#"{"action":"stop"}"#), Some(BarAction::Stop));
        let text = parse(r#"{"action":"text","text":"hi"}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&text).unwrap(),
            r#"{"action":"text","text":"hi"}"#
        );
        assert!(parse(r#"{"action":"eval","text":"x"}"#).is_none());
    }
}
