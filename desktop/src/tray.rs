//! The icon in the notification area: a menu and Windows notifications.
//!
//! Its hidden window lives on the main thread, whose event loop already
//! dispatches the messages.

use crate::UserEvent;
use std::cell::RefCell;
use tao::event_loop::EventLoopProxy;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NONE, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT, NOTIFYICON_VERSION_4,
    NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, IDI_APPLICATION, LoadIconW, MF_SEPARATOR, MF_STRING, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCWSTR, w};

const CALLBACK: u32 = WM_APP + 41;
/// Resource id that `winresource` gives the program icon.
const PROGRAM_ICON: PCWSTR = PCWSTR(std::ptr::without_provenance(1));

#[derive(Debug)]
pub enum TrayEvent {
    Open,
    Settings,
    Quit,
    /// A notification was clicked; the chat it was about.
    Toast(String),
}

/// Menu texts in the language of the UI.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(default)]
pub struct Labels {
    pub open: String,
    pub settings: String,
    pub quit: String,
}

impl Default for Labels {
    fn default() -> Self {
        Self {
            open: "Open PrimeCortex".into(),
            settings: "Settings".into(),
            quit: "Quit".into(),
        }
    }
}

struct State {
    proxy: EventLoopProxy<UserEvent>,
    labels: Labels,
    toast_chat: String,
    /// Explorer restarted and forgot all icons.
    taskbar_created: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn emit(event: TrayEvent) {
    STATE.with_borrow(|s| {
        if let Some(s) = s {
            let _ = s.proxy.send_event(UserEvent::Tray(event));
        }
    });
}

pub struct Tray {
    window: HWND,
}

impl Tray {
    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Result<Self, String> {
        // SAFETY: registers a class whose procedure lives as long as the
        // program and creates one hidden window of it.
        let window = unsafe {
            let module = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let class = WNDCLASSW {
                lpfnWndProc: Some(on_message),
                hInstance: module.into(),
                lpszClassName: w!("PrimeCortexTray"),
                ..Default::default()
            };
            RegisterClassW(&raw const class);
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("PrimeCortex tray"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(module.into()),
                None,
            )
            .map_err(|e| e.to_string())?
        };
        STATE.set(Some(State {
            proxy,
            labels: Labels::default(),
            toast_chat: String::new(),
            // SAFETY: a constant, terminated string.
            taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        }));
        add_icon(window);
        Ok(Self { window })
    }

    pub fn set_labels(&self, labels: Labels) {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                s.labels = labels;
            }
        });
    }

    /// Show a notification; a click reports `chat`.
    pub fn toast(&self, chat: &str, title: &str, body: &str) {
        STATE.with_borrow_mut(|s| {
            if let Some(s) = s {
                chat.clone_into(&mut s.toast_chat);
            }
        });
        let mut data = icon_data(self.window);
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_NONE;
        fill(&mut data.szInfoTitle, title);
        fill(&mut data.szInfo, body);
        // SAFETY: `data` outlives the call.
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) };
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        let data = icon_data(self.window);
        // SAFETY: our own icon and window.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &raw const data);
            let _ = DestroyWindow(self.window);
        }
    }
}

/// Copy `text` into a fixed buffer, cut to fit and terminated.
fn fill(to: &mut [u16], text: &str) {
    let mut at = 0;
    for c in text.chars() {
        let mut units = [0; 2];
        let units = c.encode_utf16(&mut units);
        if at + units.len() >= to.len() {
            break;
        }
        to[at..at + units.len()].copy_from_slice(units);
        at += units.len();
    }
    to[at] = 0;
}

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    // SAFETY: shared icons of this module and of the system.
    let icon = unsafe {
        GetModuleHandleW(None)
            .and_then(|m| LoadIconW(Some(m.into()), PROGRAM_ICON))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
    };
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: CALLBACK,
        hIcon: icon.unwrap_or_default(),
        ..Default::default()
    };
    fill(&mut data.szTip, "PrimeCortex");
    data
}

fn add_icon(window: HWND) {
    let mut data = icon_data(window);
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    // SAFETY: `data` outlives the calls.
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &raw const data);
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &raw const data);
    }
}

fn menu(window: HWND) {
    let Some(labels) = STATE.with_borrow(|s| s.as_ref().map(|s| s.labels.clone())) else {
        return;
    };
    // SAFETY: the menu is created, shown and destroyed here. The window
    // has to be in front, or the menu would not close on a click outside.
    let chosen = unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(menu, MF_STRING, 1, &HSTRING::from(labels.open));
        let _ = AppendMenuW(menu, MF_STRING, 2, &HSTRING::from(labels.settings));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, 3, &HSTRING::from(labels.quit));
        let mut at = POINT::default();
        let _ = GetCursorPos(&raw mut at);
        let _ = SetForegroundWindow(window);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
        let chosen = TrackPopupMenu(menu, flags, at.x, at.y, None, window, None);
        let _ = DestroyMenu(menu);
        chosen.0
    };
    match chosen {
        1 => emit(TrayEvent::Open),
        2 => emit(TrayEvent::Settings),
        3 => emit(TrayEvent::Quit),
        _ => {}
    }
}

unsafe extern "system" fn on_message(
    window: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == CALLBACK {
        match lparam.0 as u32 & 0xffff {
            NIN_SELECT => emit(TrayEvent::Open),
            WM_CONTEXTMENU => menu(window),
            NIN_BALLOONUSERCLICK => {
                let chat = STATE.with_borrow(|s| s.as_ref().map(|s| s.toast_chat.clone()));
                emit(TrayEvent::Toast(chat.unwrap_or_default()));
            }
            _ => {}
        }
        return LRESULT(0);
    }
    if STATE.with_borrow(|s| s.as_ref().is_some_and(|s| s.taskbar_created == msg)) {
        add_icon(window);
    }
    // SAFETY: default handling of the unchanged message.
    unsafe { DefWindowProcW(window, msg, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn long_texts_are_cut_between_characters() {
        let mut buf = [7u16; 6];
        super::fill(&mut buf, "abc🚀🚀");
        let end = buf.iter().position(|c| *c == 0).unwrap();
        assert_eq!(String::from_utf16(&buf[..end]).unwrap(), "abc🚀");
    }
}
