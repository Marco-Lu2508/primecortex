//! Tray thread for the desktop shell: owns the hidden tray window,
//! shows toasts sent from the UI thread, and reports clicks. Split
//! from `tray.rs` so each file stays reviewable.

use std::sync::mpsc;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_REALTIME, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    IDI_APPLICATION, LoadIconW, RegisterClassW, TranslateMessage, WM_DESTROY, WM_USER, WNDCLASSW,
    WS_OVERLAPPED,
};
use windows::core::w;

/// Tray callback message.
pub const TRAY_CALLBACK: u32 = WM_USER + 41;
const ICON_ID: u32 = 1;

/// Clicks waiting for the event loop: `(chat hint, sequence)`. The
/// chat id is attached by the shell when it shows the toast; the
/// tray thread only reports the click itself.
pub static CLICKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: plain message dispatch; the callback bit only sets a flag.
    unsafe {
        if msg == TRAY_CALLBACK {
            let event = (lparam.0 as u32) & 0xffff;
            if event == 1024 || event == 1029 {
                CLICKED.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            return LRESULT(0);
        }
        if msg == WM_DESTROY {
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

fn wide(text: &str, cap: usize) -> Vec<u16> {
    let mut v: Vec<u16> = text.encode_utf16().take(cap).collect();
    v.push(0);
    v
}

/// Take a pending click flag.
pub fn take_clicked() -> bool {
    CLICKED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

struct TrayWindow {
    hwnd: HWND,
}

impl TrayWindow {
    fn new() -> Result<Self, String> {
        // SAFETY: registers a class whose proc outlives the window.
        unsafe {
            let class_name = w!("PrimeCortexTray");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: HINSTANCE::default(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let mut pt = POINT { x: 0, y: 0 };
            let _ = GetCursorPos(&mut pt);
            let hwnd = CreateWindowExW(
                Default::default(),
                class_name,
                w!("PrimeCortex"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(HINSTANCE::default()),
                Some(std::ptr::null::<std::ffi::c_void>()),
            )
            .map_err(|e| e.to_string())?;
            Ok(Self { hwnd })
        }
    }

    fn data(&self, tip: &str) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: ICON_ID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: TRAY_CALLBACK,
            ..Default::default()
        };
        let tip_w = wide(tip, 127);
        data.szTip[..tip_w.len()].copy_from_slice(&tip_w);
        // SAFETY: shared application icon; lives for the process.
        unsafe {
            if let Ok(icon) = LoadIconW(None, IDI_APPLICATION) {
                data.hIcon = icon;
            }
        }
        data
    }

    fn install(&self) -> Result<(), String> {
        let data = self.data("PrimeCortex");
        // SAFETY: `data` outlives the call.
        if !unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool() {
            return Err("tray icon could not be added".into());
        }
        let mut versioned = data;
        versioned.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: `versioned` outlives the call.
        let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &versioned) };
        Ok(())
    }

    fn toast(&self, title: &str, body: &str) {
        let mut data = self.data("PrimeCortex");
        data.uFlags |= NIF_INFO | NIF_REALTIME;
        data.dwInfoFlags = NIIF_INFO;
        let title_w = wide(title, 63);
        data.szInfoTitle[..title_w.len()].copy_from_slice(&title_w);
        let body_w = wide(body, 255);
        data.szInfo[..body_w.len()].copy_from_slice(&body_w);
        // SAFETY: `data` outlives the call.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn pump_timeout(&self, timeout_ms: u32) -> bool {
        let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
        // SAFETY: `msg` outlives each call.
        let got = unsafe {
            windows::Win32::UI::WindowsAndMessaging::MsgWaitForMultipleObjects(
                None,
                false,
                timeout_ms,
                windows::Win32::UI::WindowsAndMessaging::QS_ALLINPUT,
            )
        };
        if got.0 == 0xffffffff {
            return true;
        }
        // SAFETY: `msg` is filled by the retrieve below.
        let retrieved = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if retrieved.0 <= 0 {
            return false;
        }
        // SAFETY: `msg` is a live queued message.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        true
    }
}

impl Drop for TrayWindow {
    fn drop(&mut self) {
        let data = self.data("PrimeCortex");
        // SAFETY: `data` outlives the call; handles are ours.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &data);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Start the tray thread. `ready` fires once the icon is installed;
/// toasts arrive on the returned sender; clicks set `CLICKED`.
pub fn spawn(
    ready: mpsc::Sender<()>,
) -> (mpsc::Sender<(String, String)>, std::thread::JoinHandle<()>) {
    let (toast_tx, toast_rx) = mpsc::channel::<(String, String)>();
    let handle = std::thread::spawn(move || {
        let Ok(window) = TrayWindow::new() else {
            return;
        };
        if window.install().is_err() {
            return;
        }
        let _ = ready.send(());
        loop {
            match toast_rx.try_recv() {
                Ok((title, body)) => window.toast(&title, &body),
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {
                    if !window.pump_timeout(50) {
                        break;
                    }
                }
            }
        }
    });
    (toast_tx, handle)
}

#[cfg(test)]
mod tests {
    #[test]
    fn wide_caps_and_terminates() {
        let v = super::wide("hello world", 3);
        assert_eq!(v.len(), 4);
        assert_eq!(v[3], 0);
    }
}
