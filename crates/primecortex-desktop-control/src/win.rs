//! Win32 backend: GDI capture, `SendInput`, low-level input hooks.

use crate::geometry::{fit, to_absolute};
use crate::keys::is_extended;
use crate::win_pointer;
use crate::{
    Action, Button, ControlError, DOUBLE_ESC_MS, Frame, Point, Result, ScreenRect,
    TAKEOVER_IDLE_MS, encode_jpeg, parse_combo,
};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use windows_sys::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, GetMonitorInfoW, HALFTONE,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow, ReleaseDC, SRCCOPY,
    SelectObject, SetStretchBltMode, StretchBlt,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetDoubleClickTime, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetCursorPos, GetForegroundWindow, GetMessageW, GetSystemMetrics,
    KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PostThreadMessageW, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP, WM_KEYDOWN, WM_MOUSEMOVE, WM_QUIT,
    WM_SYSKEYDOWN,
};

/// Marks our own input so the hooks can tell it from the user's.
const OWN_INPUT: usize = 0x5043_5831;
/// Pointer jitter below this distance is not a takeover.
const MOVE_THRESHOLD_PX: i32 = 12;
const WHEEL_NOTCH: i32 = 120;
const VK_ESCAPE: u32 = 0x1B;

// Hook callbacks cannot carry context, so their state is global. One
// guard at a time is enforced by `ACTIVE`.
static ACTIVE: AtomicBool = AtomicBool::new(false);
static STOPPED: AtomicBool = AtomicBool::new(false);
static LAST_USER_MS: AtomicU64 = AtomicU64::new(0);
static LAST_ESC_MS: AtomicU64 = AtomicU64::new(0);
/// Time and place of the last own click.
static LAST_CLICK: std::sync::Mutex<Option<(u64, (i32, i32))>> = std::sync::Mutex::new(None);
static ANCHOR_X: AtomicI32 = AtomicI32::new(i32::MIN);
static ANCHOR_Y: AtomicI32 = AtomicI32::new(i32::MIN);

/// Milliseconds since the first call; never 0.
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    start.elapsed().as_millis() as u64 + 1
}

fn last_error(what: &str) -> ControlError {
    ControlError::System(format!("{what}: {}", std::io::Error::last_os_error()))
}

/// Physical pixels on every screen, whatever the process default is.
fn use_physical_pixels() {
    // SAFETY: changes only the calling thread's DPI mode.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn virtual_desktop() -> ScreenRect {
    // SAFETY: plain system queries.
    unsafe {
        ScreenRect {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

fn cursor() -> (i32, i32) {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: `p` outlives the call.
    unsafe { GetCursorPos(&mut p) };
    (p.x, p.y)
}

/// Screen of the active window, else the one under the pointer.
fn active_screen() -> Result<ScreenRect> {
    // SAFETY: handles are only passed back to the system, and `info`
    // carries its size as required.
    unsafe {
        let window = GetForegroundWindow();
        let monitor = if window.is_null() {
            let (x, y) = cursor();
            MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST)
        };
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return Err(last_error("no screen"));
        }
        let r = info.rcMonitor;
        Ok(ScreenRect {
            left: r.left,
            top: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
        })
    }
}

pub(crate) fn capture(max_side: u32, quality: u8) -> Result<Frame> {
    use_physical_pixels();
    let screen = active_screen()?;
    let (w, h) = fit(screen.width, screen.height, max_side);
    let mut bgra = vec![0u8; w as usize * h as usize * 4];
    // SAFETY: every handle is released on all paths below, and the
    // pixel buffer has exactly the size described by `info`.
    let error = unsafe {
        let source = GetDC(std::ptr::null_mut());
        if source.is_null() {
            return Err(last_error("no screen access"));
        }
        let memory = CreateCompatibleDC(source);
        let bitmap = CreateCompatibleBitmap(source, w, h);
        let previous = SelectObject(memory, bitmap);
        SetStretchBltMode(memory, HALFTONE);
        let copied = StretchBlt(
            memory,
            0,
            0,
            w,
            h,
            source,
            screen.left,
            screen.top,
            screen.width,
            screen.height,
            SRCCOPY,
        );
        let mut error = (copied == 0).then(|| last_error("screen capture"));
        // The bitmap must not be selected while its bits are read.
        SelectObject(memory, previous);
        if error.is_none() {
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let lines = GetDIBits(
                memory,
                bitmap,
                0,
                h as u32,
                bgra.as_mut_ptr().cast(),
                &mut info,
                DIB_RGB_COLORS,
            );
            if lines != h {
                error = Some(last_error("screen pixels"));
            }
        }
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), source);
        error
    };
    if let Some(e) = error {
        return Err(e);
    }
    let rgb: Vec<u8> = bgra
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0]])
        .collect();
    Ok(Frame {
        jpeg: encode_jpeg(&rgb, w as u32, h as u32, quality)?,
        width: w as u32,
        height: h as u32,
        screen,
    })
}

/// To the hook thread itself: the user needs their pointer.
const WM_POINTER_BACK: u32 = WM_APP + 1;

/// Runs inside a hook, which has to return quickly.
fn note_user_input() {
    LAST_USER_MS.store(now_ms(), Ordering::Relaxed);
    if win_pointer::is_hidden() {
        // SAFETY: hooks run on the thread that set them, which has a queue.
        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_POINTER_BACK, 0, 0) };
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for `code >= 0` the system passes a valid struct.
        let event = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        let down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        if event.dwExtraInfo != OWN_INPUT && down {
            note_user_input();
            if event.vkCode == VK_ESCAPE {
                let now = now_ms();
                let before = LAST_ESC_MS.swap(now, Ordering::Relaxed);
                if before != 0 && now - before <= DOUBLE_ESC_MS {
                    STOPPED.store(true, Ordering::SeqCst);
                }
            } else {
                LAST_ESC_MS.store(0, Ordering::Relaxed);
            }
        }
    }
    // SAFETY: forwards the unchanged arguments.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        // SAFETY: for `code >= 0` the system passes a valid struct.
        let event = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if event.dwExtraInfo == OWN_INPUT {
            ANCHOR_X.store(event.pt.x, Ordering::Relaxed);
            ANCHOR_Y.store(event.pt.y, Ordering::Relaxed);
        } else if wparam as u32 == WM_MOUSEMOVE {
            let (ax, ay) = (
                ANCHOR_X.load(Ordering::Relaxed),
                ANCHOR_Y.load(Ordering::Relaxed),
            );
            let far = |a: i32, b: i32| a.abs_diff(b) >= MOVE_THRESHOLD_PX as u32;
            if ax == i32::MIN {
                ANCHOR_X.store(event.pt.x, Ordering::Relaxed);
                ANCHOR_Y.store(event.pt.y, Ordering::Relaxed);
            } else if far(ax, event.pt.x) || far(ay, event.pt.y) {
                ANCHOR_X.store(event.pt.x, Ordering::Relaxed);
                ANCHOR_Y.store(event.pt.y, Ordering::Relaxed);
                note_user_input();
            }
        } else {
            note_user_input();
        }
    }
    // SAFETY: forwards the unchanged arguments.
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// Thread with a message loop, as low-level hooks need one.
pub(crate) struct HookThread {
    thread_id: u32,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HookThread {
    pub(crate) fn start() -> Result<Self> {
        if ACTIVE.swap(true, Ordering::SeqCst) {
            return Err(ControlError::System(
                "desktop control is already in use".into(),
            ));
        }
        STOPPED.store(false, Ordering::SeqCst);
        LAST_USER_MS.store(0, Ordering::Relaxed);
        LAST_ESC_MS.store(0, Ordering::Relaxed);
        ANCHOR_X.store(i32::MIN, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || hook_loop(&tx));
        match rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                thread_id,
                handle: Some(handle),
            }),
            other => {
                let _ = handle.join();
                ACTIVE.store(false, Ordering::SeqCst);
                Err(match other {
                    Ok(Err(e)) => e,
                    _ => ControlError::System("input guard did not start".into()),
                })
            }
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        if STOPPED.load(Ordering::SeqCst) {
            return Err(ControlError::Stopped);
        }
        let last = LAST_USER_MS.load(Ordering::Relaxed);
        if last != 0 && now_ms().saturating_sub(last) < TAKEOVER_IDLE_MS {
            return Err(ControlError::UserActive);
        }
        Ok(())
    }

    pub(crate) fn stop(&self) {
        STOPPED.store(true, Ordering::SeqCst);
    }

    pub(crate) fn resume(&self) {
        LAST_ESC_MS.store(0, Ordering::Relaxed);
        STOPPED.store(false, Ordering::SeqCst);
    }
}

impl Drop for HookThread {
    fn drop(&mut self) {
        // SAFETY: posts to our own thread, which has a message queue.
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        win_pointer::show();
        ACTIVE.store(false, Ordering::SeqCst);
    }
}

fn hook_loop(ready: &mpsc::Sender<Result<u32>>) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{PM_NOREMOVE, PeekMessageW};
    use_physical_pixels();
    // SAFETY: the callbacks are static functions, `msg` outlives each
    // call, and both hooks are removed before the thread ends.
    unsafe {
        let module = GetModuleHandleW(std::ptr::null());
        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0);
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0);
        let mut msg: MSG = std::mem::zeroed();
        if keyboard.is_null() || mouse.is_null() {
            let _ = ready.send(Err(last_error("input guard")));
        } else {
            // Creates the queue, so an early quit message is not lost.
            PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
            let _ = ready.send(Ok(GetCurrentThreadId()));
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                if msg.message == WM_POINTER_BACK {
                    win_pointer::show();
                }
            }
        }
        if !keyboard.is_null() {
            UnhookWindowsHookEx(keyboard);
        }
        if !mouse.is_null() {
            UnhookWindowsHookEx(mouse);
        }
    }
}

fn send(inputs: &[INPUT]) -> Result<()> {
    // SAFETY: pointer and length describe the same slice.
    let sent = unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    if sent as usize == inputs.len() {
        Ok(())
    } else {
        Err(last_error("Windows refused the input"))
    }
}

fn mouse(flags: u32, data: i32, at: (i32, i32)) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: at.0,
                dy: at.1,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OWN_INPUT,
            },
        },
    }
}

fn key(code: u16, scan: u16, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: code,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OWN_INPUT,
            },
        },
    }
}

fn move_to(pixel: (i32, i32), desktop: ScreenRect) -> Result<()> {
    let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    send(&[mouse(flags, 0, to_absolute(pixel, desktop))])
}

/// Move visibly instead of jumping, checking the guard on the way.
fn glide(guard: &HookThread, target: (i32, i32), ms: u32) -> Result<()> {
    const STEP_MS: u32 = 8;
    let desktop = virtual_desktop();
    let from = cursor();
    let steps = (ms / STEP_MS).max(1);
    for i in 1..=steps {
        guard.check()?;
        let t = f64::from(i) / f64::from(steps);
        let eased = t * t * (3.0 - 2.0 * t);
        let axis = |a: i32, b: i32| a + (f64::from(b - a) * eased).round() as i32;
        move_to((axis(from.0, target.0), axis(from.1, target.1)), desktop)?;
        if i < steps {
            std::thread::sleep(Duration::from_millis(u64::from(STEP_MS)));
        }
    }
    Ok(())
}

fn type_text(guard: &HookThread, text: &str) -> Result<()> {
    for ch in text.chars().filter(|c| *c != '\r') {
        guard.check()?;
        match ch {
            '\n' => press(guard, &[0x0D], 0)?,
            '\t' => press(guard, &[0x09], 0)?,
            _ => {
                let mut units = [0u16; 2];
                let inputs: Vec<INPUT> = ch
                    .encode_utf16(&mut units)
                    .iter()
                    .flat_map(|u| {
                        [
                            key(0, *u, KEYEVENTF_UNICODE),
                            key(0, *u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                        ]
                    })
                    .collect();
                send(&inputs)?;
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

/// Sleep in short slices, so the user can take over at any time.
fn pause(guard: &HookThread, ms: u32) -> Result<()> {
    let end = now_ms() + u64::from(ms);
    loop {
        let left = end.saturating_sub(now_ms());
        if left == 0 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(left.min(20)));
        guard.check()?;
    }
}

/// Press all keys, hold them, then release them in reverse order.
fn press(guard: &HookThread, codes: &[u16], hold_ms: u32) -> Result<()> {
    let flag = |c: u16| {
        if is_extended(c) {
            KEYEVENTF_EXTENDEDKEY
        } else {
            0
        }
    };
    let ups: Vec<INPUT> = codes
        .iter()
        .rev()
        .map(|c| key(*c, 0, flag(*c) | KEYEVENTF_KEYUP))
        .collect();
    let downs: Vec<INPUT> = codes.iter().map(|c| key(*c, 0, flag(*c))).collect();
    let pressed = send(&downs).and_then(|()| pause(guard, hold_ms));
    let released = send(&ups);
    pressed.and(released)
}

pub(crate) fn perform(
    guard: &HookThread,
    action: &Action,
    screen: ScreenRect,
    glide_ms: u32,
) -> Result<()> {
    use_physical_pixels();
    guard.check()?;
    win_pointer::hide();
    // They may have moved the mouse just before it was hidden.
    if let Err(e) = guard.check() {
        win_pointer::show();
        return Err(e);
    }
    let go = |x: f64, y: f64| glide(guard, Point { x, y }.to_pixel(screen), glide_ms);
    match action {
        Action::Move { x, y } => go(*x, *y),
        Action::Click {
            x,
            y,
            button,
            count,
        } => {
            go(*x, *y)?;
            let (down, up) = match button {
                Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            };
            // Two separate clicks on one spot must not become a double
            // click, which would select a word instead.
            let at = Point { x: *x, y: *y }.to_pixel(screen);
            // SAFETY: reads a system setting.
            let pause = u64::from(unsafe { GetDoubleClickTime() }) + 20;
            let last = LAST_CLICK.lock().ok().and_then(|l| *l);
            if let Some((when, spot)) = last
                && (spot.0 - at.0).abs() <= 4
                && (spot.1 - at.1).abs() <= 4
            {
                let passed = now_ms().saturating_sub(when);
                std::thread::sleep(Duration::from_millis(pause.saturating_sub(passed)));
            }
            if let Ok(mut l) = LAST_CLICK.lock() {
                *l = Some((now_ms(), at));
            }
            for _ in 0..*count {
                guard.check()?;
                send(&[mouse(down, 0, (0, 0)), mouse(up, 0, (0, 0))])?;
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        }
        Action::Drag { x, y, to_x, to_y } => {
            go(*x, *y)?;
            send(&[mouse(MOUSEEVENTF_LEFTDOWN, 0, (0, 0))])?;
            std::thread::sleep(Duration::from_millis(40));
            let target = Point { x: *to_x, y: *to_y }.to_pixel(screen);
            // Many apps ignore a drag without intermediate moves.
            let moved = glide(guard, target, glide_ms.max(160));
            let released = send(&[mouse(MOUSEEVENTF_LEFTUP, 0, (0, 0))]);
            moved.and(released)
        }
        Action::Scroll { x, y, dx, dy } => {
            go(*x, *y)?;
            // Windows counts wheel up as positive.
            for (flag, notches) in [(MOUSEEVENTF_WHEEL, -*dy), (MOUSEEVENTF_HWHEEL, *dx)] {
                for _ in 0..notches.unsigned_abs() {
                    guard.check()?;
                    send(&[mouse(flag, notches.signum() * WHEEL_NOTCH, (0, 0))])?;
                    std::thread::sleep(Duration::from_millis(6));
                }
            }
            Ok(())
        }
        Action::Type { text } => type_text(guard, text),
        Action::Keys { keys, hold_ms } => press(guard, &parse_combo(keys)?.codes, *hold_ms),
        Action::Wait { ms } => pause(guard, *ms),
    }
}
