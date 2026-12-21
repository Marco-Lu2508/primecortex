//! Native zero-latency embedded browser child window (`wry`: WebView2 on Windows,
//! WebKitGTK on Linux) docked directly inside the right-hand pane of the native
//! `eframe`/`egui` window — zero JPEG compression, full DOM/selection/video speed.
//!
//! Enabled via `--features native-webview` (used in CI & Release builds).
//! When disabled or when driving a remote/agent browser session, the app falls
//! back cleanly to the 60-FPS CDP WebSocket GPU texture (`browser_ws.rs`).

#[cfg(feature = "native-webview")]
mod imp {
    use wry::{
        Rect, WebView, WebViewBuilder,
        dpi::{LogicalPosition, LogicalSize},
    };

    pub struct EmbeddedBrowser {
        webview: WebView,
        last_rect: (i32, i32, u32, u32),
        visible: bool,
        current_url: String,
    }

    impl EmbeddedBrowser {
        pub fn create(
            parent: &impl wry::raw_window_handle::HasWindowHandle,
            initial_url: &str,
            rect: egui::Rect,
        ) -> Result<Self, String> {
            let bounds = to_wry_rect(rect);
            let webview = WebViewBuilder::new()
                .with_url(initial_url)
                .with_bounds(bounds)
                .with_visible(true)
                .build_as_child(parent)
                .map_err(|e| format!("Failed to create native WebView: {e}"))?;
            Ok(Self {
                webview,
                last_rect: rect_tuple(rect),
                visible: true,
                current_url: initial_url.to_owned(),
            })
        }

        pub fn sync_bounds(&mut self, rect: egui::Rect, visible: bool) {
            if self.visible != visible {
                let _ = self.webview.set_visible(visible);
                self.visible = visible;
            }
            if visible {
                let t = rect_tuple(rect);
                if t != self.last_rect {
                    let _ = self.webview.set_bounds(to_wry_rect(rect));
                    self.last_rect = t;
                }
            }
        }

        pub fn navigate(&mut self, url: &str) {
            let _ = self.webview.load_url(url);
            self.current_url = url.to_owned();
        }

        #[allow(dead_code)]
        pub fn eval(&self, js: &str) {
            let _ = self.webview.evaluate_script(js);
        }

        #[allow(dead_code)]
        pub fn current_url(&self) -> &str {
            &self.current_url
        }
    }

    fn rect_tuple(r: egui::Rect) -> (i32, i32, u32, u32) {
        (
            r.left().max(0.0) as i32,
            r.top().max(0.0) as i32,
            r.width().max(1.0) as u32,
            r.height().max(1.0) as u32,
        )
    }

    fn to_wry_rect(r: egui::Rect) -> Rect {
        Rect {
            position: LogicalPosition::new(r.left().max(0.0) as f64, r.top().max(0.0) as f64)
                .into(),
            size: LogicalSize::new(r.width().max(1.0) as f64, r.height().max(1.0) as f64).into(),
        }
    }
}

#[cfg(not(feature = "native-webview"))]
#[allow(dead_code)]
mod imp {
    pub struct EmbeddedBrowser;
}

#[cfg(feature = "native-webview")]
pub use imp::EmbeddedBrowser;

pub const fn native_webview_compiled() -> bool {
    cfg!(feature = "native-webview")
}
