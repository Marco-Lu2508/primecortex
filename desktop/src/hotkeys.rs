//! System-wide shortcuts: one to start or end live desktop control, one
//! to take an Appshot. A single thread owns them, because Windows
//! delivers hotkeys and keyboard hooks to the thread that set them up.

use crate::UserEvent;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use tao::event_loop::EventLoopProxy;
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    RegisterHotKey, UnregisterHotKey, VK_F1, VK_LMENU, VK_RMENU, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, WH_KEYBOARD_LL, WM_APP, WM_HOTKEY, WM_KEYDOWN,
    WM_SYSKEYDOWN,
};

const CHANGED: u32 = WM_APP + 1;
const BOTH_ALT: u32 = WM_APP + 2;
const SKYDIVE: i32 = 1;
const APPSHOT: i32 = 2;
pub const DEFAULT_SKYDIVE: &str = "ctrl+shift+space";

/// Both Alt keys take an Appshot.
static WATCH_ALT: AtomicBool = AtomicBool::new(false);
/// Fires once until one of the keys is released.
static ALT_FIRED: AtomicBool = AtomicBool::new(false);

struct Config {
    skydive: String,
    appshot: String,
}

pub struct Hotkeys {
    thread: u32,
    config: mpsc::Sender<Config>,
}

impl Hotkeys {
    pub fn start(proxy: EventLoopProxy<UserEvent>) -> Self {
        let (config, changes) = mpsc::channel::<Config>();
        let (started, thread) = mpsc::channel();
        std::thread::spawn(move || run(&proxy, &changes, &started));
        Self {
            thread: thread.recv().unwrap_or_default(),
            config,
        }
    }

    /// `skydive` like `ctrl+shift+space` (empty: the default); `appshot`
    /// is `alt_alt`, `ctrl_alt_space` or `off`.
    pub fn set(&self, skydive: &str, appshot: &str) {
        let config = Config {
            skydive: skydive.to_owned(),
            appshot: appshot.to_owned(),
        };
        if self.config.send(config).is_ok() {
            // SAFETY: a message without pointers to our own thread.
            let _ = unsafe { PostThreadMessageW(self.thread, CHANGED, WPARAM(0), LPARAM(0)) };
        }
    }
}

fn register(id: i32, shortcut: &str) -> bool {
    let Some((mods, key)) = parse(shortcut) else {
        return false;
    };
    // SAFETY: the hotkey belongs to the calling thread.
    unsafe { RegisterHotKey(None, id, mods | MOD_NOREPEAT, key) }.is_ok()
}

fn run(
    proxy: &EventLoopProxy<UserEvent>,
    changes: &mpsc::Receiver<Config>,
    started: &mpsc::Sender<u32>,
) {
    let mut msg = MSG::default();
    // SAFETY: this thread reads its own queue until the process ends; the
    // first call creates that queue before anyone posts to it.
    unsafe {
        let _ = PeekMessageW(&raw mut msg, None, 0, 0, PM_NOREMOVE);
        let _ = started.send(GetCurrentThreadId());
        let _hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(alt_keys), None, 0);
        while GetMessageW(&raw mut msg, None, 0, 0).0 > 0 {
            let event = match msg.message {
                WM_HOTKEY if msg.wParam.0 == SKYDIVE as usize => UserEvent::Hotkey,
                WM_HOTKEY | BOTH_ALT => UserEvent::TakeAppshot,
                CHANGED => {
                    let Some(config) = changes.try_iter().last() else {
                        continue;
                    };
                    let _ = UnregisterHotKey(None, SKYDIVE);
                    let _ = UnregisterHotKey(None, APPSHOT);
                    WATCH_ALT.store(config.appshot == "alt_alt", Ordering::SeqCst);
                    let wanted = config.skydive.trim();
                    let skydive = if wanted.is_empty() {
                        DEFAULT_SKYDIVE
                    } else {
                        wanted
                    };
                    let mut taken = Vec::new();
                    if !register(SKYDIVE, skydive) {
                        taken.push(skydive.to_owned());
                    }
                    if config.appshot == "ctrl_alt_space" && !register(APPSHOT, "ctrl+alt+space") {
                        taken.push("ctrl+alt+space".to_owned());
                    }
                    if taken.is_empty() {
                        continue;
                    }
                    UserEvent::HotkeyTaken(taken.join(", "))
                }
                _ => continue,
            };
            if proxy.send_event(event).is_err() {
                return;
            }
        }
    }
}

/// Runs for every key press in the system, so it only compares numbers.
unsafe extern "system" fn alt_keys(code: i32, kind: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0 && WATCH_ALT.load(Ordering::Relaxed) {
        // SAFETY: Windows passes a valid struct for non-negative codes.
        let key = unsafe { (*(data.0 as *const KBDLLHOOKSTRUCT)).vkCode };
        let other = match key {
            k if k == u32::from(VK_LMENU.0) => Some(VK_RMENU),
            k if k == u32::from(VK_RMENU.0) => Some(VK_LMENU),
            _ => None,
        };
        if let Some(other) = other {
            let pressed = matches!(kind.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            // SAFETY: queries and a message to this very thread.
            unsafe {
                if !pressed {
                    ALT_FIRED.store(false, Ordering::Relaxed);
                } else if GetAsyncKeyState(i32::from(other.0)) < 0
                    && !ALT_FIRED.swap(true, Ordering::Relaxed)
                {
                    let _ =
                        PostThreadMessageW(GetCurrentThreadId(), BOTH_ALT, WPARAM(0), LPARAM(0));
                }
            }
        }
    }
    // SAFETY: passes the event on unchanged.
    unsafe { CallNextHookEx(None, code, kind, data) }
}

/// `ctrl+shift+space`, `ctrl+alt+k`, `alt+f9`. A shortcut without a
/// modifier would take that key away from every program.
fn parse(text: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut key = None;
    for part in text.split('+') {
        let part = part.trim().to_ascii_lowercase();
        match part.as_str() {
            "ctrl" | "control" | "strg" => mods |= MOD_CONTROL,
            "shift" | "umschalt" => mods |= MOD_SHIFT,
            "alt" => mods |= MOD_ALT,
            "win" => mods |= MOD_WIN,
            name => {
                let code = match name.as_bytes() {
                    b"space" => u32::from(VK_SPACE.0),
                    [c] if c.is_ascii_alphanumeric() => u32::from(c.to_ascii_uppercase()),
                    [b'f', digits @ ..] => {
                        let n: u32 = std::str::from_utf8(digits).ok()?.parse().ok()?;
                        (1..=12).contains(&n).then(|| u32::from(VK_F1.0) + n - 1)?
                    }
                    _ => return None,
                };
                if key.replace(code).is_some() {
                    return None;
                }
            }
        }
    }
    (mods.0 != 0).then_some((mods, key?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_need_a_modifier_and_one_known_key() {
        let space = u32::from(VK_SPACE.0);
        assert_eq!(
            parse(DEFAULT_SKYDIVE),
            Some((MOD_CONTROL | MOD_SHIFT, space))
        );
        assert_eq!(
            parse("Ctrl + Alt + k"),
            Some((MOD_CONTROL | MOD_ALT, u32::from(b'K')))
        );
        assert_eq!(parse("alt+f9"), Some((MOD_ALT, u32::from(VK_F1.0) + 8)));
        for bad in ["space", "", "ctrl", "ctrl+a+b", "ctrl+f13", "ctrl+maus"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }
}
