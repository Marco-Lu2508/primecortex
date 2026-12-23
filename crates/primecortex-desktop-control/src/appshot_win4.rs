//! Picture capture of the Appshot Windows backend; see `appshot_win.rs`.

use super::appshot_win::*;

/// Capture `hwnd` with PrintWindow into a PNG, scaled to
/// [`MAX_APPSHOT_SIDE`].
pub(crate) fn capture_png(hwnd: HWND, rect: RECT) -> Result<(Vec<u8>, u32, u32)> {
    let full_w = (rect.right - rect.left).max(1) as u32;
    let full_h = (rect.bottom - rect.top).max(1) as u32;
    let scale = f64::from(MAX_APPSHOT_SIDE) / f64::from(full_w.max(full_h));
    let (w, h) = if scale < 1.0 {
        (
            ((f64::from(full_w) * scale) as u32).max(1),
            ((f64::from(full_h) * scale) as u32).max(1),
        )
    } else {
        (full_w, full_h)
    };
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    // SAFETY: every handle is released on all paths; the pixel buffer
    // has exactly the size described by `info`.
    let error = unsafe {
        let source = GetDC(std::ptr::null_mut());
        if source.is_null() {
            return Err(last_error("no screen access"));
        }
        let memory = CreateCompatibleDC(source);
        let bitmap = CreateCompatibleBitmap(source, w as i32, h as i32);
        let previous = SelectObject(memory, bitmap);
        let ok = PrintWindow(hwnd, memory, PW_RENDERFULLCONTENT | PW_CLIENTONLY) != 0;
        let mut err = (!ok).then(|| last_error("window picture"));
        SelectObject(memory, previous);
        if err.is_none() {
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let lines = GetDIBits(
                memory,
                bitmap,
                0,
                h,
                bgra.as_mut_ptr().cast(),
                &mut info,
                DIB_RGB_COLORS,
            );
            if lines != h as i32 {
                err = Some(last_error("window pixels"));
            }
        }
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), source);
        err
    };
    if let Some(e) = error {
        return Err(e);
    }
    let mut rgb = Vec::with_capacity((w * h * 3) as usize);
    for px in bgra.as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut out = Vec::new();
    use image::ImageEncoder as _;
    image::codecs::png::PngEncoder::new(&mut out)
        .write_image(&rgb, w, h, image::ExtendedColorType::Rgb8)
        .map_err(|e| ControlError::System(format!("png: {e}")))?;
    Ok((out, w, h))
}

pub(crate) struct ComGuard(bool);

impl ComGuard {
    pub(crate) fn init() -> Self {
        // SAFETY: this thread alone; the result decides ownership.
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
        Self(hr == S_OK || hr == S_FALSE)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balanced with the successful init above.
            unsafe { CoUninitialize() };
        }
    }
}

pub(crate) fn bstr_to_string(bstr: *mut u16) -> String {
    if bstr.is_null() {
        return String::new();
    }
    // SAFETY: a BSTR is length-prefixed; `SysStringLen` reads it.
    let len = unsafe { windows_sys::Win32::Foundation::SysStringLen(bstr) } as usize;
    // SAFETY: `len` UTF-16 units follow the pointer.
    let slice = unsafe { std::slice::from_raw_parts(bstr, len) };
    String::from_utf16_lossy(slice)
}

pub(crate) fn free_bstr(bstr: *mut u16) {
    if !bstr.is_null() {
        // SAFETY: `bstr` came from a UIAutomation BSTR out-parameter.
        unsafe { windows_sys::Win32::Foundation::SysFreeString(bstr) };
    }
}

/// Read a string UIA property by id; `None` on any failure.
pub(crate) fn prop_string(element: *mut c_void, id: i32) -> Option<String> {
    let get_value: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *mut windows_sys::Win32::System::Variant::VARIANT,
    ) -> i32 = unsafe { std::mem::transmute(*(element as *const *const usize).offset(9)) };
    let mut var: windows_sys::Win32::System::Variant::VARIANT = unsafe { std::mem::zeroed() };
    // SAFETY: vtable slot 9 is GetCurrentPropertyValue on
    // IUIAutomationElement; `var` outlives the call.
    let hr = unsafe { get_value(element, id, &raw mut var) };
    if hr as u32 >= 0x8000_0000 {
        return None;
    }
    // SAFETY: `var` holds a VARIANT owned by the caller until cleared.
    let text = unsafe {
        let vt = var.Anonymous.Anonymous.vt;
        if vt == windows_sys::Win32::System::Variant::VT_BSTR {
            let s = bstr_to_string(var.Anonymous.Anonymous.Anonymous.bstrVal as *mut u16);
            Some(s)
        } else {
            None
        }
    };
    // SAFETY: releases the BSTR (if any) owned by `var`.
    unsafe { VariantClear(&raw mut var) };
    text
}

pub(crate) fn prop_bool(element: *mut c_void, id: i32) -> Option<bool> {
    let get_value: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *mut windows_sys::Win32::System::Variant::VARIANT,
    ) -> i32 = unsafe { std::mem::transmute(*(element as *const *const usize).offset(9)) };
    let mut var: windows_sys::Win32::System::Variant::VARIANT = unsafe { std::mem::zeroed() };
    // SAFETY: see `prop_string`.
    let hr = unsafe { get_value(element, id, &raw mut var) };
    if hr as u32 >= 0x8000_0000 {
        return None;
    }
    // SAFETY: `var` holds a VARIANT owned by the caller until cleared.
    let value = unsafe {
        let vt = var.Anonymous.Anonymous.vt;
        if vt == windows_sys::Win32::System::Variant::VT_BOOL {
            let b = var.Anonymous.Anonymous.Anonymous.boolVal;
            Some(b != 0)
        } else {
            None
        }
    };
    // SAFETY: releases the contents (if any) owned by `var`.
    unsafe { VariantClear(&raw mut var) };
    value
}

pub(crate) fn prop_int(element: *mut c_void, id: i32) -> Option<i32> {
    let get_value: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *mut windows_sys::Win32::System::Variant::VARIANT,
    ) -> i32 = unsafe { std::mem::transmute(*(element as *const *const usize).offset(9)) };
    let mut var: windows_sys::Win32::System::Variant::VARIANT = unsafe { std::mem::zeroed() };
    // SAFETY: see `prop_string`.
    let hr = unsafe { get_value(element, id, &raw mut var) };
    if hr as u32 >= 0x8000_0000 {
        return None;
    }
    // SAFETY: `var` holds a VARIANT owned by the caller until cleared.
    let value = unsafe {
        let vt = var.Anonymous.Anonymous.vt;
        if vt == windows_sys::Win32::System::Variant::VT_I4 {
            Some(var.Anonymous.Anonymous.Anonymous.lVal)
        } else {
            None
        }
    };
    // SAFETY: releases the contents (if any) owned by `var`.
    unsafe { VariantClear(&raw mut var) };
    value
}
