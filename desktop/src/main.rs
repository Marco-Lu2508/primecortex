#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Unified PrimeCortex Desktop App (`tao` + `wry`).
//!
//! Same architecture as ChatGPT Desktop / Claude Desktop / Hermes Desktop:
//! - One native OS window (no browser tabs, no outer address bar, own icon)
//!   rendering the **exact same full PrimeCortex UI** as Docker/Browser.
//! - A **real native child WebView (`wry::WebViewBuilder::build_as_child`)**
//!   docked over the right-hand Browser panel (`#split-browser-stage`) with
//!   0ms `ResizeObserver` bounds sync — crisp GPU text, native scrolling,
//!   instant CSS reflow while dragging (no blurry JPEG stream for browsing).
//! - Falls back seamlessly to the high-DPI CDP stream whenever the agent
//!   is actively controlling the shared browser.

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "C" {}

mod sidecar;
mod updater;

use serde::Deserialize;
use sidecar::{
    DEFAULT_HOST, DEFAULT_PORT, SidecarHandle, is_healthy, is_local_default_url, load_config,
};
use std::time::Duration;
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::{Rect, WebView, WebViewBuilder};

#[derive(Debug)]
enum UserEvent {
    BackendReady(String),
    BackendFailed(String),
    Ipc(String),
    UpdateAvailable(updater::UpdateInfo),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum IpcMsg {
    #[serde(rename = "native_browser_bounds")]
    Bounds {
        visible: bool,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
    #[serde(rename = "native_browser_nav")]
    Nav { url: String },
    #[serde(rename = "native_browser_action")]
    Action { action: String },
    #[serde(rename = "native_browser_close")]
    Close,
}

const SPLASH_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  html, body {
    margin: 0; height: 100%;
    background: #0c0d10; color: #f3f4f6;
    font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    display: flex; align-items: center; justify-content: center;
  }
  .box { text-align: center; }
  .logo {
    width: 52px; height: 52px; margin: 0 auto 14px; border-radius: 14px;
    background: linear-gradient(145deg, #d98a5f, #9e5633);
    display: flex; align-items: center; justify-content: center;
    font-weight: 700; font-size: 24px; color: #120d0b;
  }
  .spin {
    width: 22px; height: 22px; margin: 14px auto 0;
    border: 2.5px solid #252934; border-top-color: #d98a5f;
    border-radius: 50%; animation: s 0.75s linear infinite;
  }
  @keyframes s { to { transform: rotate(360deg); } }
  p { color: #969eb0; font-size: 13px; margin: 6px 0 0; }
</style>
</head>
<body>
  <div class="box">
    <div class="logo">P</div>
    <strong>PrimeCortex</strong>
    <p>Starting workspace…</p>
    <div class="spin"></div>
  </div>
</body>
</html>"#;

/// Injected into the main PrimeCortex WebView so the right-hand Browser panel
/// is backed by a REAL native GPU child WebView (`build_as_child`) with instant
/// 0ms `ResizeObserver` geometry sync whenever the user drags or resizes.
const NATIVE_BROWSER_BRIDGE_JS: &str = r##"
(() => {
  if (window.__pcNativeDesktopBridge) return;
  window.__pcNativeDesktopBridge = true;
  window.__pcNativeDesktop = true;
  const send = (obj) => {
    try {
      if (window.ipc && typeof window.ipc.postMessage === "function") {
        window.ipc.postMessage(JSON.stringify(obj));
      }
    } catch (_) {}
  };
  let nativeOpen = false;
  let lastKey = "";
  let rafQueued = false;
  const isAgentActive = () => {
    const b = document.getElementById("split-agent-banner");
    return !!(b && b.classList.contains("working") && b.classList.contains("visible"));
  };
  const hasVisibleOverlay = () => {
    const sels = [
      ".modal.open",
      ".modal-backdrop.open",
      ".plugin-modal.open",
      ".cmd-overlay.open",
      "#model-picker.open",
      ".popover.open",
      "[role='dialog'].open"
    ];
    for (const sel of sels) {
      const el = document.querySelector(sel);
      if (el && el.offsetParent !== null) return true;
    }
    return false;
  };
  const syncBounds = () => {
    rafQueued = false;
    const shell = document.querySelector(".shell");
    const panel = document.getElementById("split-panel-browser");
    const stage = document.getElementById("split-browser-stage");
    const visible = !!(
      nativeOpen &&
      !isAgentActive() &&
      !hasVisibleOverlay() &&
      shell && shell.classList.contains("inspector-open") &&
      panel && panel.classList.contains("active") &&
      stage
    );
    if (!visible) {
      const k = "hidden";
      if (k !== lastKey) { lastKey = k; send({ type: "native_browser_bounds", visible: false, x: 0, y: 0, w: 0, h: 0 }); }
      return;
    }
    const r = stage.getBoundingClientRect();
    const x = Math.round(r.left), y = Math.round(r.top);
    const w = Math.round(r.width), h = Math.round(r.height);
    if (w < 40 || h < 40) return;
    const k = `${x},${y},${w},${h}`;
    if (k !== lastKey) {
      lastKey = k;
      send({ type: "native_browser_bounds", visible: true, x, y, w, h });
    }
  };
  const scheduleSync = () => {
    if (!rafQueued) { rafQueued = true; requestAnimationFrame(syncBounds); }
  };
  const normalizeUrl = (raw) => {
    const u = String(raw || "").trim();
    if (!u) return "https://www.google.com";
    if (/^https?:\/\//i.test(u)) return u;
    if (/\s/.test(u) || !u.includes(".")) return "https://www.google.com/search?q=" + encodeURIComponent(u);
    return "https://" + u;
  };
  const openNative = (rawUrl) => {
    nativeOpen = true;
    const url = normalizeUrl(rawUrl || document.getElementById("split-b-url")?.value);
    const inp = document.getElementById("split-b-url");
    if (inp) inp.value = url;
    for (const id of ["split-b-back", "split-b-fwd", "split-b-reload"]) {
      const el = document.getElementById(id);
      if (el) el.disabled = false;
    }
    const closeBtn = document.getElementById("split-b-close");
    if (closeBtn) closeBtn.style.display = "inline-flex";
    const empty = document.getElementById("split-browser-empty");
    if (empty) empty.style.display = "none";
    send({ type: "native_browser_nav", url });
    lastKey = "";
    syncBounds();
  };
  const hook = () => {
    const stage = document.getElementById("split-browser-stage");
    const form = document.getElementById("split-browser-form");
    const shell = document.querySelector(".shell");
    if (!stage || !form) { setTimeout(hook, 250); return; }
    new ResizeObserver(scheduleSync).observe(stage);
    if (shell) new MutationObserver(scheduleSync).observe(shell, { attributes: true, attributeFilter: ["class", "style"] });
    const panel = document.getElementById("split-panel-browser");
    if (panel) new MutationObserver(scheduleSync).observe(panel, { attributes: true, attributeFilter: ["class", "style"] });
    const banner = document.getElementById("split-agent-banner");
    if (banner) new MutationObserver(scheduleSync).observe(banner, { attributes: true, attributeFilter: ["class"] });
    new MutationObserver(scheduleSync).observe(document.body, { subtree: true, attributes: true, attributeFilter: ["class", "style"] });
    window.addEventListener("resize", scheduleSync);
    form.addEventListener("submit", (e) => {
      if (isAgentActive()) return;
      e.preventDefault(); e.stopImmediatePropagation();
      openNative(document.getElementById("split-b-url")?.value);
    }, true);
    for (const id of ["split-b-launch", "split-b-empty-launch"]) {
      const btn = document.getElementById(id);
      if (btn) btn.addEventListener("click", (e) => {
        if (isAgentActive()) return;
        e.preventDefault(); e.stopImmediatePropagation();
        openNative(document.getElementById("split-b-url")?.value);
      }, true);
    }
    for (const [id, act] of [["split-b-back", "back"], ["split-b-fwd", "forward"], ["split-b-reload", "reload"]]) {
      const btn = document.getElementById(id);
      if (btn) btn.addEventListener("click", (e) => {
        if (!nativeOpen || isAgentActive()) return;
        e.preventDefault(); e.stopImmediatePropagation();
        send({ type: "native_browser_action", action: act });
      }, true);
    }
    const closeBtn = document.getElementById("split-b-close");
    if (closeBtn) closeBtn.addEventListener("click", (e) => {
      if (!nativeOpen) return;
      e.preventDefault(); e.stopImmediatePropagation();
      nativeOpen = false;
      lastKey = "";
      send({ type: "native_browser_close" });
      const empty = document.getElementById("split-browser-empty");
      if (empty) empty.style.display = "block";
    }, true);
    document.addEventListener("pointermove", () => { if (nativeOpen) scheduleSync(); }, { passive: true });
  };
  if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", hook);
  else hook();
})();
"##;

fn error_html(url: &str, msg: &str) -> String {
    let u = url.replace('<', "&lt;").replace('>', "&gt;");
    let m = msg.replace('<', "&lt;").replace('>', "&gt;");
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><style>
html,body{{margin:0;height:100%;background:#0c0d10;color:#f3f4f6;font-family:Inter,system-ui,sans-serif;display:flex;align-items:center;justify-content:center}}
.card{{max-width:460px;padding:30px;border-radius:14px;background:#14161c;border:1px solid #252934;text-align:center}}
h2{{margin:0 0 8px;color:#d98a5f}}p{{font-size:13px;color:#969eb0;line-height:1.5}}
code{{color:#f3f4f6;background:#0c0d10;padding:2px 6px;border-radius:6px}}
</style></head><body><div class="card"><h2>PrimeCortex could not start</h2>
<p>{m}</p><p>Target: <code>{u}</code></p>
<p>To connect to your Docker server, set <code>PRIMECORTEX_DESKTOP_URL</code> or <code>server_url</code> in <code>desktop.json</code>.</p>
</div></body></html>"#
    )
}

fn ensure_child_webview<'a>(
    window: &tao::window::Window,
    slot: &'a mut Option<WebView>,
    url: &str,
) -> Option<&'a WebView> {
    if slot.is_none() {
        let initial = Rect {
            position: LogicalPosition::new(720.0, 80.0).into(),
            size: LogicalSize::new(640.0, 760.0).into(),
        };
        let child = WebViewBuilder::new()
            .with_bounds(initial)
            .with_url(url)
            .with_visible(false)
            .build_as_child(window)
            .ok()?;
        *slot = Some(child);
    }
    slot.as_ref()
}

fn load_app_icon() -> Option<tao::window::Icon> {
    let bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?;
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    tao::window::Icon::from_rgba(rgba.into_raw(), w, h).ok()
}

fn main() {
    let cfg = load_config();
    let target_url = cfg.server_url.clone();

    let mut sidecar = if is_local_default_url(&target_url) && !is_healthy(&target_url) {
        SidecarHandle::try_spawn_local(DEFAULT_HOST, DEFAULT_PORT)
            .unwrap_or_else(SidecarHandle::none)
    } else {
        SidecarHandle::none()
    };

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let upd_proxy = event_loop.create_proxy();
    let ipc_proxy = event_loop.create_proxy();

    std::thread::spawn(move || {
        if let Some(info) = updater::check_latest_update(env!("CARGO_PKG_VERSION"), 4000) {
            let _ = upd_proxy.send_event(UserEvent::UpdateAvailable(info));
        }
    });

    let window = WindowBuilder::new()
        .with_title("PrimeCortex")
        .with_window_icon(load_app_icon())
        .with_inner_size(LogicalSize::new(1440.0, 900.0))
        .with_min_inner_size(LogicalSize::new(960.0, 640.0))
        .build(&event_loop)
        .expect("create PrimeCortex window");

    let already_up = is_healthy(&target_url);
    let builder = WebViewBuilder::new()
        .with_initialization_script(NATIVE_BROWSER_BRIDGE_JS)
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(req.body().to_owned()));
        });
    let builder = if already_up {
        builder.with_url(&target_url)
    } else {
        builder.with_html(SPLASH_HTML)
    };
    let webview = builder.build(&window).expect("create PrimeCortex webview");

    let mut browser_child: Option<WebView> = None;

    if !already_up {
        let probe_url = target_url.clone();
        std::thread::spawn(move || {
            for _ in 0..48 {
                if is_healthy(&probe_url) {
                    let _ = proxy.send_event(UserEvent::BackendReady(probe_url));
                    return;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            let _ = proxy.send_event(UserEvent::BackendFailed(format!(
                "No PrimeCortex backend answered at {probe_url}/health within 12s."
            )));
        });
    }

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::BackendReady(url)) => {
                let _ = webview.load_url(&url);
            }
            Event::UserEvent(UserEvent::BackendFailed(msg)) => {
                let _ = webview.load_html(&error_html(&target_url, &msg));
            }
            Event::UserEvent(UserEvent::UpdateAvailable(info)) => {
                let url = info.download_url.as_deref().unwrap_or(&info.release_url);
                let safe_ver = info.latest_version.replace('\'', "");
                let safe_url = url.replace('\'', "");
                let js = format!(
                    "(() => {{ if (document.getElementById('pc-update-banner')) return; \
                     const b = document.createElement('div'); b.id = 'pc-update-banner'; \
                     b.style.cssText = 'position:fixed;bottom:14px;right:14px;z-index:99999;background:#1a1816;color:#f3f4f6;border:1px solid #d98a5f;border-radius:10px;padding:10px 14px;font:13px/1.4 system-ui,sans-serif;display:flex;align-items:center;gap:10px;box-shadow:0 8px 24px rgba(0,0,0,.45)'; \
                     b.innerHTML = '<span>PrimeCortex <b>v{safe_ver}</b> available</span><a href=\"{safe_url}\" target=\"_blank\" style=\"color:#d98a5f;font-weight:600;text-decoration:none\">Download</a><button style=\"background:none;border:0;color:#969eb0;cursor:pointer;font-size:15px\" onclick=\"this.parentNode.remove()\">×</button>'; \
                     document.body.appendChild(b); }})()"
                );
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UserEvent::Ipc(raw)) => {
                let Ok(msg) = serde_json::from_str::<IpcMsg>(&raw) else {
                    return;
                };
                match msg {
                    IpcMsg::Bounds {
                        visible,
                        x,
                        y,
                        w,
                        h,
                    } => {
                        if let Some(child) = browser_child.as_ref() {
                            if visible && w >= 40.0 && h >= 40.0 {
                                let _ = child.set_bounds(Rect {
                                    position: LogicalPosition::new(x, y).into(),
                                    size: LogicalSize::new(w, h).into(),
                                });
                                let _ = child.set_visible(true);
                            } else {
                                let _ = child.set_visible(false);
                            }
                        }
                    }
                    IpcMsg::Nav { url } => {
                        if (url.starts_with("http://") || url.starts_with("https://"))
                            && let Some(child) =
                                ensure_child_webview(&window, &mut browser_child, &url)
                        {
                            let _ = child.load_url(&url);
                            let _ = child.set_visible(true);
                        }
                    }
                    IpcMsg::Action { action } => {
                        if let Some(child) = browser_child.as_ref() {
                            let js = match action.as_str() {
                                "back" => "history.back()",
                                "forward" => "history.forward()",
                                "reload" => "location.reload()",
                                _ => return,
                            };
                            let _ = child.evaluate_script(js);
                        }
                    }
                    IpcMsg::Close => {
                        browser_child = None;
                    }
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                browser_child = None;
                sidecar.stop();
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}
