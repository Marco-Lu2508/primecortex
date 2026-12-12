//! Pluggable command sandbox backends (`local`, `docker`, `remote`) for `shell.run`.
//!
//! Configured via `PRIMECORTEX_SANDBOX_BACKEND`:
//! - `local` (default): local workspace-confined subprocess in `shell.rs`.
//! - `docker`: isolated `docker run --rm --network=none --read-only` container
//!   mounting the workspace to `/workspace` (requires `docker` on PATH).
//! - `remote`: delegates command execution over HTTP `POST /exec` to
//!   `PRIMECORTEX_SANDBOX_URL` (Modal/Daytona/E2B-style runner).

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// Env var selecting the shell execution sandbox backend.
pub const SANDBOX_BACKEND_ENV: &str = "PRIMECORTEX_SANDBOX_BACKEND";
/// Env var overriding the Docker image used by `SandboxBackend::Docker`.
pub const SANDBOX_IMAGE_ENV: &str = "PRIMECORTEX_SANDBOX_IMAGE";
/// Env var naming the HTTP runner endpoint for `SandboxBackend::RemoteHttp`.
pub const SANDBOX_URL_ENV: &str = "PRIMECORTEX_SANDBOX_URL";
/// Env var naming an *environment variable* holding the bearer token for `RemoteHttp`.
pub const SANDBOX_TOKEN_ENV_VAR: &str = "PRIMECORTEX_SANDBOX_TOKEN_ENV";

const DEFAULT_DOCKER_IMAGE: &str = "alpine:3.20";

/// Selected command isolation backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxBackend {
    /// Local host/container subprocess.
    Local,
    /// Ephemeral Docker container (`--network=none --read-only`).
    Docker {
        /// Container image tag.
        image: String,
    },
    /// Remote HTTP sandbox runner (`POST <url>/exec`).
    RemoteHttp {
        /// Base URL of the sandbox runner.
        url: String,
        /// Optional bearer token read from env.
        token: Option<String>,
    },
}

/// Result of a sandboxed command execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxOutput {
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Exit code (`None` when terminated by signal/timeout).
    pub exit_code: Option<i32>,
    /// Whether the execution hit its timeout.
    pub timed_out: bool,
    /// Backend label recorded in tool output (`docker` / `remote`).
    pub backend: String,
}

impl SandboxBackend {
    /// Resolve from process environment (`Local` when unset or `"local"`).
    pub fn from_env() -> Result<Self> {
        let raw = std::env::var(SANDBOX_BACKEND_ENV).unwrap_or_default();
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "" | "local" => Ok(Self::Local),
            "docker" => {
                let image = std::env::var(SANDBOX_IMAGE_ENV)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| DEFAULT_DOCKER_IMAGE.to_owned());
                Ok(Self::Docker { image })
            }
            "remote" | "remote-http" => {
                let url = std::env::var(SANDBOX_URL_ENV)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        PrimeCortexError::Unsupported(format!(
                            "sandbox=remote requires {SANDBOX_URL_ENV} to be set"
                        ))
                    })?;
                let token = std::env::var(SANDBOX_TOKEN_ENV_VAR)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .and_then(|env_name| std::env::var(env_name.trim()).ok())
                    .filter(|t| !t.trim().is_empty());
                Ok(Self::RemoteHttp {
                    url: url.trim_end_matches('/').to_owned(),
                    token,
                })
            }
            other => Err(PrimeCortexError::Unsupported(format!(
                "unknown {SANDBOX_BACKEND_ENV}={other:?}; expected local, docker, or remote"
            ))),
        }
    }

    /// Build the exact `docker run` argv for one command (pure, unit-tested).
    #[must_use]
    pub fn docker_argv(image: &str, workdir: &Path, command: &str) -> Vec<String> {
        vec![
            "run".to_owned(),
            "--rm".to_owned(),
            "--network=none".to_owned(),
            "--read-only".to_owned(),
            "--tmpfs".to_owned(),
            "/tmp:rw,noexec,nosuid".to_owned(),
            "--memory=512m".to_owned(),
            "--cpus=1".to_owned(),
            "-v".to_owned(),
            format!("{}:/workspace:rw", workdir.to_string_lossy()),
            "-w".to_owned(),
            "/workspace".to_owned(),
            image.to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            command.to_owned(),
        ]
    }

    /// Execute `command` inside this non-local backend.
    pub async fn execute(
        &self,
        command: &str,
        workdir: &Path,
        timeout: Duration,
    ) -> Result<SandboxOutput> {
        match self {
            Self::Local => Err(PrimeCortexError::Tool(
                "SandboxBackend::execute called for Local".into(),
            )),
            Self::Docker { image } => run_docker(image, workdir, command, timeout).await,
            Self::RemoteHttp { url, token } => {
                run_remote_http(url, token.as_deref(), workdir, command, timeout).await
            }
        }
    }
}

async fn run_docker(
    image: &str,
    workdir: &Path,
    command: &str,
    timeout: Duration,
) -> Result<SandboxOutput> {
    let argv = SandboxBackend::docker_argv(image, workdir, command);
    let mut cmd = tokio::process::Command::new("docker");
    cmd.args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            PrimeCortexError::Unsupported(
                "docker sandbox backend selected, but `docker` binary is not on PATH".into(),
            )
        } else {
            PrimeCortexError::Tool(format!("docker sandbox spawn failed: {e}"))
        }
    })?;
    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => Ok(SandboxOutput {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            exit_code: out.status.code(),
            timed_out: false,
            backend: format!("docker:{image}"),
        }),
        Ok(Err(e)) => Err(PrimeCortexError::Tool(format!(
            "docker sandbox failed: {e}"
        ))),
        Err(_) => Ok(SandboxOutput {
            stdout: String::new(),
            stderr: format!("docker sandbox timed out after {}s", timeout.as_secs()),
            exit_code: None,
            timed_out: true,
            backend: format!("docker:{image}"),
        }),
    }
}

async fn run_remote_http(
    base_url: &str,
    token: Option<&str>,
    workdir: &Path,
    command: &str,
    timeout: Duration,
) -> Result<SandboxOutput> {
    let client = reqwest::Client::builder()
        .timeout(timeout + Duration::from_secs(5))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("remote sandbox client: {e}")))?;
    let mut req = client
        .post(format!("{base_url}/exec"))
        .json(&serde_json::json!({
            "command": command,
            "cwd": workdir.to_string_lossy(),
            "timeout_seconds": timeout.as_secs().max(1),
        }));
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("remote sandbox request failed: {e}")))?;
    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(PrimeCortexError::Tool(format!(
            "remote sandbox HTTP {code}: {body}"
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("remote sandbox invalid JSON: {e}")))?;
    Ok(SandboxOutput {
        stdout: body
            .get("stdout")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        stderr: body
            .get("stderr")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        exit_code: body
            .get("exit_code")
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok()),
        timed_out: body
            .get("timed_out")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        backend: "remote".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::post};
    use tokio::net::TcpListener;

    #[test]
    fn docker_argv_enforces_network_none_and_read_only() {
        let argv = SandboxBackend::docker_argv("alpine:3.20", Path::new("/tmp/ws"), "echo hi");
        assert!(argv.contains(&"--network=none".to_owned()));
        assert!(argv.contains(&"--read-only".to_owned()));
        assert!(argv.contains(&"/tmp/ws:/workspace:rw".to_owned()));
        assert_eq!(argv.last().map(String::as_str), Some("echo hi"));
    }

    #[tokio::test]
    async fn remote_http_sandbox_executes_against_loopback_server() {
        let app = Router::new().route(
            "/exec",
            post(|Json(body): Json<serde_json::Value>| async move {
                let cmd = body["command"].as_str().unwrap_or("");
                Json(serde_json::json!({
                    "stdout": format!("ran:{cmd}"),
                    "stderr": "",
                    "exit_code": 0,
                    "timed_out": false
                }))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let backend = SandboxBackend::RemoteHttp {
            url: format!("http://{addr}"),
            token: Some("test-tok".into()),
        };
        let out = backend
            .execute("cargo test", Path::new("/tmp"), Duration::from_secs(5))
            .await
            .expect("exec");
        assert_eq!(out.stdout, "ran:cargo test");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.backend, "remote");
    }
}
