#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Unified PrimeCortex Desktop App (`tao` + `wry`).
//!
//! Same model as Hermes Desktop, Claude Desktop, and ChatGPT Desktop:
//! one native OS window (no browser tabs, no address bar, own icon) that
//! silently starts the bundled `primecortex web` sidecar and renders the
//! **exact same full PrimeCortex UI** as Docker/Browser.
//! To connect to a remote/Docker server instead, set `PRIMECORTEX_DESKTOP_URL`
//! or `server_url` in `~/.config/primecortex/desktop.json`
//! (`%APPDATA%\primecortex\desktop.json` on Windows).

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "C" {}

mod sidecar;

use sidecar::{
    DEFAULT_HOST, DEFAULT_PORT, SidecarHandle, is_healthy, is_local_default_url, load_config,
};
use std::time::Duration;
use tao::{
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    window::WindowBuilder,
};
use wry::WebViewBuilder;

#[derive(Debug)]
enum UserEvent {
    BackendReady(String),
    BackendFailed(String),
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

    let window = WindowBuilder::new()
        .with_title("PrimeCortex")
        .with_inner_size(tao::dpi::LogicalSize::new(1440.0, 900.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(960.0, 640.0))
        .build(&event_loop)
        .expect("create PrimeCortex window");

    let already_up = is_healthy(&target_url);
    let builder = WebViewBuilder::new();
    let builder = if already_up {
        builder.with_url(&target_url)
    } else {
        builder.with_html(SPLASH_HTML)
    };
    let webview = builder.build(&window).expect("create PrimeCortex webview");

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
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                sidecar.stop();
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}
