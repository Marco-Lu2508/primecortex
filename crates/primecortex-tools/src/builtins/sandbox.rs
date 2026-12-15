//! Pluggable command sandbox backends (`local`, `docker`, `bwrap`, `remote`) for `shell.run`.
//!
//! Configured via `PRIMECORTEX_SANDBOX_BACKEND`:
//! - `local` (default): local workspace-confined subprocess in `shell.rs`.
//! - `docker`: isolated `docker run --rm --network=none --read-only` container
//!   mounting the workspace to `/workspace` (requires `docker` on PATH).
//! - `bwrap`: bubblewrap (`bwrap` on PATH, operator-installed): root bound
//!   read-only, only the workspace bound read-write, network unshared.
//! - `remote`: delegates command execution over HTTP `POST /exec` to
//!   `PRIMECORTEX_SANDBOX_URL` (Modal/Daytona/E2B-style runner).

use super::proc;
use super::web_http::read_body_capped;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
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

/// Hard cap on one remote-sandbox HTTP response body (TOOLS-8):
/// the runner's JSON reply is read with this cap enforced while
/// streaming instead of buffering unbounded into RAM.
const MAX_REMOTE_SANDBOX_BODY_BYTES: usize = 16 * 1024 * 1024;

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
    /// Bubblewrap process sandbox (root read-only, workspace
    /// read-write, network unshared; requires `bwrap` on PATH).
    Bwrap,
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
    /// Backend label recorded in tool output (`docker:<image>` / `bwrap` / `remote`).
    pub backend: String,
}

impl SandboxBackend {
    /// Resolve from process environment (`Local` when unset or `"local"`).
    pub fn from_env() -> Result<Self> {
        let raw = std::env::var(SANDBOX_BACKEND_ENV).unwrap_or_default();
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "" | "local" | "bwrap" => Self::backend_from_value(&norm),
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
                let url = url.trim().trim_end_matches('/').to_owned();
                validate_remote_url(&url)?;
                let token = std::env::var(SANDBOX_TOKEN_ENV_VAR)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .and_then(|env_name| std::env::var(env_name.trim()).ok())
                    .filter(|t| !t.trim().is_empty());
                Ok(Self::RemoteHttp { url, token })
            }
            other => Self::backend_from_value(other),
        }
    }

    /// Parse the env backend value for the branches that need no
    /// further env lookups (`local`/`bwrap`/unknown). Split out
    /// of [`SandboxBackend::from_env`] so the parse is unit-testable
    /// without mutating process env in parallel tests.
    fn backend_from_value(norm: &str) -> Result<Self> {
        match norm {
            "" | "local" => Ok(Self::Local),
            "bwrap" => Ok(Self::Bwrap),
            other => Err(PrimeCortexError::Unsupported(format!(
                "unknown {SANDBOX_BACKEND_ENV}={other:?}; expected local, docker, bwrap, or remote"
            ))),
        }
    }

    /// Build the exact `docker run` argv for one command (pure, unit-tested).
    ///
    /// `--cidfile <path>` makes docker write the container id to
    /// `path` once started, so a timeout can `docker kill` the exact
    /// container (`run_capped` killing the docker client process is
    /// not enough — `--rm` only removes the container when the
    /// client exits cleanly and the container actually stops).
    #[must_use]
    pub fn docker_argv(image: &str, workdir: &Path, command: &str, cidfile: &Path) -> Vec<String> {
        vec![
            "run".to_owned(),
            "--rm".to_owned(),
            "--cidfile".to_owned(),
            cidfile.to_string_lossy().into_owned(),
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

    /// Build the exact `bwrap` argv for one command (pure,
    /// unit-tested; the `bwrap` binary name itself is not part of
    /// the argv, mirroring [`SandboxBackend::docker_argv`]).
    ///
    /// Root is bound read-only (`--ro-bind / /`), then the host
    /// `$HOME` is masked with a tmpfs (TOOLS-10: without it the
    /// payload could read `~/.ssh`, `~/.aws/credentials`, … under
    /// the same uid even though writes are confined), then only
    /// the workspace and the per-run home tmp dir are bound
    /// read-write over it (later `--bind` wins for those paths —
    /// a workspace under `$HOME` stays reachable through its own
    /// bind), the network namespace is unshared, and the process
    /// dies with its parent. `home_tmp` becomes `$HOME` for the
    /// payload.
    #[must_use]
    pub fn bwrap_argv(workdir: &Path, command: &str, home_tmp: &Path) -> Vec<String> {
        let host_home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::bwrap_argv_with_host_home(workdir, command, home_tmp, host_home.as_deref())
    }

    /// [`Self::bwrap_argv`] with an explicit host-home path to mask
    /// (test seam; production reads `$HOME`).
    #[must_use]
    pub fn bwrap_argv_with_host_home(
        workdir: &Path,
        command: &str,
        home_tmp: &Path,
        host_home: Option<&Path>,
    ) -> Vec<String> {
        let workdir = workdir.to_string_lossy().into_owned();
        let home_tmp = home_tmp.to_string_lossy().into_owned();
        let mut argv: Vec<String> = vec!["--ro-bind".to_owned(), "/".to_owned(), "/".to_owned()];
        if let Some(home) = host_home
            && home.is_absolute()
            && home != Path::new("/")
        {
            argv.push("--tmpfs".to_owned());
            argv.push(home.to_string_lossy().into_owned());
        }
        argv.extend([
            "--bind".to_owned(),
            workdir.clone(),
            workdir,
            "--bind".to_owned(),
            home_tmp.clone(),
            home_tmp.clone(),
            "--dev".to_owned(),
            "/dev".to_owned(),
            "--proc".to_owned(),
            "/proc".to_owned(),
            "--unshare-net".to_owned(),
            "--die-with-parent".to_owned(),
            "--setenv".to_owned(),
            "HOME".to_owned(),
            home_tmp,
            "sh".to_owned(),
            "-c".to_owned(),
            command.to_owned(),
        ]);
        argv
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
            Self::Bwrap => run_bwrap(workdir, command, timeout).await,
            Self::RemoteHttp { url, token } => {
                run_remote_http(url, token.as_deref(), workdir, command, timeout).await
            }
        }
    }
}

/// Validate a remote sandbox base URL: `https` everywhere, plain
/// `http` only on loopback (local test/dev runners). Commands and an
/// optional bearer token are sent to this URL, so a plain-http remote
/// would expose both on the wire.
fn validate_remote_url(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw).map_err(|e| {
        PrimeCortexError::InvalidInput(format!(
            "remote sandbox URL {raw:?} is not a valid URL: {e}"
        ))
    })?;
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(url.host_str()) => Ok(()),
        "http" => Err(PrimeCortexError::Unsupported(format!(
            "remote sandbox URL must use https (plain http is only allowed \
             for loopback runners): {raw}"
        ))),
        other => Err(PrimeCortexError::Unsupported(format!(
            "remote sandbox URL scheme {other:?} is not supported (expected https, \
             or http on loopback): {raw}"
        ))),
    }
}

/// Whether `host` names the local machine (`localhost`, `127.0.0.1`,
/// `::1` — `Url::host_str` yields the bracketed IPv6 form).
fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("localhost" | "127.0.0.1" | "::1" | "[::1]"))
}

static CIDFILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique per-run cidfile path in the temp dir (docker writes the
/// container id there; a stale file is removed before spawn).
fn unique_cidfile_path() -> std::path::PathBuf {
    let seq = CIDFILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "primecortex-docker-{}-{nanos}-{seq}.cid",
        std::process::id()
    ))
}

/// `docker kill <id>` for the container recorded in `cidfile`
/// (best-effort, bounded): the timeout cleanup for a container whose
/// docker client was already killed by `run_capped`.
async fn docker_kill_cidfile(cidfile: &Path) {
    let Ok(text) = tokio::fs::read_to_string(cidfile).await else {
        return;
    };
    let id = text.trim();
    if id.is_empty() {
        return;
    }
    let mut cmd = tokio::process::Command::new("docker");
    cmd.arg("kill")
        .arg(id)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = tokio::time::timeout(Duration::from_secs(10), cmd.status()).await;
}

async fn run_docker(
    image: &str,
    workdir: &Path,
    command: &str,
    timeout: Duration,
) -> Result<SandboxOutput> {
    let cidfile = unique_cidfile_path();
    // A stale cidfile from a crashed earlier run must never be
    // mistaken for this run's container id.
    let _ = tokio::fs::remove_file(&cidfile).await;
    let argv = SandboxBackend::docker_argv(image, workdir, command, &cidfile);
    let mut cmd = tokio::process::Command::new("docker");
    cmd.args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let capped = match proc::run_capped(cmd, proc::CapConfig::new(timeout)).await {
        Ok(capped) => capped,
        Err(proc::ProcError::Spawn(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            let _ = tokio::fs::remove_file(&cidfile).await;
            return Err(PrimeCortexError::Unsupported(
                "docker sandbox backend selected, but `docker` binary is not on PATH".into(),
            ));
        }
        Err(proc::ProcError::Spawn(e)) => {
            let _ = tokio::fs::remove_file(&cidfile).await;
            return Err(PrimeCortexError::Tool(format!(
                "docker sandbox spawn failed: {e}"
            )));
        }
        Err(proc::ProcError::Wait(e)) => {
            let _ = tokio::fs::remove_file(&cidfile).await;
            return Err(PrimeCortexError::Tool(format!(
                "docker sandbox failed: {e}"
            )));
        }
    };
    if capped.timed_out {
        // Killing the docker client does not stop its container:
        // kill the exact container recorded in the cidfile.
        docker_kill_cidfile(&cidfile).await;
    }
    let _ = tokio::fs::remove_file(&cidfile).await;
    Ok(SandboxOutput {
        stdout: String::from_utf8_lossy(&capped.stdout).into_owned(),
        stderr: if capped.timed_out {
            format!("docker sandbox timed out after {}s", timeout.as_secs())
        } else {
            String::from_utf8_lossy(&capped.stderr).into_owned()
        },
        exit_code: capped.status.code(),
        timed_out: capped.timed_out,
        backend: format!("docker:{image}"),
    })
}

/// Locate `name` on `PATH` (`PATH` split, first existing file) —
/// same semantics as `cross_bench::which_binary`: a pure probe
/// that spawns nothing. Split out with an explicit `PATH` value
/// so tests need no process-env mutation.
fn find_on_path_with(name: &str, path_var: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    if name.contains('/') {
        let p = std::path::PathBuf::from(name);
        return if p.is_file() { Some(p) } else { None };
    }
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// [`find_on_path_with`] against the process `PATH`.
fn find_binary_on_path(name: &str) -> Option<std::path::PathBuf> {
    find_on_path_with(name, std::env::var_os("PATH").as_deref())
}

static BWRAP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Unique per-run home tmp dir for the bwrap payload (`$HOME`
/// inside the sandbox); created by the caller, removed after.
fn unique_bwrap_home_tmp() -> std::path::PathBuf {
    let seq = BWRAP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!(
        "primecortex-bwrap-{}-{nanos}-{seq}",
        std::process::id()
    ))
}

/// Build the [`SandboxOutput`] for one finished bwrap run
/// (label + timeout wording live here so both are unit-tested
/// without a real `bwrap` binary).
fn bwrap_output(
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    timed_out: bool,
    timeout: Duration,
) -> SandboxOutput {
    SandboxOutput {
        stdout,
        stderr: if timed_out {
            format!("bwrap sandbox timed out after {}s", timeout.as_secs())
        } else {
            stderr
        },
        exit_code,
        timed_out,
        backend: "bwrap".to_owned(),
    }
}

async fn run_bwrap(workdir: &Path, command: &str, timeout: Duration) -> Result<SandboxOutput> {
    let Some(binary) = find_binary_on_path("bwrap") else {
        return Err(PrimeCortexError::Unsupported(
            "bwrap sandbox backend selected, but `bwrap` binary is not on PATH".into(),
        ));
    };
    let home_tmp = unique_bwrap_home_tmp();
    tokio::fs::create_dir_all(&home_tmp).await.map_err(|e| {
        PrimeCortexError::Tool(format!(
            "bwrap sandbox: create home tmp {}: {e}",
            home_tmp.display()
        ))
    })?;
    let argv = SandboxBackend::bwrap_argv(workdir, command, &home_tmp);
    let mut cmd = tokio::process::Command::new(&binary);
    cmd.args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let capped = proc::run_capped(cmd, proc::CapConfig::new(timeout)).await;
    let _ = tokio::fs::remove_dir_all(&home_tmp).await;
    match capped {
        Ok(capped) => Ok(bwrap_output(
            String::from_utf8_lossy(&capped.stdout).into_owned(),
            String::from_utf8_lossy(&capped.stderr).into_owned(),
            capped.status.code(),
            capped.timed_out,
            timeout,
        )),
        Err(proc::ProcError::Spawn(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            Err(PrimeCortexError::Unsupported(
                "bwrap sandbox backend selected, but `bwrap` binary is not on PATH".into(),
            ))
        }
        Err(proc::ProcError::Spawn(e)) => Err(PrimeCortexError::Tool(format!(
            "bwrap sandbox spawn failed: {e}"
        ))),
        Err(proc::ProcError::Wait(e)) => {
            Err(PrimeCortexError::Tool(format!("bwrap sandbox failed: {e}")))
        }
    }
}

async fn run_remote_http(
    base_url: &str,
    token: Option<&str>,
    workdir: &Path,
    command: &str,
    timeout: Duration,
) -> Result<SandboxOutput> {
    // Re-validate here too: the enum can be constructed directly,
    // bypassing from_env, and must never send the bearer over plain
    // http to a non-loopback host.
    validate_remote_url(base_url)?;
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
        let body = String::from_utf8_lossy(
            &read_body_capped(resp, MAX_REMOTE_SANDBOX_BODY_BYTES, "remote sandbox").await?,
        )
        .into_owned();
        return Err(PrimeCortexError::Tool(format!(
            "remote sandbox HTTP {code}: {body}"
        )));
    }
    let body_bytes =
        read_body_capped(resp, MAX_REMOTE_SANDBOX_BODY_BYTES, "remote sandbox").await?;
    let body: serde_json::Value = serde_json::from_slice(&body_bytes)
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
        let argv = SandboxBackend::docker_argv(
            "alpine:3.20",
            Path::new("/tmp/ws"),
            "echo hi",
            Path::new("/tmp/pc-run.cid"),
        );
        assert!(argv.contains(&"--network=none".to_owned()));
        assert!(argv.contains(&"--read-only".to_owned()));
        assert!(argv.contains(&"/tmp/ws:/workspace:rw".to_owned()));
        // --cidfile <path> directly after --rm, so a timeout can
        // docker-kill the exact container.
        let cid_pos = argv
            .iter()
            .position(|a| a == "--cidfile")
            .expect("cidfile flag");
        assert_eq!(argv[cid_pos + 1], "/tmp/pc-run.cid");
        assert_eq!(argv[1], "--rm");
        assert_eq!(argv.last().map(String::as_str), Some("echo hi"));
    }

    #[test]
    fn remote_url_requires_https_except_loopback() {
        assert!(validate_remote_url("https://sandbox.example.com").is_ok());
        assert!(validate_remote_url("https://sandbox.example.com:8443").is_ok());
        assert!(validate_remote_url("http://127.0.0.1:9000").is_ok());
        assert!(validate_remote_url("http://localhost:9000").is_ok());
        assert!(validate_remote_url("http://[::1]:9000").is_ok());
        let plain = validate_remote_url("http://sandbox.example.com")
            .expect_err("plain http to a remote host must be refused");
        assert!(
            matches!(plain, PrimeCortexError::Unsupported(_)),
            "{plain:?}"
        );
        assert!(format!("{plain}").contains("https"), "{plain}");
        assert!(validate_remote_url("ftp://sandbox.example.com").is_err());
        assert!(validate_remote_url("not a url").is_err());
        // Lookalike hosts are not loopback.
        assert!(validate_remote_url("http://localhost.example.com").is_err());
        assert!(validate_remote_url("http://127.0.0.1.example.com").is_err());
    }

    #[test]
    fn bwrap_argv_binds_root_ro_workdir_rw_and_unshares_network() {
        let argv =
            SandboxBackend::bwrap_argv(Path::new("/tmp/ws"), "echo hi", Path::new("/tmp/pc-home"));
        // Root bound read-only first.
        assert_eq!(argv[0], "--ro-bind");
        assert_eq!(argv[1], "/");
        assert_eq!(argv[2], "/");
        // Workdir bound rw over the ro root (source == dest).
        let wd_pos = argv
            .iter()
            .position(|a| a == "/tmp/ws")
            .expect("workdir bound");
        assert_eq!(argv[wd_pos - 1], "--bind");
        assert_eq!(argv[wd_pos + 1], "/tmp/ws");
        // Network unshared, dies with parent, /dev + /proc present.
        assert!(argv.contains(&"--unshare-net".to_owned()));
        assert!(argv.contains(&"--die-with-parent".to_owned()));
        assert!(argv.contains(&"--dev".to_owned()));
        assert!(argv.contains(&"--proc".to_owned()));
        // Home tmp bound rw and exported as HOME.
        let home_pos = argv.iter().position(|a| a == "HOME").expect("HOME setenv");
        assert_eq!(argv[home_pos + 1], "/tmp/pc-home");
        // Payload is the trailing `sh -c <command>`.
        assert_eq!(argv[argv.len() - 3], "sh");
        assert_eq!(argv[argv.len() - 2], "-c");
        assert_eq!(argv.last().map(String::as_str), Some("echo hi"));
    }

    #[test]
    fn backend_value_parses_bwrap_local_and_rejects_unknown() {
        assert_eq!(
            SandboxBackend::backend_from_value("bwrap").expect("bwrap"),
            SandboxBackend::Bwrap
        );
        assert_eq!(
            SandboxBackend::backend_from_value("").expect("empty"),
            SandboxBackend::Local
        );
        assert_eq!(
            SandboxBackend::backend_from_value("local").expect("local"),
            SandboxBackend::Local
        );
        let err = SandboxBackend::backend_from_value("bogus").expect_err("unknown");
        assert!(matches!(err, PrimeCortexError::Unsupported(_)), "{err:?}");
        let text = format!("{err}");
        assert!(text.contains("bwrap"), "error names bwrap: {text}");
    }

    #[test]
    fn find_on_path_with_locates_existing_file_only() {
        let dir = std::env::temp_dir().join(format!(
            "pcx4-bwrap-path-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let fake = dir.join("bwrap");
        std::fs::write(&fake, "not a binary, just a probe file").expect("write fake");
        let path_var = std::env::join_paths([&dir]).expect("join paths");
        assert_eq!(
            find_on_path_with("bwrap", Some(path_var.as_os_str())),
            Some(fake.clone())
        );
        assert_eq!(
            find_on_path_with("bwrap-missing", Some(path_var.as_os_str())),
            None
        );
        assert_eq!(find_on_path_with("bwrap", None), None);
        assert_eq!(
            find_on_path_with(fake.to_str().expect("utf8"), None),
            Some(fake.clone())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bwrap_output_carries_bwrap_backend_label() {
        let out = bwrap_output(
            "hi".to_owned(),
            String::new(),
            Some(0),
            false,
            Duration::from_secs(5),
        );
        assert_eq!(out.backend, "bwrap");
        assert_eq!(out.stdout, "hi");
        assert_eq!(out.exit_code, Some(0));
        let timed = bwrap_output(
            String::new(),
            "ignored".to_owned(),
            None,
            true,
            Duration::from_secs(7),
        );
        assert_eq!(timed.backend, "bwrap");
        assert!(timed.stderr.contains("timed out"), "{}", timed.stderr);
    }

    #[tokio::test]
    async fn remote_backend_refuses_plain_http_before_sending() {
        let backend = SandboxBackend::RemoteHttp {
            url: "http://sandbox.example.com".to_owned(),
            token: Some("test-tok".into()),
        };
        let err = backend
            .execute("echo hi", Path::new("/tmp"), Duration::from_secs(5))
            .await
            .expect_err("plain http remote must be refused before any request");
        assert!(matches!(err, PrimeCortexError::Unsupported(_)), "{err:?}");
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

    #[test]
    fn bwrap_argv_masks_host_home_before_workspace_bind() {
        let argv = SandboxBackend::bwrap_argv_with_host_home(
            Path::new("/home/user/ws"),
            "echo hi",
            Path::new("/tmp/pc-home"),
            Some(Path::new("/home/user")),
        );
        let tmpfs_pos = argv
            .iter()
            .position(|a| a == "--tmpfs")
            .expect("home masked");
        assert_eq!(argv[tmpfs_pos + 1], "/home/user");
        let bind_pos = argv
            .iter()
            .position(|a| a == "/home/user/ws")
            .expect("workspace bound");
        assert!(
            tmpfs_pos < bind_pos,
            "mask must precede the workspace bind so a workspace under $HOME stays reachable"
        );
        // No host home (or root) -> nothing masked, argv shape kept.
        for home in [None, Some(Path::new("/"))] {
            let argv = SandboxBackend::bwrap_argv_with_host_home(
                Path::new("/tmp/ws"),
                "echo hi",
                Path::new("/tmp/pc-home"),
                home,
            );
            assert!(!argv.contains(&"--tmpfs".to_owned()), "got: {argv:?}");
        }
    }

    #[tokio::test]
    async fn remote_sandbox_refuses_oversized_response_body() {
        let app = Router::new().route("/exec", post(|| async { "x".repeat(17 * 1024 * 1024) }));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let err = run_remote_http(
            &format!("http://{addr}"),
            None,
            Path::new("/tmp"),
            "echo hi",
            Duration::from_secs(10),
        )
        .await
        .expect_err("over-cap remote body must be refused");
        assert!(
            err.to_string().contains("cap"),
            "refusal must name the cap, got: {err}"
        );
    }
}
