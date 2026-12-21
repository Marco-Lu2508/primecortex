#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use tauri::tray::TrayIconBuilder;
use tauri::Manager;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DaemonConfig {
    base_url: String,
    token: Option<String>,
}

#[tauri::command]
async fn fetch_control_plane(cfg: DaemonConfig) -> Result<serde_json::Value, String> {
    let url = format!("{}/api/control-plane", cfg.base_url.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let mut req = client.get(url);
    if let Some(tok) = cfg.token.as_deref().filter(|s| !s.trim().is_empty()) {
        req = req.bearer_auth(tok);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {body}"));
    }
    Ok(body)
}

fn main() {
    let _ = tauri::Builder::default()
        .setup(|app| {
            let _tray = TrayIconBuilder::new()
                .tooltip("PrimeCortex Companion")
                .on_tray_icon_event(|tray, _| {
                    if let Some(win) = tray.app_handle().get_webview_window("main") {
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                })
                .build(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![fetch_control_plane])
        .run(tauri::generate_context!());
}
