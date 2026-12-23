//! Front-window capture for Appshots: a picture of the window plus the
//! text its accessibility tree exposes. The picture uses
//! `PrintWindow` with `PW_RENDERFULLCONTENT` so GPU-drawn windows
//! (browsers, editors) render into the picture instead of staying
//! black; `Windows.Graphics.Capture` is not used because it needs a
//! borderless-capture opt-in per window and a WinRT async pump
//! PrintWindow avoids. Text comes from UI Automation with a time
//! budget, a node cap and a character cap; password fields are
//! skipped entirely, and PrimeCortex itself is never captured.

use crate::Result;

/// Longest side of an appshot picture, in pixels.
#[allow(dead_code)]
pub const MAX_APPSHOT_SIDE: u32 = 1600;
/// Longest text handed to the UI, in characters.
#[allow(dead_code)]
pub const MAX_APPSHOT_TEXT_CHARS: usize = 24_000;
/// Longest time the accessibility walk may run.
#[allow(dead_code)]
pub const APPSHOT_TEXT_BUDGET_MS: u64 = 2_500;
/// Most accessibility nodes visited for one appshot.
#[allow(dead_code)]
pub const APPSHOT_MAX_NODES: usize = 800;

/// One captured front window.
#[derive(Debug, Clone)]
pub struct Appshot {
    /// PNG bytes of the window picture.
    pub png: Vec<u8>,
    /// Text from the window's accessibility tree (password fields
    /// omitted, capped at [`MAX_APPSHOT_TEXT_CHARS`]).
    pub text: String,
    /// Window title, without any typed content.
    pub title: String,
    /// Width of the picture after scaling.
    pub width: u32,
    /// Height of the picture after scaling.
    pub height: u32,
}

/// Trigger kind fired since the last check (consumes the flag):
/// 1 = both Alt keys, 2 = Ctrl+Shift+Space, 0 = none. Windows only.
pub fn appshot_hook_fired() -> u8 {
    #[cfg(windows)]
    return crate::appshot_win::take_fired();
    #[cfg(not(windows))]
    0
}

/// Capture the current foreground window. `own_pid` windows are
/// refused so PrimeCortex never appshots itself.
pub fn capture_front_window(own_pid: u32) -> Result<Appshot> {
    #[cfg(windows)]
    return crate::appshot_win::capture_front_window(own_pid);
    #[cfg(not(windows))]
    {
        let _ = own_pid;
        Err(crate::ControlError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_are_sane() {
        const { assert!(MAX_APPSHOT_SIDE >= 800 && MAX_APPSHOT_SIDE <= 4096) }
        const { assert!(MAX_APPSHOT_TEXT_CHARS >= 4000) }
        const { assert!(APPSHOT_TEXT_BUDGET_MS >= 500) }
        const { assert!(APPSHOT_MAX_NODES >= 100) }
        assert_eq!(MAX_APPSHOT_SIDE, 1600);
    }
}
