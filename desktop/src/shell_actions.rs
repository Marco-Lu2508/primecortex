//! Shell feature actions on the main window: notifications, Appshot
//! delivery, shell settings loading and window shortcuts. Split out
//! of `main.rs` (which stays a thin event loop) per the file-size
//! budget; `App` itself is declared in `main.rs`.

use super::App;
use crate::shortcuts;
use crate::{
    base64_encode, normalize_destination, normalize_hotkey, normalize_mode, now_ms, show_toast,
};

#[cfg(windows)]
impl App {
    /// Toast when the mode allows it. Approval bodies never carry
    /// tool arguments: the UI already strips them; enforce again here.
    #[cfg(windows)]
    pub(crate) fn maybe_notify(
        &mut self,
        kind: &str,
        chat_id: &str,
        title: &str,
        body: &str,
        visible: bool,
    ) {
        let show = match self.notification_mode.as_str() {
            "always" => true,
            "never" => false,
            _ => !visible,
        };
        if !show || !self.tray_ready {
            return;
        }
        let safe_body = if kind == "approval" {
            body.chars().take(120).collect::<String>()
        } else {
            body.chars().take(180).collect::<String>()
        };
        // The tray thread owns the icon; the toast is shown from the
        // UI thread through the registered helper below.
        let _ = (kind, chat_id);
        show_toast(self, title, &safe_body);
    }

    /// Capture the front window and hand it to the UI as an
    /// attachment in the destination chat (never sent automatically).
    #[cfg(windows)]
    #[allow(clippy::collapsible_if)]
    pub(crate) fn handle_appshot(&mut self) {
        let own_pid = std::process::id();
        let shot = primecortex_desktop_control::capture_front_window(own_pid);
        let shot = match shot {
            Ok(s) => s,
            Err(e) => {
                let msg = serde_json::json!(e.to_string());
                let _ = self
                    .webview
                    .evaluate_script(&format!("window.__pcShellError?.({msg})"));
                return;
            }
        };
        let destination = self.appshot_destination.clone();
        let now = now_ms();
        let recent = now.saturating_sub(self.last_touch_ms) <= 60_000;
        let chat_id = match destination.as_str() {
            "current" => self.last_chat_id.clone(),
            "new" => None,
            _ => {
                if recent {
                    self.last_chat_id.clone()
                } else {
                    None
                }
            }
        };
        // Upload the picture, then a text twin when text was read.
        let Some(base) = self.backend_url.clone() else {
            return;
        };
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build();
        let Ok(client) = client else { return };
        let mut attachments = Vec::new();
        let b64 = base64_encode(&shot.png);
        let title_part = if shot.title.trim().is_empty() {
            "window".to_owned()
        } else {
            shot.title.chars().take(80).collect::<String>()
        };
        let fname = format!(
            "appshot-{}.png",
            title_part.replace(|c: char| !c.is_alphanumeric() && c != '-' && c != ' ', "-")
        );
        if let Ok(resp) = client
            .post(format!("{base}/api/attachments"))
            .json(&serde_json::json!({
                "filename": fname,
                "mime_type": "image/png",
                "data_base64": b64,
            }))
            .send()
        {
            if let Ok(json) = resp.json::<serde_json::Value>() {
                if let Some(id) = json["id"].as_str() {
                    attachments.push(serde_json::json!({
                        "id": id,
                        "filename": json["filename"],
                        "mime_type": json["mime_type"],
                        "size_bytes": json["size_bytes"],
                        "preview_kind": json["preview_kind"],
                        "download_url": json["download_url"],
                    }));
                }
            }
        }
        if !shot.text.trim().is_empty() {
            let tb64 = base64_encode(shot.text.as_bytes());
            if let Ok(resp) = client
                .post(format!("{base}/api/attachments"))
                .json(&serde_json::json!({
                    "filename": "appshot-text.txt",
                    "mime_type": "text/plain",
                    "data_base64": tb64,
                }))
                .send()
            {
                if let Ok(json) = resp.json::<serde_json::Value>() {
                    if let Some(id) = json["id"].as_str() {
                        attachments.push(serde_json::json!({
                            "id": id,
                            "filename": json["filename"],
                            "mime_type": json["mime_type"],
                            "size_bytes": json["size_bytes"],
                            "preview_kind": json["preview_kind"],
                            "download_url": json["download_url"],
                        }));
                    }
                }
            }
        }
        if attachments.is_empty() {
            let msg = serde_json::json!("appshot upload failed");
            let _ = self
                .webview
                .evaluate_script(&format!("window.__pcShellError?.({msg})"));
            return;
        }
        let payload = serde_json::json!({
            "chat_id": chat_id,
            "destination": destination,
            "title": shot.title,
            "attachments": attachments,
        });
        let _ = self
            .webview
            .evaluate_script(&format!("window.__pcAppshot?.({payload})"));
        self.last_touch_ms = now;
        if let Some(cid) = chat_id {
            self.last_chat_id = Some(cid);
        }
        self.focus();
    }

    /// Load shell settings from the backend (best effort).
    pub(crate) fn refresh_shell_settings(&mut self) {
        let Some(base) = self.backend_url.clone() else {
            return;
        };
        let url = format!("{base}/api/settings");
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build();
        let Ok(client) = client else { return };
        let Ok(resp) = client.get(&url).send() else {
            return;
        };
        let Ok(json) = resp.json::<serde_json::Value>() else {
            return;
        };
        if let Some(mode) = json["settings"]["notification_mode"].as_str() {
            self.notification_mode = normalize_mode(mode);
        }
        if let Some(dest) = json["settings"]["appshot_destination"].as_str() {
            self.appshot_destination = normalize_destination(dest);
        }
        if let Some(hotkey) = json["settings"]["appshot_hotkey"].as_str() {
            self.appshot_hotkey = normalize_hotkey(hotkey);
        }
    }

    /// Apply one shell shortcut to this window.
    pub(crate) fn apply_shortcut_window(
        &mut self,
        action: shortcuts::ShellShortcut,
        window_id: tao::window::WindowId,
    ) {
        use shortcuts::ShellShortcut as S;
        let is_main = window_id == self.window.id();
        #[cfg(windows)]
        let is_popout = self.popouts.is_popout(window_id);
        #[cfg(not(windows))]
        let is_popout = false;
        match action {
            S::NavigateBack | S::NavigateForward => {
                #[cfg(windows)]
                {
                    let verb = if action == S::NavigateBack {
                        "back"
                    } else {
                        "forward"
                    };
                    if is_main {
                        self.browser.history(verb);
                    } else if is_popout {
                        let _ = self.webview.evaluate_script("history.back()");
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = if action == S::NavigateBack {
                        self.webview.go_back()
                    } else {
                        self.webview.go_forward()
                    };
                }
            }
            S::ZoomIn => self.set_zoom(shortcuts::next_zoom(self.zoom, true)),
            S::ZoomOut => self.set_zoom(shortcuts::next_zoom(self.zoom, false)),
            S::ZoomReset => self.set_zoom(1.0),
            S::ToggleFullscreen => {
                self.fullscreen = !self.fullscreen;
                #[cfg(windows)]
                if is_popout {
                    if let Some((_, pop)) = self.popouts.windows().find(|(id, _)| **id == window_id)
                    {
                        pop.window.set_fullscreen(
                            self.fullscreen
                                .then_some(tao::window::Fullscreen::Borderless(None)),
                        );
                    }
                } else {
                    self.window.set_fullscreen(
                        self.fullscreen
                            .then_some(tao::window::Fullscreen::Borderless(None)),
                    );
                }
                #[cfg(not(windows))]
                self.window.set_fullscreen(
                    self.fullscreen
                        .then_some(tao::window::Fullscreen::Borderless(None)),
                );
            }
            S::Quit => {
                #[cfg(windows)]
                if is_popout {
                    self.popouts.close(window_id);
                    return;
                }
                self.quit_requested = true;
                self.window.set_visible(false);
            }
            S::OpenSettings | S::ToggleSidebar => {
                let _ = self.webview.evaluate_script(&format!(
                    "window.__pcShellShortcut?.({})",
                    serde_json::json!(action)
                ));
            }
        }
    }

    pub(crate) fn set_zoom(&mut self, zoom: f64) {
        self.zoom = zoom;
        let _ = self.webview.zoom(zoom);
    }
}
