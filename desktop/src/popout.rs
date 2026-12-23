//! A chat in its own window, over the same backend and login as the main
//! window. Closing it never ends the app.

use crate::{UserEvent, zoom};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tao::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Fullscreen, Window, WindowBuilder, WindowId};
use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment;
use wry::{WebView, WebViewBuilder, WebViewBuilderExtWindows as _};

/// Where a chat's window was, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Place {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    #[serde(default)]
    on_top: bool,
}

struct Popout {
    // The webview must go before its window.
    webview: WebView,
    window: Window,
    chat_id: String,
    zoom: f64,
}

pub struct Popouts {
    proxy: EventLoopProxy<UserEvent>,
    owner_key_js: String,
    windows: HashMap<WindowId, Popout>,
    places: HashMap<String, Place>,
}

/// Messages of a pop-out page about its own window.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Message {
    PopoutOnTop,
    ShellShortcut { action: String },
    Notify(crate::Notice),
}

fn places_path() -> PathBuf {
    crate::sidecar::app_dir().join("popouts.json")
}

/// Chat ids become part of a URL.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Popouts {
    pub fn new(proxy: EventLoopProxy<UserEvent>, owner_key_js: String) -> Self {
        let places = std::fs::read_to_string(places_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            proxy,
            owner_key_js,
            windows: HashMap::new(),
            places,
        }
    }

    /// Open the window for a chat, or bring it to the front.
    /// `environment` is the main window's: both share login and settings.
    pub fn open(
        &mut self,
        target: &EventLoopWindowTarget<UserEvent>,
        environment: ICoreWebView2Environment,
        base: &str,
        chat_id: &str,
        on_top: bool,
    ) -> Result<(), String> {
        if !valid_id(chat_id) {
            return Err("this chat has no id yet".into());
        }
        if let Some(open) = self.windows.values().find(|p| p.chat_id == chat_id) {
            open.window.set_minimized(false);
            open.window.set_focus();
            return Ok(());
        }
        let place = self.places.get(chat_id).copied();
        let window = WindowBuilder::new()
            .with_title("PrimeCortex chat")
            .with_window_icon(crate::load_app_icon())
            .with_inner_size(LogicalSize::new(560.0, 720.0))
            .with_min_inner_size(LogicalSize::new(380.0, 420.0))
            .with_always_on_top(place.map_or(on_top, |p| p.on_top))
            .with_visible(false)
            .build(target)
            .map_err(|e| e.to_string())?;
        crate::menu_key::ignore(&window);
        // Only where a screen still is.
        let on_screen = |p: &Place| {
            window.available_monitors().any(|m| {
                let (at, size) = (m.position(), m.size());
                p.x + 80 >= at.x
                    && p.x + 80 < at.x + size.width as i32
                    && p.y >= at.y
                    && p.y + 40 < at.y + size.height as i32
            })
        };
        if let Some(p) = place.filter(on_screen) {
            window.set_inner_size(PhysicalSize::new(p.w, p.h));
            window.set_outer_position(PhysicalPosition::new(p.x, p.y));
        }
        let id = window.id();
        let (ipc, link) = (self.proxy.clone(), self.proxy.clone());
        let webview = WebViewBuilder::new()
            .with_environment(environment)
            .with_initialization_script("window.__pcDesktop = true; window.__pcPopout = true;")
            .with_initialization_script(self.owner_key_js.as_str())
            .with_ipc_handler(move |req| {
                let _ = ipc.send_event(UserEvent::PopoutIpc(id, req.body().to_owned()));
            })
            .with_new_window_req_handler(move |url, _| {
                let _ = link.send_event(UserEvent::OpenLink(url));
                wry::NewWindowResponse::Deny
            })
            .with_permission_handler(crate::permission)
            .with_url(format!("{}/?popout={chat_id}", base.trim_end_matches('/')))
            .build(&window)
            .map_err(|e| e.to_string())?;
        window.set_visible(true);
        window.set_focus();
        let popout = Popout {
            webview,
            window,
            chat_id: chat_id.to_owned(),
            zoom: 1.0,
        };
        self.report_on_top(&popout);
        self.windows.insert(id, popout);
        Ok(())
    }

    fn report_on_top(&self, p: &Popout) {
        let _ = p.webview.evaluate_script(&format!(
            "window.__pcOnTop = {0}; window.__pcOnTopChanged?.({0});",
            p.window.is_always_on_top()
        ));
    }

    /// A message of the pop-out's page; notices go to the main window.
    pub fn message(&mut self, id: WindowId, raw: &str) -> Option<crate::Notice> {
        let message = serde_json::from_str(raw).ok()?;
        let p = self.windows.get_mut(&id)?;
        match message {
            Message::PopoutOnTop => {
                p.window.set_always_on_top(!p.window.is_always_on_top());
                let p = self.windows.get(&id)?;
                self.report_on_top(p);
            }
            Message::ShellShortcut { action } => match action.as_str() {
                "toggle_fullscreen" => {
                    let full = p.window.fullscreen().is_none();
                    p.window
                        .set_fullscreen(full.then_some(Fullscreen::Borderless(None)));
                }
                "close_window" => self.close(id),
                action => {
                    if let Some(z) = zoom(p.zoom, action) {
                        p.zoom = z;
                        let _ = p.webview.zoom(z);
                    }
                }
            },
            Message::Notify(notice) => return Some(notice),
        }
        None
    }

    pub fn contains(&self, id: WindowId) -> bool {
        self.windows.contains_key(&id)
    }

    /// Close the window and remember where it was.
    pub fn close(&mut self, id: WindowId) {
        let Some(p) = self.windows.remove(&id) else {
            return;
        };
        if p.window.is_minimized() || p.window.fullscreen().is_some() {
            return;
        }
        let Ok(at) = p.window.outer_position() else {
            return;
        };
        let size = p.window.inner_size();
        let place = Place {
            x: at.x,
            y: at.y,
            w: size.width,
            h: size.height,
            on_top: p.window.is_always_on_top(),
        };
        self.places.insert(p.chat_id.clone(), place);
        if let Ok(text) = serde_json::to_string(&self.places) {
            let _ = std::fs::write(places_path(), text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_popout_page_only_talks_about_its_own_window() {
        let parse = |s: &str| serde_json::from_str::<Message>(s).ok();
        assert_eq!(
            parse(r#"{"type":"popout_on_top"}"#),
            Some(Message::PopoutOnTop)
        );
        assert!(parse(r#"{"type":"notify","title":"a","body":"b"}"#).is_some());
        for other in ["browser_bounds", "skydive_state", "browser_navigate"] {
            assert!(parse(&format!(r#"{{"type":"{other}","visible":true}}"#)).is_none());
        }
    }

    #[test]
    fn only_plain_ids_reach_the_address() {
        assert!(valid_id("0b1f-22_x"));
        for bad in ["", "a&b=c", "../x", "a b"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }
}
