#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{Manager, RunEvent};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8765;
const DEFAULT_URL: &str = "http://127.0.0.1:8765";

struct AppState {
    sidecar: Mutex<Option<Child>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BootStatus {
    ready: bool,
    url: String,
    started_sidecar: bool,
    message: String,
}

fn config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    base.map(|b| b.join("primecortex").join("desktop.json"))
}

fn load_saved_url() -> Option<String> {
    let p = config_path()?;
    let raw = std::fs::read_to_string(p).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    v.get("server_url")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(|s| s.trim_end_matches('/').to_owned())
}

fn save_url(url: &str) {
    if let Some(p) = config_path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = serde_json::json!({ "server_url": url.trim_end_matches('/') });
        let _ = std::fs::write(p, body.to_string());
    }
}

fn find_primecortex_bin() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "primecortex.exe"
    } else {
        "primecortex"
    };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let candidates = [
                dir.join(exe_name),
                dir.join("sidecar").join(exe_name),
                dir.join("resources").join("sidecar").join(exe_name),
                dir.join("..")
                    .join("lib")
                    .join("PrimeCortex")
                    .join("sidecar")
                    .join(exe_name),
            ];
            for c in candidates {
                if c.is_file() {
                    return Some(c);
                }
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let c = dir.join(exe_name);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

async fn check_health(base_url: &str) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_millis(1200))
        .build()
    else {
        return false;
    };
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    match client.get(url).send().await {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

fn spawn_local_sidecar(bin: &PathBuf) -> std::io::Result<Child> {
    let mut cmd = Command::new(bin);
    cmd.args([
        "web",
        "--host",
        DEFAULT_HOST,
        "--port",
        &DEFAULT_PORT.to_string(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn()
}

fn stop_sidecar(state: &AppState) {
    if let Ok(mut guard) = state.sidecar.lock() {
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[tauri::command]
async fn get_saved_server_url() -> String {
    load_saved_url().unwrap_or_else(|| DEFAULT_URL.to_owned())
}

#[tauri::command]
async fn bootstrap_backend(
    state: tauri::State<'_, AppState>,
    window: tauri::WebviewWindow,
    preferred_url: Option<String>,
) -> Result<BootStatus, String> {
    let target = preferred_url
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(|s| s.trim_end_matches('/').to_owned())
        .or_else(load_saved_url)
        .unwrap_or_else(|| DEFAULT_URL.to_owned());

    // 1. Reuse already-running local or remote PrimeCortex server.
    if check_health(&target).await {
        save_url(&target);
        if let Ok(parsed) = target.parse() {
            let _ = window.navigate(parsed);
        }
        return Ok(BootStatus {
            ready: true,
            url: target,
            started_sidecar: false,
            message: "Connected to PrimeCortex.".to_owned(),
        });
    }

    // 2. If targeting local default URL, auto-start the bundled `primecortex` CLI.
    let is_local_default = target == DEFAULT_URL || target == "http://localhost:8765";
    if is_local_default {
        if let Some(bin) = find_primecortex_bin() {
            let already_running = state
                .sidecar
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|_| ()))
                .is_some();
            if !already_running {
                let child = spawn_local_sidecar(&bin)
                    .map_err(|e| format!("Failed to start local PrimeCortex backend: {e}"))?;
                if let Ok(mut guard) = state.sidecar.lock() {
                    *guard = Some(child);
                }
            }
            for _ in 0..40 {
                if check_health(DEFAULT_URL).await {
                    save_url(DEFAULT_URL);
                    if let Ok(parsed) = DEFAULT_URL.parse() {
                        let _ = window.navigate(parsed);
                    }
                    return Ok(BootStatus {
                        ready: true,
                        url: DEFAULT_URL.to_owned(),
                        started_sidecar: true,
                        message: "Local PrimeCortex backend started.".to_owned(),
                    });
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            return Ok(BootStatus {
                ready: false,
                url: DEFAULT_URL.to_owned(),
                started_sidecar: true,
                message: "Local backend did not respond on http://127.0.0.1:8765 within 10s."
                    .to_owned(),
            });
        }
        return Ok(BootStatus {
            ready: false,
            url: target,
            started_sidecar: false,
            message:
                "No bundled `primecortex` binary found and no server is running on 127.0.0.1:8765. Connect to your PrimeCortex server URL below."
                    .to_owned(),
        });
    }

    Ok(BootStatus {
        ready: false,
        url: target.clone(),
        started_sidecar: false,
        message: format!("Could not reach {target}/health. Check the URL or start the server."),
    })
}

fn main() {
    let app = tauri::Builder::default()
        .manage(AppState {
            sidecar: Mutex::new(None),
        })
        .setup(|app| {
            let _tray = tauri::tray::TrayIconBuilder::new()
                .tooltip("PrimeCortex")
                .on_tray_icon_event(|tray, _| {
                    if let Some(win) = tray.app_handle().get_webview_window("main") {
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                })
                .build(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_saved_server_url,
            bootstrap_backend
        ])
        .build(tauri::generate_context!());

    match app {
        Ok(app) => {
            app.run(|handle, event| {
                if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
                    if let Some(state) = handle.try_state::<AppState>() {
                        stop_sidecar(&state);
                    }
                }
            });
        }
        Err(e) => {
            eprintln!("PrimeCortex desktop failed to start: {e}");
        }
    }
}
