//! Second half of the Appshot Windows backend (automation plumbing).

use super::appshot_win::*;

/// Element for a window handle through a fresh automation object.
pub(crate) fn element_from_handle(hwnd: HWND) -> Option<*mut c_void> {
    let mut automation: *mut c_void = std::ptr::null_mut();
    // SAFETY: CoCreateInstance writes `automation` on success.
    let hr = unsafe {
        CoCreateInstance(
            &CUIAutomation,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IUIAUTOMATION,
            &raw mut automation,
        )
    };
    if hr as u32 >= 0x8000_0000 || automation.is_null() {
        return None;
    }
    // ElementFromHandle is slot 6 on IUIAutomation.
    type FromHandleFn = unsafe extern "system" fn(*mut c_void, HWND, *mut *mut c_void) -> i32;
    // SAFETY: slot 6 is ElementFromHandle; `out` is set by the call.
    let from_handle: FromHandleFn =
        unsafe { std::mem::transmute(*(automation as *const *const usize).offset(6)) };
    let mut element: *mut c_void = std::ptr::null_mut();
    // SAFETY: `element` is set by the call on success.
    let hr2 = unsafe { from_handle(automation, hwnd, &raw mut element) };
    release(automation);
    if hr2 as u32 >= 0x8000_0000 {
        return None;
    }
    Some(element)
}

/// Capture the foreground window; refuses our own process.
pub fn capture_front_window(own_pid: u32) -> Result<Appshot> {
    // SAFETY: handle queries only.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Err(ControlError::System("no foreground window".into()));
    }
    let mut pid: u32 = 0;
    // SAFETY: `pid` outlives the call.
    unsafe { GetWindowThreadProcessId(hwnd, &raw mut pid) };
    if pid == own_pid || pid == 0 {
        return Err(ControlError::System(
            "PrimeCortex does not capture itself".into(),
        ));
    }
    // SAFETY: visibility query on a live handle.
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return Err(ControlError::System("foreground window is hidden".into()));
    }
    let rect = window_rect(hwnd)?;
    let title = window_title(hwnd);
    let (png, width, height) = capture_png(hwnd, rect)?;
    let _guard = ComGuard::init();
    let text = match element_from_handle(hwnd) {
        Some(root) => {
            let deadline = Instant::now() + Duration::from_millis(APPSHOT_TEXT_BUDGET_MS);
            let text = collect_text(root, deadline);
            release(root);
            text
        }
        None => String::new(),
    };
    Ok(Appshot {
        png,
        text,
        title,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bstr_roundtrip_empty_is_safe() {
        assert_eq!(bstr_to_string(std::ptr::null_mut()), "");
        free_bstr(std::ptr::null_mut());
    }

    #[test]
    fn push_line_caps_and_skips_empty() {
        let mut out = String::new();
        push_line(&mut out, "  hello  ");
        assert_eq!(out, "hello");
        push_line(&mut out, "   ");
        assert_eq!(out, "hello");
        push_line(&mut out, "world");
        assert_eq!(out, "hello\nworld");
    }
}
