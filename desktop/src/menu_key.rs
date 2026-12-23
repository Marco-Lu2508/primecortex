//! Alt or F10 alone opens the menu of a window. Ours have none, and in
//! that invisible menu Windows waits for the next key while the page
//! stands still. Alt+Space and the window icon still open theirs.

use tao::platform::windows::WindowExtWindows as _;
use tao::window::Window;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{SC_KEYMENU, WM_SYSCOMMAND};

const ID: usize = 0x5043;

pub fn ignore(window: &Window) {
    // SAFETY: called on the window's own thread; the callback needs no data
    // and goes with the window.
    let _ = unsafe { SetWindowSubclass(HWND(window.hwnd() as *mut _), Some(filter), ID, 0) };
}

/// Whether the message asks for the menu without a letter. The low four
/// bits of the command belong to Windows.
fn is_bare_menu_key(message: u32, wparam: usize, lparam: isize) -> bool {
    message == WM_SYSCOMMAND && (wparam & 0xFFF0) as u32 == SC_KEYMENU && lparam == 0
}

unsafe extern "system" fn filter(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if is_bare_menu_key(message, wparam.0, lparam.0) {
        return LRESULT(0);
    }
    // SAFETY: passes the unchanged message on.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::SC_CLOSE;

    #[test]
    fn only_the_menu_key_alone_is_ignored() {
        let menu = SC_KEYMENU as usize;
        assert!(is_bare_menu_key(WM_SYSCOMMAND, menu, 0));
        assert!(is_bare_menu_key(WM_SYSCOMMAND, menu | 2, 0));
        assert!(!is_bare_menu_key(WM_SYSCOMMAND, menu, isize::from(b' ')));
        assert!(!is_bare_menu_key(WM_SYSCOMMAND, SC_CLOSE as usize, 0));
    }
}
