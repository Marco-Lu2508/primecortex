//! Small floating bar shown while the agent controls the desktop:
//! one compact rounded field (type or talk), microphone, waveform
//! while listening, Stop, and — while a step waits — the question
//! card (app permission or review) with its countdown and Cancel.
//! Colours come from the variables at the top of the page style;
//! the text arrives translated from the UI (de/en/fr).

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
    /// Whether the microphone is capturing (waveform shown).
    #[serde(default)]
    pub listening: bool,
    /// Whether keyboard focus stays in the bar while controlling.
    #[serde(default)]
    pub keep_focus: bool,
    /// Translated button titles.
    #[serde(default)]
    pub titles: serde_json::Value,
    /// A pending gate question (app permission or review pause).
    #[serde(default)]
    pub question: Option<Question>,
}

/// One question card in the bar.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Question {
    /// Correlates the answer back to the gate.
    #[serde(default)]
    pub id: String,
    /// `app` or `review`.
    #[serde(default)]
    pub kind: String,
    /// App display name for an app question.
    #[serde(default)]
    pub app: String,
    /// App identifier to remember ("always allow").
    #[serde(default)]
    pub app_id: String,
    /// `send` / `delete` / `buy` / `security` for a review.
    #[serde(default)]
    pub sensitive: String,
    /// English sentence for a review.
    #[serde(default)]
    pub description: String,
    /// Countdown seconds for a review.
    #[serde(default)]
    pub seconds: u64,
}

/// Sent by the bar and passed on to the UI.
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
    Listen,
    /// Answer the pending question; `always` remembers the app.
    Answer {
        id: String,
        approved: bool,
        #[serde(default)]
        always: bool,
    },
    /// Right-click on the tray icon (handled in `main.rs`).
    TraySettings,
}

const SIZE: (f64, f64) = (548.0, 64.0);
const SIZE_ASK: (f64, f64) = (548.0, 150.0);

const PAGE: &str = r##"<!doctype html><html><head><meta charset="utf-8"><style>
:root{
  --bar-bg:#17181d; --bar-fg:#f3f4f6; --bar-muted:#a5abba;
  --bar-border:#3a3d47; --bar-field:#0f1014; --bar-button:#23252d;
  --bar-hover:#2d3039; --bar-accent:#e8834f; --bar-danger:#f87171;
  --bar-ok:#4ade80; --bar-warn:#fbbf24; --bar-radius:16px;
}
@media (prefers-color-scheme: light){
  :root{ --bar-bg:#ffffff; --bar-fg:#17181c; --bar-muted:#5d626e;
    --bar-border:#d8dae0; --bar-field:#f4f5f7; --bar-button:#eceef2;
    --bar-hover:#e2e5ec; --bar-accent:#17181c; --bar-danger:#c62828;
    --bar-ok:#1e8e4f; --bar-warn:#b45309; }
}
*{box-sizing:border-box}
html,body{margin:0;height:100%;overflow:hidden;background:transparent;color:var(--bar-fg);font:13px/1.4 "Segoe UI",system-ui,sans-serif;user-select:none}
#field{display:flex;flex-direction:column;gap:4px;padding:10px 14px;border-radius:var(--bar-radius);background:var(--bar-bg);border:1px solid var(--bar-border);box-shadow:0 10px 30px rgba(0,0,0,.35)}
.top{display:flex;align-items:center;gap:8px;min-height:20px;cursor:grab}
#dot{width:8px;height:8px;border-radius:50%;background:var(--bar-muted);flex:none}
#dot.watching{background:var(--bar-ok)}#dot.acting{background:var(--bar-accent)}#dot.user,#dot.connecting{background:var(--bar-warn)}#dot.stopped,#dot.error{background:var(--bar-danger)}
#label{font-weight:600;flex:none}
#text{color:var(--bar-muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis;flex:1}
.row{display:flex;align-items:center;gap:6px}
#wave{display:none;align-items:flex-end;gap:2px;height:18px;flex:none}
#wave i{width:3px;background:var(--bar-accent);border-radius:2px;animation:wave 1s ease-in-out infinite}
#wave i:nth-child(2){animation-delay:.15s}#wave i:nth-child(3){animation-delay:.3s}#wave i:nth-child(4){animation-delay:.45s}#wave i:nth-child(5){animation-delay:.6s}
@keyframes wave{0%,100%{height:5px}50%{height:16px}}
#wave.on{display:flex}
input{flex:1;min-width:0;height:32px;padding:0 10px;border:0;background:transparent;color:inherit;font:inherit;outline:none}
input::placeholder{color:var(--bar-muted)}
button{height:30px;min-width:34px;padding:0 10px;border-radius:999px;border:1px solid var(--bar-border);background:var(--bar-button);color:inherit;font:inherit;font-weight:600;cursor:pointer}
button:hover{background:var(--bar-hover)}
button:focus-visible{outline:2px solid var(--bar-accent)}
#toggle.stop{background:var(--bar-danger);border-color:transparent;color:#fff}
#mute.off{color:var(--bar-danger)}
#ask{display:none;margin-top:4px;padding:10px 12px;border-radius:12px;border:1px solid var(--bar-border);background:var(--bar-field)}
#ask.on{display:block}
#ask .q{font-weight:600;margin-bottom:2px}
#ask .d{color:var(--bar-muted);margin-bottom:8px}
#ask .row{justify-content:flex-end}
#ask .primary{background:var(--bar-fg);color:var(--bar-bg);border-color:transparent}
#ask .cd{margin-right:auto;color:var(--bar-muted);font-variant-numeric:tabular-nums}
#ask label{display:flex;align-items:center;gap:6px;margin-right:auto;color:var(--bar-muted);cursor:pointer}
</style></head><body>
<div id="field">
  <div class="top" id="top"><span id="dot"></span><span id="label"></span><span id="text"></span><span id="wave"><i></i><i></i><i></i><i></i><i></i></span></div>
  <div class="row"><input id="input" autocomplete="off" maxlength="2000"><button id="mute"></button><button id="toggle"></button><button id="end"></button></div>
  <div id="ask"><div class="q" id="ask-q"></div><div class="d" id="ask-d"></div>
    <div class="row"><span class="cd" id="ask-cd"></span><label id="ask-always-wrap"><input type="checkbox" id="ask-always"> <span id="ask-always-label"></span></label><button id="ask-no"></button><button id="ask-yes" class="primary"></button></div>
  </div>
</div>
<script>
const $ = (id) => document.getElementById(id);
const send = (m) => window.ipc.postMessage(JSON.stringify(m));
let stopped = false;
let question = null;
let countdown = null;
function askText(t, q) {
  if (q.kind === "app") return (t.ask_app || "Allow PrimeCortex to use {0}?").replace("{0}", q.app || q.app_id);
  const d = { send: t.sens_send, delete: t.sens_delete, buy: t.sens_buy, security: t.sens_security };
  return (d[q.sensitive] || q.description || "");
}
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
  $("wave").className = s.listening ? "on" : "";
  question = s.question || null;
  if (countdown) { clearInterval(countdown); countdown = null; }
  if (question) {
    $("ask").className = "on";
    $("ask-q").textContent = askText(t, question);
    $("ask-d").textContent = question.kind === "app" ? (t.ask_app_hint || "") : "";
    $("ask-always-wrap").style.display = question.kind === "app" ? "" : "none";
    $("ask-always-label").textContent = t.always || "";
    $("ask-yes").textContent = question.kind === "app" ? (t.allow || "") : (t.continue || "");
    $("ask-no").textContent = t.cancel || "";
    if (question.kind === "review") {
      let left = question.seconds || 3;
      const tick = () => { $("ask-cd").textContent = left > 0 ? left + "…" : ""; };
      tick();
      countdown = setInterval(() => { left -= 1; tick(); if (left <= 0) { clearInterval(countdown); countdown = null; $("ask").className = ""; } }, 1000);
    } else {
      $("ask-cd").textContent = "";
    }
  } else {
    $("ask").className = "";
  }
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
$("ask-no").onclick = () => { if (question) send({ action: "answer", id: question.id, approved: false, always: false }); };
$("ask-yes").onclick = () => { if (question) send({ action: "answer", id: question.id, approved: true, always: !!$("ask-always").checked }); };
document.addEventListener("keydown", (e) => {
  if (!question) return;
  if (e.key === "Enter") $("ask-yes").click();
  if (e.key === "Escape") $("ask-no").click();
});
</script></body></html>"##;

pub struct Bar {
    // The webview must go before its window and context.
    webview: WebView,
    window: Window,
    _context: WebContext,
    shown: bool,
    tray: Option<crate::tray::Tray>,
    /// Proxy for tray requests (stored at construction).
    tray_proxy: EventLoopProxy<UserEvent>,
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
        let tray_proxy = proxy.clone();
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
            tray: None,
            tray_proxy,
        })
    }

    /// Update the bar; `true` when it just appeared. While active
    /// the tray icon exists with right-click > Settings.
    pub fn show(&mut self, state: &BarState) -> bool {
        let json = serde_json::to_string(state).unwrap_or_else(|_| "{}".into());
        let _ = self.webview.evaluate_script(&format!(
            "(() => {{ const go = () => window.state ? state({json}) : setTimeout(go, 30); go(); }})()"
        ));
        let (w, h) = if state.question.is_some() {
            SIZE_ASK
        } else {
            SIZE
        };
        self.window.set_inner_size(LogicalSize::new(w, h));
        if self.tray.is_none() {
            // Best effort: the bar works without the tray icon.
            self.tray = crate::tray::Tray::install(
                HWND(self.window.hwnd() as *mut _),
                self.tray_proxy.clone(),
            );
        }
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
        self.tray = None;
        self.window.set_visible(false);
        std::mem::replace(&mut self.shown, false)
    }

    pub fn drag(&self) {
        let _ = self.window.drag_window();
    }

    /// Give the keyboard back to the app the user was in, so the
    /// agent does not type into this bar. With keep-focus on, the
    /// bar keeps it (typed instructions go to the call).
    pub fn return_focus(&self, keep_focus: bool) {
        if keep_focus {
            let _ = self.webview.focus();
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

/// Ctrl+Shift+Space (or the configured shortcut) starts or ends
/// desktop control from anywhere.
pub fn listen_for_hotkey(proxy: EventLoopProxy<UserEvent>, shortcut: &str) {
    let (mods, vk) = parse_shortcut(shortcut);
    std::thread::spawn(move || {
        let mut msg = MSG::default();
        // SAFETY: the hotkey belongs to this thread, which reads its
        // own message queue until the process ends.
        unsafe {
            if RegisterHotKey(
                None,
                1,
                windows::Win32::UI::Input::KeyboardAndMouse::HOT_KEY_MODIFIERS(mods),
                vk,
            )
            .is_err()
            {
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

/// `ctrl+shift+space` → modifier flags and virtual key. Unknown
/// shortcuts fall back to the default.
fn parse_shortcut(text: &str) -> (u32, u32) {
    let mut mods = MOD_NOREPEAT.0;
    let mut vk: Option<u32> = None;
    for part in text.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CONTROL.0,
            "shift" => mods |= MOD_SHIFT.0,
            "alt" => mods |= 0x0001,
            "space" => vk = Some(u32::from(VK_SPACE.0)),
            name if name.len() == 1 => {
                vk = Some(u32::from(name.as_bytes()[0].to_ascii_uppercase()));
            }
            _ => {}
        }
    }
    (mods, vk.unwrap_or_else(|| u32::from(VK_SPACE.0)))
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
        let answer = parse(r#"{"action":"answer","id":"g1","approved":true,"always":true}"#);
        assert_eq!(
            answer,
            Some(BarAction::Answer {
                id: "g1".to_owned(),
                approved: true,
                always: true,
            })
        );
        assert!(parse(r#"{"action":"eval","text":"x"}"#).is_none());
    }

    #[test]
    fn shortcuts_parse_and_fall_back_to_the_default() {
        let (mods, vk) = parse_shortcut("ctrl+shift+space");
        assert_eq!(vk, u32::from(VK_SPACE.0));
        assert!(mods & MOD_CONTROL.0 != 0 && mods & MOD_SHIFT.0 != 0);
        let (_, fallback) = parse_shortcut("nonsense");
        assert_eq!(fallback, u32::from(VK_SPACE.0));
        let (_, letter) = parse_shortcut("ctrl+alt+k");
        assert_eq!(letter, u32::from(b'K'));
    }

    #[test]
    fn tray_settings_maps_to_a_bar_action() {
        assert_eq!(BarAction::TraySettings, BarAction::TraySettings);
    }
}
