//! Desktop configuration and the lifecycle of the bundled backend.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8765;
/// A cold start can be slow: virus scanners read the whole binary.
pub const START_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DesktopConfig {
    /// Remote or Docker server; empty runs the bundled backend.
    #[serde(default)]
    pub server_url: String,
}

/// Per-user directory for logs, web data and the instance file.
pub fn app_dir() -> PathBuf {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else {
        var("XDG_DATA_HOME").or_else(|| var("HOME").map(|h| h.join(".local").join("share")))
    };
    base.unwrap_or_else(std::env::temp_dir)
        .join("primecortex")
        .join("desktop")
}

pub fn config_path() -> Option<PathBuf> {
    let var = |k: &str| std::env::var_os(k).map(PathBuf::from);
    let base = if cfg!(windows) {
        var("APPDATA")
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|h| h.join(".config")))
    };
    base.map(|b| b.join("primecortex").join("desktop.json"))
}

fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// The configured remote server, or `None` for the bundled backend.
/// The old default (`http://127.0.0.1:8765`) means "bundled" too.
fn remote_from(env_url: Option<&str>, file_url: Option<&str>) -> Option<String> {
    let url = env_url
        .into_iter()
        .chain(file_url)
        .map(|u| u.trim().trim_end_matches('/'))
        .find(|u| is_http_url(u))?;
    let bundled = ["http://127.0.0.1:8765", "http://localhost:8765"];
    (!bundled.contains(&url)).then(|| url.to_owned())
}

pub fn remote_server() -> Option<String> {
    let file: DesktopConfig = config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let env = std::env::var("PRIMECORTEX_DESKTOP_URL").ok();
    remote_from(env.as_deref(), Some(&file.server_url))
}

pub fn find_sidecar_bin() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "primecortex.exe"
    } else {
        "primecortex"
    };
    let cur = std::env::current_exe().ok()?;
    // Linux starts through a symlink in /usr/bin.
    let cur = std::fs::canonicalize(&cur).unwrap_or(cur);
    let dir = cur.parent()?;
    [dir.join("sidecar").join(exe_name), dir.join(exe_name)]
        .into_iter()
        .find(|c| c.is_file())
}

/// `GET /health` on a loopback backend (plain HTTP, no TLS stack).
fn local_health(port: u16) -> bool {
    let request = || -> std::io::Result<[u8; 12]> {
        let addr = (DEFAULT_HOST, port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::other("no address"))?;
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        // In one packet, and only the status is read: Windows discards
        // the rest of the answer when the server closes early.
        let get = format!(
            "GET /health HTTP/1.1\r\nHost: {DEFAULT_HOST}:{port}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(get.as_bytes())?;
        let mut status = [0u8; 12];
        s.read_exact(&mut status)?;
        Ok(status)
    };
    request().is_ok_and(|status| status == *b"HTTP/1.1 200")
}

/// The default port when free, else any free one: another program (or
/// a leftover backend of an older version) may hold it.
pub fn pick_port() -> std::io::Result<u16> {
    TcpListener::bind((DEFAULT_HOST, DEFAULT_PORT))
        .or_else(|_| TcpListener::bind((DEFAULT_HOST, 0)))?
        .local_addr()
        .map(|a| a.port())
}

/// Folder the agent works in: a visible one the user owns, not the
/// program directory the app was started from.
pub fn default_workspace() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    let dir = PathBuf::from(home).join("PrimeCortex");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Browser and control data handed to the backend.
pub struct NativeBrowserEnv {
    pub cdp_port: u16,
    pub control_port: u16,
    pub token: String,
}

/// The running backend. It watches its stdin and exits when this
/// handle (or the whole app, even after a crash) goes away.
pub struct Sidecar {
    child: Child,
    pub port: u16,
    log: PathBuf,
}

impl Sidecar {
    pub fn spawn(native: Option<&NativeBrowserEnv>, owner_key: &str) -> Result<Self, String> {
        let bin = find_sidecar_bin()
            .ok_or("The bundled backend is missing. Please reinstall PrimeCortex.")?;
        let port = pick_port().map_err(|e| format!("No free local port: {e}"))?;
        let dir = app_dir();
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let log = dir.join("backend.log");
        let log_file =
            std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        let log_err = log_file.try_clone().map_err(|e| e.to_string())?;
        let mut cmd = Command::new(&bin);
        cmd.args(["web", "--host", DEFAULT_HOST, "--port", &port.to_string()])
            .env("PRIMECORTEX_EXIT_WITH_PARENT", "1")
            .env("PRIMECORTEX_DESKTOP_OWNER_KEY", owner_key)
            .stdin(Stdio::piped())
            .stdout(log_file)
            .stderr(log_err);
        if let Some(ws) = default_workspace() {
            cmd.arg("--cwd").arg(&ws).current_dir(&ws);
        }
        if let Some(n) = native {
            cmd.env(
                "PRIMECORTEX_NATIVE_BROWSER_CDP_PORT",
                n.cdp_port.to_string(),
            )
            .env(
                "PRIMECORTEX_NATIVE_BROWSER_CONTROL_PORT",
                n.control_port.to_string(),
            )
            .env("PRIMECORTEX_NATIVE_BROWSER_TOKEN", &n.token);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let child = cmd
            .spawn()
            .map_err(|e| format!("{} did not start: {e}", bin.display()))?;
        Ok(Self { child, port, log })
    }

    pub fn url(&self) -> String {
        format!("http://{DEFAULT_HOST}:{}", self.port)
    }

    /// Wait until the backend answers; fails early when it exits.
    pub fn wait_ready(&mut self) -> Result<(), String> {
        let start = std::time::Instant::now();
        while start.elapsed() < START_TIMEOUT {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(format!(
                    "The backend stopped during startup ({status}).\n{}",
                    log_tail(&self.log)
                ));
            }
            if local_health(self.port) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        Err(format!(
            "The backend did not answer within {} seconds.\n{}",
            START_TIMEOUT.as_secs(),
            log_tail(&self.log)
        ))
    }

    /// Ask for a clean exit (closed stdin), then enforce it.
    pub fn stop(&mut self) {
        drop(self.child.stdin.take());
        for _ in 0..30 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.stop();
    }
}

fn log_tail(path: &Path) -> String {
    let text = std::fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(12)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_real_remote_url_replaces_the_bundled_backend() {
        let remote = Some("https://pc.example.com".to_owned());
        assert_eq!(remote_from(None, None), None);
        assert_eq!(remote_from(None, Some("")), None);
        assert_eq!(remote_from(None, Some("http://127.0.0.1:8765")), None);
        assert_eq!(remote_from(Some("http://localhost:8765/"), None), None);
        assert_eq!(remote_from(None, Some("https://pc.example.com/")), remote);
        assert_eq!(
            remote_from(Some("https://pc.example.com"), Some("http://x")),
            remote
        );
        assert_eq!(remote_from(Some("file:///etc"), None), None);
    }

    #[test]
    fn a_taken_default_port_is_replaced() {
        let _hold = TcpListener::bind((DEFAULT_HOST, DEFAULT_PORT));
        let port = pick_port().expect("port");
        assert!(port != 0 && port != DEFAULT_PORT);
    }

    #[test]
    fn health_needs_a_real_answer() {
        let srv = TcpListener::bind((DEFAULT_HOST, 0)).expect("bind");
        let port = srv.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for body in ["HTTP/1.1 500 x\r\n\r\n", "HTTP/1.1 200 OK\r\n\r\n{}"] {
                let (mut s, _) = srv.accept().expect("accept");
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(body.as_bytes());
            }
        });
        assert!(!local_health(port));
        assert!(local_health(port));
    }
}
