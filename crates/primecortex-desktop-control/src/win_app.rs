//! Win32 queries behind [`crate::app`]: the program under a point or
//! with the focus (by executable path or app user model id, never by
//! window title), elevation, and the secure-desktop check.

use crate::app::AppId;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, LPARAM, POINT};
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TokenElevation};
use windows_sys::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId,
    WindowFromPoint,
};
use windows_sys::core::BOOL;

// `QueryFullProcessImageNameW` flags: 0 = the plain path.
const PROCESS_NAME_PLAIN: u32 = 0;
/// `TOKEN_QUERY` access right for the elevation read.
const TOKEN_QUERY: u32 = 0x0008;

/// Read a wide string out of a fixed buffer.
fn wide(buf: &[u16], len: usize) -> String {
    String::from_utf16_lossy(&buf[..len.min(buf.len())])
}

/// Base name of a path (kept local: this module is Windows-only).
fn base_of(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_owned()
}

fn process_of(window: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: `pid` outlives the call; the system fills it.
    unsafe { GetWindowThreadProcessId(window, &mut pid) };
    pid
}

/// Store apps live in a frame of another process; their own window is a
/// child of it.
unsafe extern "system" fn other_process(window: HWND, out: LPARAM) -> BOOL {
    // SAFETY: `out` points to the caller's pair during the enumeration.
    let found = unsafe { &mut *(out as *mut (u32, u32)) };
    let pid = process_of(window);
    if pid != 0 && pid != found.0 {
        found.1 = pid;
        return 0;
    }
    1
}

/// The program behind one window. The top-level window decides: the
/// content of a web view belongs to a helper process, which would hide
/// that the window is our own.
fn describe(window: HWND, focused: bool) -> Option<AppId> {
    if window.is_null() {
        return None;
    }
    // SAFETY: plain query on a window handle.
    let root = unsafe { GetAncestor(window, GA_ROOT) };
    let root = if root.is_null() { window } else { root };
    let app = describe_process(process_of(root), focused)?;
    if !app.display.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        return Some(app);
    }
    let mut found = (process_of(root), 0u32);
    // SAFETY: the callback only runs during the call.
    unsafe { EnumChildWindows(root, Some(other_process), (&raw mut found) as LPARAM) };
    describe_process(found.1, focused).or(Some(app))
}

fn describe_process(pid: u32, focused: bool) -> Option<AppId> {
    if pid == 0 {
        return None;
    }
    // SAFETY: the handle is used for queries only and closed before
    // returning, on every path below.
    let process: HANDLE = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return None;
    }
    let mut app = AppId {
        id: String::new(),
        exe_path: None,
        display: String::new(),
        // An administrator's window is off limits, unless this app runs
        // as administrator too (then nothing is above it).
        // SAFETY: the pseudo handle needs no closing.
        elevated: is_elevated(process) && !is_elevated(unsafe { GetCurrentProcess() }),
        focused,
    };
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: the buffer is described exactly by `len`.
    let ok = unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_PLAIN, buf.as_mut_ptr(), &mut len)
    };
    if ok != 0 {
        let path = wide(&buf, len as usize);
        app.display = base_of(&path);
        app.id = app.display.clone();
        app.exe_path = Some(path);
    }
    // A packaged app is identified by its app user model id, so two
    // different apps that share an executable stay apart.
    let mut abuf = [0u16; 512];
    let mut alen = abuf.len() as u32;
    // SAFETY: same buffer discipline; a packaged app answers with
    // its id, a classic program with an error.
    let err = unsafe { GetApplicationUserModelId(process, &mut alen, abuf.as_mut_ptr()) };
    if err == 0 {
        let id = wide(&abuf, alen as usize).trim_end_matches('\0').to_owned();
        if !id.is_empty() {
            app.id = id;
            if app.display.is_empty() {
                app.display = app.exe_path.as_deref().map_or_else(String::new, base_of);
            }
        }
    }
    // SAFETY: `process` came from `OpenProcess` above.
    unsafe { CloseHandle(process) };
    (!app.id.is_empty()).then_some(app)
}

/// Whether the process runs elevated (its token is elevated).
fn is_elevated(process: HANDLE) -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `token` receives the handle only on success.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        // Refused: that process stands above ours.
        return true;
    }
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut needed = 0u32;
    // SAFETY: the buffer is exactly the `TOKEN_ELEVATION` struct.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut needed,
        )
    };
    // SAFETY: `token` came from `OpenProcessToken` above.
    unsafe { CloseHandle(token) };
    ok != 0 && elevation.TokenIsElevated != 0
}

/// The foreground (focused) program.
pub(crate) fn focused_app() -> Option<AppId> {
    // SAFETY: plain query; the returned handle is only read.
    let window = unsafe { GetForegroundWindow() };
    describe(window, true)
}

/// The program under the physical pixel.
pub(crate) fn app_at(pixel: (i32, i32)) -> Option<AppId> {
    // SAFETY: plain query; the returned handle is only read.
    let window = unsafe {
        WindowFromPoint(POINT {
            x: pixel.0,
            y: pixel.1,
        })
    };
    let foreground = unsafe { GetForegroundWindow() };
    describe(window, !window.is_null() && window == foreground)
}

/// Our own executable path.
pub(crate) fn own_exe() -> String {
    let mut buf = [0u16; 1024];
    // SAFETY: the buffer is described exactly; a null module is this
    // executable.
    let len = unsafe { GetModuleFileNameW(HMODULE::default(), buf.as_mut_ptr(), buf.len() as u32) };
    wide(&buf, len as usize)
}

/// Whether the input desktop is not the user's normal one (a UAC
/// prompt or a locked screen runs on a secure desktop).
pub(crate) fn on_secure_desktop() -> bool {
    // SAFETY: the handle is only compared and closed again below.
    unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if desktop.is_null() {
            // No input desktop at all: fail closed.
            return true;
        }
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            buf.as_mut_ptr().cast::<core::ffi::c_void>(),
            (buf.len() * 2) as u32,
            &mut needed,
        );
        CloseDesktop(desktop);
        if ok == 0 {
            return true;
        }
        // The reported length includes the terminating zero.
        let name = wide(&buf, (needed / 2) as usize);
        !name.trim_end_matches('\0').eq_ignore_ascii_case("Default")
    }
}
