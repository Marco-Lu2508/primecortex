//! Pop-out chat windows: one chat in its own window without the
//! sidebar, over the same backend and owner key as the main window.
//! Size and position are remembered; closing never ends the app.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Window, WindowBuilder, WindowId};
use wry::{WebContext, WebView, WebViewBuilder};

use crate::UserEvent;

/// Remembered geometry of one pop-out chat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PopoutGeometry {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub always_on_top: bool,
}

impl Default for PopoutGeometry {
    fn default() -> Self {
        Self {
            x: 80,
            y: 80,
            w: 760,
            h: 720,
            always_on_top: true,
        }
    }
}

/// Path of the persisted pop-out geometry map.
pub fn geometry_path() -> PathBuf {
    crate::sidecar::app_dir().join("popouts.json")
}

/// Load the geometry map (empty on any failure).
pub fn load_geometries() -> HashMap<String, PopoutGeometry> {
    std::fs::read_to_string(geometry_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Persist the geometry map.
pub fn save_geometries(map: &HashMap<String, PopoutGeometry>) {
    if let Ok(text) = serde_json::to_string(map) {
        let _ = std::fs::write(geometry_path(), text);
    }
}

/// One pop-out chat window.
pub struct Popout {
    // The webview must go before its window and context.
    #[allow(dead_code)]
    webview: WebView,
    pub(crate) window: Window,
    _context: WebContext,
    pub chat_id: String,
}

pub struct Popouts {
    proxy: EventLoopProxy<UserEvent>,
    ipc_proxy: EventLoopProxy<UserEvent>,
    #[allow(dead_code)]
    link_proxy: EventLoopProxy<UserEvent>,
    owner_key: String,
    remote: bool,
    base_url: Option<String>,
    windows: HashMap<WindowId, Popout>,
    geometries: HashMap<String, PopoutGeometry>,
}

impl Popouts {
    /// Create the registry. `owner_key` is injected exactly like the
    /// main window unless `remote` (a remote server has its own login).
    pub fn new(
        proxy: EventLoopProxy<UserEvent>,
        ipc_proxy: EventLoopProxy<UserEvent>,
        #[allow(dead_code)] link_proxy: EventLoopProxy<UserEvent>,
        owner_key: String,
        remote: bool,
    ) -> Self {
        Self {
            proxy,
            ipc_proxy,
            link_proxy,
            owner_key,
            remote,
            base_url: None,
            windows: HashMap::new(),
            geometries: load_geometries(),
        }
    }

    /// Remember the backend origin once known.
    pub fn set_base_url(&mut self, url: &str) {
        self.base_url = Some(url.trim_end_matches('/').to_owned());
    }

    /// Open (or focus) the pop-out for `chat_id`.
    pub fn open(
        &mut self,
        target: &EventLoopWindowTarget<UserEvent>,
        chat_id: &str,
        platform_bar: bool,
    ) -> Result<(), String> {
        if let Some(existing) = self.windows.values().find(|p| p.chat_id == chat_id) {
            existing.window.set_minimized(false);
            existing.window.set_focus();
            return Ok(());
        }
        let Some(base) = self.base_url.clone() else {
            return Err("backend not ready yet".into());
        };
        let geo = self.geometries.get(chat_id).cloned().unwrap_or_default();
        let title = "PrimeCortex — chat".to_string();
        let window = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(
                f64::from(geo.w.max(420)),
                f64::from(geo.h.max(480)),
            ))
            .with_min_inner_size(LogicalSize::new(420.0, 480.0))
            .with_position(LogicalPosition::new(f64::from(geo.x), f64::from(geo.y)))
            .with_always_on_top(geo.always_on_top)
            .build(target)
            .map_err(|e| e.to_string())?;
        let id = window.id();
        let mut context = WebContext::new(Some(
            crate::sidecar::app_dir().join("ui-popout").join(chat_id),
        ));
        let ipc_proxy = self.ipc_proxy.clone();
        let pop_proxy = self.proxy.clone();
        let _ = platform_bar;
        let builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_initialization_script(crate::DESKTOP_FLAG_JS)
            .with_initialization_script(
                "
                window.__pcPopout = true;
                try {
                  const q = new URLSearchParams(location.search);
                  const id = q.get('popout');
                  if (id) {
                    const go = () => {
                      if (window.__pcOpenChat) window.__pcOpenChat(id);
                      else setTimeout(go, 50);
                    };
                    go();
                  }
                } catch (e) {}
                ",
            );
        let builder = if self.remote {
            builder
        } else {
            builder.with_initialization_script(crate::owner_key_js(&self.owner_key))
        };
        let webview = builder
            .with_ipc_handler(move |req| {
                let _ = ipc_proxy.send_event(UserEvent::Ipc(req.body().to_owned()));
            })
            .with_new_window_req_handler(move |url, _| {
                let _ = pop_proxy.send_event(UserEvent::OpenLink(url));
                wry::NewWindowResponse::Deny
            })
            .with_permission_handler(|kind| match kind {
                wry::PermissionKind::Microphone => wry::PermissionResponse::Allow,
                _ => wry::PermissionResponse::Default,
            })
            .build(&window)
            .map_err(|e| e.to_string())?;
        let url = format!("{base}/?popout={chat_id}");
        webview.load_url(&url).map_err(|e| e.to_string())?;
        self.windows.insert(
            id,
            Popout {
                webview,
                window,
                _context: context,
                chat_id: chat_id.to_owned(),
            },
        );
        Ok(())
    }

    /// Whether `id` belongs to a pop-out window.
    pub fn is_popout(&self, id: WindowId) -> bool {
        self.windows.contains_key(&id)
    }

    /// Close the pop-out for `id`, remembering its geometry.
    /// Returns `true` when a pop-out was closed.
    pub fn close(&mut self, id: WindowId) -> bool {
        let Some(pop) = self.windows.remove(&id) else {
            return false;
        };
        let geo = geometry_of(&pop.window);
        self.geometries.insert(pop.chat_id.clone(), geo);
        save_geometries(&self.geometries);
        true
    }

    /// Toggle always-on-top of the pop-out for `id`.
    pub fn toggle_on_top(&mut self, id: WindowId) -> bool {
        let Some(pop) = self.windows.get(&id) else {
            return false;
        };
        let now = !pop.window.is_always_on_top();
        pop.window.set_always_on_top(now);
        let chat = pop.chat_id.clone();
        let mut geo = geometry_of(&pop.window);
        geo.always_on_top = now;
        self.geometries.insert(chat, geo);
        save_geometries(&self.geometries);
        now
    }

    /// Current always-on-top state of the pop-out for `id`.
    #[allow(dead_code)]
    pub fn on_top(&self, id: WindowId) -> Option<bool> {
        self.windows.get(&id).map(|p| p.window.is_always_on_top())
    }

    /// Chat id shown in the window `id`, if it is a pop-out.
    #[allow(dead_code)]
    pub fn chat_of(&self, id: WindowId) -> Option<String> {
        self.windows.get(&id).map(|p| p.chat_id.clone())
    }

    /// All pop-out windows.
    pub fn windows(&self) -> impl Iterator<Item = (&WindowId, &Popout)> {
        self.windows.iter()
    }
}

fn geometry_of(window: &Window) -> PopoutGeometry {
    let scale = window.scale_factor();
    let pos = window
        .outer_position()
        .unwrap_or(PhysicalPosition::new(0, 0));
    let size = window.inner_size();
    PopoutGeometry {
        x: (f64::from(pos.x) / scale).round() as i32,
        y: (f64::from(pos.y) / scale).round() as i32,
        w: ((f64::from(size.width) / scale).round() as u32).max(420),
        h: ((f64::from(size.height) / scale).round() as u32).max(480),
        always_on_top: window.is_always_on_top(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_geometry_is_usable() {
        let g = PopoutGeometry::default();
        assert!(g.w >= 420 && g.h >= 480 && g.always_on_top);
    }
}
