//! The taskbar icon that exists while desktop control runs.
//!
//! Right-click offers Settings (which opens the app at the Skydive
//! settings); a left click toggles the floating bar. The icon is
//! removed when control ends. All Win32 here is best-effort: if the
//! shell refuses, the bar simply works without its icon.

use tao::event_loop::EventLoopProxy;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, IDI_APPLICATION, LoadIconW, MF_STRING,
    PostMessageW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_RETURNCMD, TrackPopupMenuEx,
    WM_RBUTTONUP,
};
use windows::core::PCWSTR;

/// Callback message for tray events (above `WM_APP`).
const TRAY_MESSAGE: u32 = 0x8000 + 41;
/// Menu command id for Settings.
const CMD_SETTINGS: usize = 1;
/// Tray icon id (one icon per window).
const ICON_ID: u32 = 1;

/// A tray icon owned by the bar window.
pub struct Tray {
    /// Hidden message window that receives the tray callback.
    sink: HWND,
}

/// The sink's class name.
const SINK_CLASS: &[u16] = &[
    b'P' as u16,
    b'c' as u16,
    b'T' as u16,
    b'r' as u16,
    b'a' as u16,
    b'y' as u16,
    b'S' as u16,
    b'i' as u16,
    b'n' as u16,
    b'k' as u16,
    0,
];

/// Create (once) the hidden sink window and its class.
fn ensure_sink(proxy: EventLoopProxy<crate::UserEvent>) -> Option<HWND> {
    use windows::Win32::Foundation::HINSTANCE;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, WNDCLASSW, WS_OVERLAPPED,
    };
    // The proxy travels in a static so the bare window proc can
    // reach it; one tray at a time is enforced by `Bar`.
    static PROXY: std::sync::Mutex<Option<EventLoopProxy<crate::UserEvent>>> =
        std::sync::Mutex::new(None);
    if let Ok(mut slot) = PROXY.lock() {
        *slot = Some(proxy);
    }
    // SAFETY: class registration and window creation are plain calls;
    // the proc only forwards tray requests to the stored proxy.
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let instance = HINSTANCE(module.0);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(sink_proc),
            hInstance: instance,
            lpszClassName: PCWSTR(SINK_CLASS.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            Default::default(),
            PCWSTR(SINK_CLASS.as_ptr()),
            PCWSTR(SINK_CLASS.as_ptr()),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
        .ok()?;
        Some(hwnd)
    }
}

unsafe extern "system" fn sink_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == TRAY_MESSAGE {
        if lparam.0 as u32 == WM_RBUTTONUP {
            show_menu(window);
        } else if wparam.0 == CMD_SETTINGS {
            static PROXY: std::sync::Mutex<Option<EventLoopProxy<crate::UserEvent>>> =
                std::sync::Mutex::new(None);
            if let Ok(slot) = PROXY.lock()
                && let Some(proxy) = slot.as_ref()
            {
                let _ =
                    proxy.send_event(crate::UserEvent::Bar(crate::bar::BarAction::TraySettings));
            }
        }
        return LRESULT(0);
    }
    // SAFETY: forwards everything else to the default proc.
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(window, message, wparam, lparam)
    }
}

/// The menu shown on right-click: Settings.
fn show_menu(window: HWND) {
    // SAFETY: plain queries and menu calls on handles we own.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let label = wide("Settings");
        let added = AppendMenuW(menu, MF_STRING, CMD_SETTINGS, PCWSTR(label.as_ptr()));
        if added.is_err() {
            let _ = DestroyMenu(menu);
            return;
        }
        let mut point = POINT { x: 0, y: 0 };
        let _ = GetCursorPos(&mut point);
        // The window must be foreground for the menu to dismiss.
        let _ = SetForegroundWindow(window);
        let chosen = TrackPopupMenuEx(
            menu,
            TPM_RETURNCMD.0 | TPM_BOTTOMALIGN.0,
            point.x,
            point.y,
            window,
            None,
        );
        let _ = DestroyMenu(menu);
        // Dismiss the menu cleanly on the next message turn.
        let _ = PostMessageW(Some(window), 0, WPARAM(0), LPARAM(0));
        if chosen.0 as usize == CMD_SETTINGS {
            let _ = PostMessageW(Some(window), TRAY_MESSAGE, WPARAM(CMD_SETTINGS), LPARAM(0));
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

impl Tray {
    /// Add the icon. `window` is the bar's window (its handle owns
    /// nothing here; the hidden sink receives the callbacks), and
    /// `proxy` carries tray requests back to the main loop.
    /// `None` when the shell refuses.
    pub fn install(window: HWND, proxy: EventLoopProxy<crate::UserEvent>) -> Option<Self> {
        if window.0.is_null() {
            return None;
        }
        let sink = ensure_sink(proxy.clone())?;
        // SAFETY: the data block is fully initialized by `default()`
        // plus the fields below; both windows outlive the icon
        // because `Bar` drops the tray before its windows.
        unsafe {
            let mut tip = [0u16; 128];
            for (slot, ch) in tip.iter_mut().zip(wide("PrimeCortex Skydive")) {
                *slot = ch;
            }
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: sink,
                uID: ICON_ID,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: TRAY_MESSAGE,
                hIcon: LoadIconW(None, IDI_APPLICATION).ok()?,
                szTip: tip,
                ..Default::default()
            };
            if Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
                Some(Self { sink })
            } else {
                None
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: only our own icon is deleted.
        unsafe {
            let data = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.sink,
                uID: ICON_ID,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        }
    }
}
