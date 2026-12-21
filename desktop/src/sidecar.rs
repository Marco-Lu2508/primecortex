//! Local `primecortex` backend sidecar lifecycle + desktop config persistence.

use crate::types::DesktopConfig;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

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
    config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &DesktopConfig) {
    if let Some(p) = config_path() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(cfg) {
            let _ = std::fs::write(p, json);
        }
    }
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
        match cmd.spawn() {
            Ok(child) => Some(Self { child: Some(child) }),
            Err(_) => None,
        }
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
