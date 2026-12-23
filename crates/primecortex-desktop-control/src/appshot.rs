//! Appshots: a picture of the window in front plus its readable text.
//!
//! `PrintWindow` with full content also gets windows drawn by the GPU.
//! Some still come out empty; the window is in front, so its place on the
//! screen is copied then.

use crate::Result;

/// Longest side of the picture in pixels.
#[cfg(any(windows, test))]
const MAX_SIDE: u32 = 1_600;
#[cfg(windows)]
const MAX_TEXT_CHARS: usize = 24_000;
#[cfg(windows)]
const TEXT_LIMIT: std::time::Duration = std::time::Duration::from_millis(2_500);

#[derive(Debug, Clone)]
pub struct Appshot {
    pub title: String,
    pub jpeg: Vec<u8>,
    /// Text of the window, also outside the visible part. No passwords.
    pub text: String,
}

/// Capture the front window. This app's own windows are refused.
pub fn capture_front_window() -> Result<Appshot> {
    #[cfg(windows)]
    return windows_impl::capture();
    #[cfg(not(windows))]
    Err(crate::ControlError::Unsupported)
}

/// Size after limiting the longest side.
#[cfg(any(windows, test))]
fn fit(width: u32, height: u32) -> (u32, u32) {
    let longest = width.max(height).max(1);
    if longest <= MAX_SIDE {
        return (width.max(1), height.max(1));
    }
    let scale = |v: u32| (u64::from(v) * u64::from(MAX_SIDE) / u64::from(longest)).max(1) as u32;
    (scale(width), scale(height))
}

/// Whether nothing was drawn: every pixel has the same colour.
#[cfg(any(windows, test))]
fn is_blank(bgra: &[u8]) -> bool {
    let mut pixels = bgra.as_chunks::<4>().0.iter().map(|p| &p[..3]);
    let first = pixels.next();
    pixels.all(|p| Some(p) == first)
}

#[cfg(windows)]
mod windows_impl {
    use super::{Appshot, MAX_TEXT_CHARS, TEXT_LIMIT, fit, is_blank};
    use crate::{ControlError, Result};
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, GetWindowTextW, IsIconic, PW_RENDERFULLCONTENT,
    };

    fn failed(what: &str) -> ControlError {
        ControlError::System(format!("{what}: {}", std::io::Error::last_os_error()))
    }

    pub(super) fn capture() -> Result<Appshot> {
        // SAFETY: queries only.
        let window = unsafe { GetForegroundWindow() };
        if window.is_null() || unsafe { IsIconic(window) } != 0 {
            return Err(ControlError::Invalid("no window is in front".into()));
        }
        let app = crate::win_app::focused_app();
        if app.is_some_and(|a| crate::app::is_own(&a.id, &crate::win_app::own_exe())) {
            return Err(ControlError::Invalid(
                "PrimeCortex itself is in front; switch to the other window first".into(),
            ));
        }
        let mut title = [0u16; 300];
        // SAFETY: the buffer is described by its length.
        let len = unsafe { GetWindowTextW(window, title.as_mut_ptr(), title.len() as i32) };
        let title = String::from_utf16_lossy(&title[..len.max(0) as usize]);
        let jpeg = picture(window)?;
        let text = crate::win_uia::window_text(window as isize, MAX_TEXT_CHARS, TEXT_LIMIT);
        Ok(Appshot { title, jpeg, text })
    }

    fn picture(window: HWND) -> Result<Vec<u8>> {
        let mut r = RECT::default();
        // SAFETY: `r` outlives the call.
        if unsafe { GetWindowRect(window, &raw mut r) } == 0 {
            return Err(failed("window size"));
        }
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 {
            return Err(ControlError::Invalid("the window has no size".into()));
        }
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        // SAFETY: every handle is released below; the buffer has exactly
        // the size `info` describes.
        let read = unsafe {
            let screen = GetDC(std::ptr::null_mut());
            let memory = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, w, h);
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = || {
                let to = bgra.as_mut_ptr().cast();
                GetDIBits(
                    memory,
                    bitmap,
                    0,
                    h as u32,
                    to,
                    &raw mut info,
                    DIB_RGB_COLORS,
                ) == h
            };
            let old = SelectObject(memory, bitmap);
            let printed = PrintWindow(window, memory, PW_RENDERFULLCONTENT) != 0;
            SelectObject(memory, old);
            let mut ok = printed && pixels();
            if !ok || is_blank(&bgra) {
                let old = SelectObject(memory, bitmap);
                let copied = BitBlt(memory, 0, 0, w, h, screen, r.left, r.top, SRCCOPY) != 0;
                SelectObject(memory, old);
                let mut again = || {
                    let to = bgra.as_mut_ptr().cast();
                    GetDIBits(
                        memory,
                        bitmap,
                        0,
                        h as u32,
                        to,
                        &raw mut info,
                        DIB_RGB_COLORS,
                    ) == h
                };
                ok = copied && again();
            }
            DeleteObject(bitmap);
            DeleteDC(memory);
            ReleaseDC(std::ptr::null_mut(), screen);
            ok
        };
        if !read {
            return Err(failed("window picture"));
        }
        let rgb: Vec<u8> = bgra
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[2], p[1], p[0]])
            .collect();
        let image = image::RgbImage::from_raw(w as u32, h as u32, rgb)
            .ok_or_else(|| ControlError::System("picture size".into()))?;
        let (tw, th) = fit(w as u32, h as u32);
        let image = if (tw, th) == image.dimensions() {
            image
        } else {
            image::imageops::resize(&image, tw, th, image::imageops::FilterType::Triangle)
        };
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
            .encode_image(&image)
            .map_err(|e| ControlError::System(e.to_string()))?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_windows_shrink_and_keep_their_shape() {
        assert_eq!(fit(800, 600), (800, 600));
        assert_eq!(fit(3200, 1600), (1600, 800));
        assert_eq!(fit(100, 6400), (25, 1600));
    }

    #[test]
    fn an_empty_picture_is_noticed() {
        assert!(is_blank(&[0; 16]));
        assert!(is_blank(&[9, 9, 9, 0, 9, 9, 9, 255]));
        assert!(!is_blank(&[0, 0, 0, 0, 1, 0, 0, 0]));
    }
}
