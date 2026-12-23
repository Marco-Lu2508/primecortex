//! Where files from the user's tabs go: a folder from the settings, or a
//! save dialog for every file. Without either, WebView2 saves to the
//! system's download folder. Its own download list is shown in all cases.

use crate::UserEvent;
use crate::browser::TabEvent;
use std::path::{Path, PathBuf};
use tao::event_loop::EventLoopProxy;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FileSaveDialog, IFileSaveDialog, IShellItem, SHCreateItemFromParsingName, SIGDN_FILESYSPATH,
};
use windows::core::HSTRING;

/// Ask for the place on another thread: a dialog on the UI thread would
/// stop the backend's requests until it is closed.
pub fn ask_for_place(
    owner: isize,
    suggested: PathBuf,
    proxy: EventLoopProxy<UserEvent>,
    tab: u64,
    download: u64,
) {
    std::thread::spawn(move || {
        // SAFETY: COM is set up for this thread alone and torn down after
        // the dialog is gone.
        let place = unsafe {
            if CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_err() {
                None
            } else {
                let place = save_dialog(HWND(owner as *mut _), &suggested).ok();
                CoUninitialize();
                place
            }
        };
        let _ = proxy.send_event(UserEvent::Tab(tab, TabEvent::SaveTo(download, place)));
    });
}

/// # Safety
/// COM has to be initialized on the calling thread.
unsafe fn save_dialog(owner: HWND, suggested: &Path) -> windows::core::Result<PathBuf> {
    // SAFETY: plain COM calls; the returned string is copied and freed.
    unsafe {
        let dialog: IFileSaveDialog =
            CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
        if let Some(name) = suggested.file_name() {
            dialog.SetFileName(&HSTRING::from(name))?;
        }
        if let Some(ext) = suggested.extension() {
            dialog.SetDefaultExtension(&HSTRING::from(ext))?;
        }
        if let Some(dir) = suggested.parent()
            && let Ok(item) =
                SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dir), None)
        {
            let _ = dialog.SetFolder(&item);
        }
        dialog.Show(Some(owner))?;
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0 as *const _));
        Ok(PathBuf::from(text?))
    }
}

/// First free path for `name` in `dir`.
pub fn free_path(dir: &Path, name: &str) -> PathBuf {
    let first = dir.join(name);
    if !first.exists() {
        return first;
    }
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (1..10_000)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_existing_file_is_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("pc-dl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_path(&dir, "a.txt"), dir.join("a.txt"));
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        std::fs::write(dir.join("a (1).txt"), "x").unwrap();
        assert_eq!(free_path(&dir, "a.txt"), dir.join("a (2).txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
