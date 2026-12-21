//! Config + silent sidecar lifecycle for the unified PrimeCortex desktop app.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8765;
pub const DEFAULT_URL: &str = "http://127.0.0.1:8765";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopConfig {
    pub server_url: String,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_URL.to_owned(),
        }
    }
}

pub fn config_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    base.map(|b| b.join("primecortex").join("desktop.json"))
}

pub fn load_config() -> DesktopConfig {
    let mut cfg: DesktopConfig = config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if let Ok(env_url) = std::env::var("PRIMECORTEX_DESKTOP_URL") {
        let trimmed = env_url.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            cfg.server_url = trimmed.trim_end_matches('/').to_owned();
        }
    }
    if !(cfg.server_url.starts_with("http://") || cfg.server_url.starts_with("https://")) {
        cfg.server_url = DEFAULT_URL.to_owned();
    }
    cfg.server_url = cfg.server_url.trim_end_matches('/').to_owned();
    cfg
}

pub fn is_local_default_url(url: &str) -> bool {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed == DEFAULT_URL || trimmed == "http://localhost:8765"
}

pub fn find_sidecar_bin() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "primecortex.exe"
    } else {
        "primecortex"
    };
    if let Ok(cur) = std::env::current_exe()
        && let Some(dir) = cur.parent()
    {
        for candidate in [dir.join("sidecar").join(exe_name), dir.join(exe_name)] {
            if candidate.is_file() {
                return Some(candidate);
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

pub fn is_healthy(base_url: &str) -> bool {
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(900))
        .build()
    else {
        return false;
    };
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    client
        .get(url)
        .send()
        .is_ok_and(|r| r.status().is_success())
}

pub struct SidecarHandle {
    child: Option<Child>,
}

impl SidecarHandle {
    pub fn none() -> Self {
        Self { child: None }
    }

    pub fn try_spawn_local(host: &str, port: u16) -> Option<Self> {
        let bin = find_sidecar_bin()?;
        let mut cmd = Command::new(bin);
        cmd.args(["web", "--host", host, "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.spawn().ok().map(|c| Self { child: Some(c) })
    }

    pub fn stop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for SidecarHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_local_default_urls() {
        assert!(is_local_default_url("http://127.0.0.1:8765"));
        assert!(is_local_default_url("http://localhost:8765/"));
        assert!(!is_local_default_url("https://primecortex.example.com"));
    }
}
