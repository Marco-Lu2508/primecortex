//! Hides the system pointer while the agent moves it. The app draws the
//! agent's own pointer, and two pointers on one screen are confusing.
//!
//! Windows only lets a program replace the pointer images for everybody,
//! and they stay replaced when it dies. A small process waits for our end
//! and brings them back then; the app does it again when it starts.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateCursor, DestroyCursor, SPI_SETCURSORS, SetSystemCursor, SystemParametersInfoW,
};

/// Every pointer image `SetSystemCursor` knows (`OCR_NORMAL` and so on).
const IMAGES: [u32; 14] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650,
    32651,
];
const SIDE: i32 = 32;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct State {
    hidden: bool,
    watched: bool,
}

/// Same as `State::hidden`, for the input hooks, which must not wait.
static HIDDEN: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<State> = Mutex::new(State {
    hidden: false,
    watched: false,
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Load the user's own pointer images again.
pub(crate) fn restore() {
    // SAFETY: reads the images from the user's settings; no pointers.
    unsafe { SystemParametersInfoW(SPI_SETCURSORS, 0, std::ptr::null_mut(), 0) };
}

/// Stays visible when nobody could bring it back after a crash.
pub(crate) fn hide() {
    let mut state = state();
    if state.hidden {
        return;
    }
    if !state.watched {
        state.watched = start_watcher().is_ok();
    }
    if !state.watched {
        return;
    }
    state.hidden = true;
    HIDDEN.store(true, Ordering::SeqCst);
    let keep = [0xFF_u8; (SIDE * SIDE / 8) as usize];
    let empty = [0_u8; (SIDE * SIDE / 8) as usize];
    for image in IMAGES {
        // SAFETY: both masks have the size of the image, and the system
        // takes over a cursor it accepts.
        unsafe {
            let blank = CreateCursor(
                GetModuleHandleW(std::ptr::null()),
                0,
                0,
                SIDE,
                SIDE,
                keep.as_ptr().cast(),
                empty.as_ptr().cast(),
            );
            if !blank.is_null() && SetSystemCursor(blank, image) == 0 {
                DestroyCursor(blank);
            }
        }
    }
}

pub(crate) fn show() {
    let mut state = state();
    if state.hidden {
        state.hidden = false;
        HIDDEN.store(false, Ordering::SeqCst);
        restore();
    }
}

pub(crate) fn is_hidden() -> bool {
    HIDDEN.load(Ordering::SeqCst)
}

fn start_watcher() -> std::io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};
    Command::new(std::env::current_exe()?)
        .args([crate::POINTER_WATCH, &std::process::id().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(drop)
}

/// Wait until process `pid` has ended, then restore the pointer.
pub(crate) fn watch(pid: u32) {
    // SAFETY: the handle is checked, used while open and closed once.
    unsafe {
        let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !process.is_null() {
            WaitForSingleObject(process, INFINITE);
            CloseHandle(process);
        }
    }
    restore();
}
