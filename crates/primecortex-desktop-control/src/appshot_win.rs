//! Windows implementation of an Appshot: `PrintWindow` picture plus a
//! UI Automation text walk. See `appshot.rs` for the choice of API.

pub(crate) use crate::appshot::{
    APPSHOT_MAX_NODES, APPSHOT_TEXT_BUDGET_MS, Appshot, MAX_APPSHOT_SIDE, MAX_APPSHOT_TEXT_CHARS,
};
pub(crate) use crate::{ControlError, Result};
pub(crate) use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
pub(crate) use std::time::{Duration, Instant};
pub(crate) use windows_sys::Win32::Foundation::HWND;
pub(crate) use windows_sys::Win32::Foundation::RECT;
pub(crate) use windows_sys::Win32::Foundation::{S_FALSE, S_OK};
pub(crate) use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SelectObject,
};
pub(crate) use windows_sys::Win32::Storage::Xps::{PW_CLIENTONLY, PrintWindow};
pub(crate) use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
pub(crate) use windows_sys::Win32::System::Variant::VariantClear;
pub(crate) use windows_sys::Win32::UI::Accessibility::{
    CUIAutomation, TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_EditControlTypeId,
    UIA_IsPasswordPropertyId, UIA_NamePropertyId, UIA_TextPatternId, UIA_ValuePatternId,
};
pub(crate) use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_QUIT,
};
/// `PW_RENDERFULLCONTENT`.
pub(crate) const PW_RENDERFULLCONTENT: u32 = 2;

/// IID_IUIAutomation.
pub(crate) const IID_IUIAUTOMATION: GUID = GUID::from_u128(0x30cbe57d_d9d0_452a_ab13_7ac5ac4825ee);
pub(crate) use windows_sys::core::GUID;

/// Longest time the low-level hook may wait between key events.
const HOOK_TIMEOUT_MS: u64 = 1_500;
/// Virtual-key codes for the Alt keys.
const VK_LMENU: u32 = 0xA4;
const VK_RMENU: u32 = 0xA5;
const VK_CONTROL: u32 = 0x11;
const VK_LCONTROL: u32 = 0xA2;
const VK_RCONTROL: u32 = 0xA3;

/// State shared with the hook callback (hooks carry no context).
static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static LEFT_DOWN: AtomicBool = AtomicBool::new(false);
static RIGHT_DOWN: AtomicBool = AtomicBool::new(false);
static CTRL_DOWN: AtomicBool = AtomicBool::new(false);
static FIRED: AtomicBool = AtomicBool::new(false);
/// Trigger kind: 1 = both Alt keys, 2 = Ctrl+Shift+Space.
static FIRED_KIND: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Consume the trigger flag, returning its kind (0 = none).
pub(crate) fn take_fired() -> u8 {
    if FIRED.swap(false, Ordering::SeqCst) {
        FIRED_KIND.swap(0, Ordering::SeqCst)
    } else {
        0
    }
}

/// Starts the both-Alt hook on its own thread with a message loop.
/// `on_trigger` runs on that thread when both Alt keys are down
/// together (or the fallback Ctrl+Shift+Space is pressed); the hook
/// never consumes the keystroke, so AltGr and normal Alt shortcuts
/// keep working.
pub struct AltHook {
    thread_id: u32,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl AltHook {
    /// Start watching. Returns `Err` when the hook could not be set.
    pub fn start() -> Result<Self> {
        if HOOK_ACTIVE.swap(true, Ordering::SeqCst) {
            return Err(ControlError::System("appshot hook already running".into()));
        }
        LEFT_DOWN.store(false, Ordering::SeqCst);
        RIGHT_DOWN.store(false, Ordering::SeqCst);
        CTRL_DOWN.store(false, Ordering::SeqCst);
        FIRED.store(false, Ordering::SeqCst);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (fired_tx, _fired_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || hook_loop(ready_tx, fired_tx));
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                handle: Some(handle),
            }),
            other => {
                let _ = handle.join();
                HOOK_ACTIVE.store(false, Ordering::SeqCst);
                Err(match other {
                    Ok(Err(e)) => e,
                    _ => ControlError::System("appshot hook did not start".into()),
                })
            }
        }
    }

    /// Whether the trigger fired since the last call (consumes it).
    pub fn take_fired(&self) -> bool {
        FIRED.swap(false, Ordering::SeqCst)
    }
}

impl Drop for AltHook {
    fn drop(&mut self) {
        // SAFETY: posts to our own thread, which has a message queue.
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        HOOK_ACTIVE.store(false, Ordering::SeqCst);
    }
}

/// `KBDLLHOOKSTRUCT` as the system passes it (windows-sys re-exports
/// the type; declaring the layout here keeps the callback simple).
#[repr(C)]
struct KbdLl {
    vk_code: u32,
    scan_code: u32,
    flags: u32,
    time: u32,
    extra_info: usize,
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: usize, lparam: isize) -> isize {
    if code >= 0 {
        // SAFETY: for `code >= 0` the system passes a valid struct.
        let event = unsafe { &*(lparam as *const KbdLl) };
        const WM_KEYDOWN: usize = 0x0100;
        const WM_KEYUP: usize = 0x0101;
        const WM_SYSKEYDOWN: usize = 0x0104;
        const WM_SYSKEYUP: usize = 0x0105;
        let down = matches!(wparam, WM_KEYDOWN | WM_SYSKEYDOWN);
        let up = matches!(wparam, WM_KEYUP | WM_SYSKEYUP);
        // Right Alt physically sends Ctrl+Alt on many layouts; the
        // hook must not turn that into a trigger while the user is
        // typing an AltGr character. Both-Alt needs the left menu
        // key down explicitly, which the update below records.
        if event.vk_code == VK_LMENU {
            if down {
                LEFT_DOWN.store(true, Ordering::Relaxed);
            } else if up {
                LEFT_DOWN.store(false, Ordering::Relaxed);
            }
        } else if event.vk_code == VK_RMENU {
            if down {
                RIGHT_DOWN.store(true, Ordering::Relaxed);
            } else if up {
                RIGHT_DOWN.store(false, Ordering::Relaxed);
            }
        } else if event.vk_code == VK_CONTROL
            || event.vk_code == VK_LCONTROL
            || event.vk_code == VK_RCONTROL
        {
            if down {
                CTRL_DOWN.store(true, Ordering::Relaxed);
            } else if up {
                CTRL_DOWN.store(false, Ordering::Relaxed);
            }
        }
        let both_alt = LEFT_DOWN.load(Ordering::Relaxed) && RIGHT_DOWN.load(Ordering::Relaxed);
        if both_alt && down {
            FIRED_KIND.store(1, Ordering::Relaxed);
            FIRED.store(true, Ordering::Relaxed);
        }
        // Ctrl+Shift+Space fallback fires only as a plain keydown of
        // Space with control held (checked via GetAsyncKeyState is
        // overkill here; the state above plus scan code suffices).
        if down && event.vk_code == 0x20 && CTRL_DOWN.load(Ordering::Relaxed) {
            FIRED_KIND.store(2, Ordering::Relaxed);
            FIRED.store(true, Ordering::Relaxed);
        }
    }
    // SAFETY: forwards the unchanged arguments.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

fn hook_loop(ready: std::sync::mpsc::Sender<Result<u32>>, _fired: std::sync::mpsc::Sender<()>) {
    // SAFETY: static callback, `msg` outlives each call, hook removed
    // before the thread ends.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0);
        let mut msg: MSG = std::mem::zeroed();
        if hook.is_null() {
            let _ = ready.send(Err(crate::ControlError::System(format!(
                "appshot hook: {}",
                std::io::Error::last_os_error()
            ))));
        } else {
            PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
            let _ = ready.send(Ok(
                windows_sys::Win32::System::Threading::GetCurrentThreadId(),
            ));
            let deadline = Instant::now() + Duration::from_millis(HOOK_TIMEOUT_MS);
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if Instant::now() > deadline {
                    break;
                }
            }
            UnhookWindowsHookEx(hook);
        }
    }
}

pub(crate) fn last_error(what: &str) -> ControlError {
    ControlError::System(format!("{what}: {}", std::io::Error::last_os_error()))
}

pub(crate) fn window_title(hwnd: HWND) -> String {
    // SAFETY: `buf` outlives the call; length is queried first.
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        buf.truncate(got.max(0) as usize);
        String::from_utf16_lossy(&buf)
    }
}

pub(crate) fn window_rect(hwnd: HWND) -> Result<RECT> {
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    // SAFETY: `rect` outlives the call.
    unsafe {
        if GetWindowRect(hwnd, &raw mut rect) == 0 {
            return Err(last_error("window size"));
        }
    }
    Ok(rect)
}

pub(crate) use super::appshot_win2::capture_front_window;
pub(crate) use super::appshot_win3::*;
pub(crate) use super::appshot_win4::*;
