//! Agent catalog: which ACP agents exist on this machine, probed
//! honestly (binary presence + `initialize` handshake when asked).
//!
//! The catalog answers two questions without ever faking support:
//! - *Is the agent installed?* (binary found on `PATH` or at an
//!   explicit probe path — checked on disk, never assumed.)
//! - *Does it speak ACP?* (optional live `initialize` round-trip
//!   over stdio; only attempted when the binary exists).
//!
//! Delegation ([`super::delegation`]) builds on this: a mention of
//! an agent that is not installed is reported as such, never
//! silently rerouted to a different engine.

use primecortex_types::{PrimeCortexError, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Env var naming the orchestrator's own `primecortex` binary
/// override (wins over `PATH` lookup for the self entry).
pub const PRIMECORTEX_BIN_ENV: &str = "PRIMECORTEX_BIN";

/// One ACP agent known to the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentEntry {
    /// Stable catalog id (mention handle), e.g. `primecortex`.
    pub id: String,
    /// Human label.
    pub label: String,
    /// How the agent is launched (binary + args before any prompt).
    pub launch: AgentLaunch,
    /// Where the binary was found, when installed.
    pub found_path: Option<String>,
    /// Live ACP `initialize` verdict, when probed.
    pub acp_probe: Option<AcpProbe>,
}

impl AgentEntry {
    /// Whether the agent binary exists on this machine.
    #[must_use]
    pub fn installed(&self) -> bool {
        self.found_path.is_some()
    }

    /// JSON shape for the web UI / CLI.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "label": self.label,
            "installed": self.installed(),
            "path": self.found_path,
            "acp": self.acp_probe.as_ref().map(|p| p.to_json()),
            "launch": {
                "binary": self.launch.binary,
                "args": self.launch.args,
            },
        })
    }
}

/// How to spawn one catalog agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLaunch {
    /// Binary name or path.
    pub binary: String,
    /// Leading arguments (e.g. `acp` for PrimeCortex itself).
    pub args: Vec<String>,
}

/// Result of a live ACP `initialize` probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpProbe {
    /// The agent answered `initialize` (protocol version recorded).
    Ready {
        /// Protocol version string from the agent, when numeric.
        protocol_version: Option<i64>,
    },
    /// The binary exists but did not answer as ACP within the bound.
    NotAcp(String),
}

impl AcpProbe {
    /// JSON shape.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Ready { protocol_version } => serde_json::json!({
                "ready": true,
                "protocol_version": protocol_version,
            }),
            Self::NotAcp(reason) => serde_json::json!({
                "ready": false,
                "reason": reason,
            }),
        }
    }

    /// Whether the probe proved ACP readiness.
    #[must_use]
    pub const fn ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Default catalog candidates probed on this machine. Entries are
/// only *candidates*: `installed` reflects what is actually found.
const CATALOG_CANDIDATES: &[(&str, &str, &str, &[&str])] = &[
    // (id, label, binary, args)
    ("primecortex", "PrimeCortex (self)", "primecortex", &["acp"]),
    ("hermes", "Hermes Agent", "hermes", &["acp"]),
    ("codex", "Muse (ACP)", "codex", &["acp"]),
    ("claude-code", "Claude Code (ACP)", "claude", &["acp"]),
];

/// Find an executable named `name` on `path_var`.
fn find_on_path_in(name: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&candidate)
                    && meta.permissions().mode() & 0o111 != 0
                {
                    return Some(candidate);
                }
                continue;
            }
            #[cfg(not(unix))]
            {
                return Some(candidate);
            }
        }
    }
    None
}

/// Probe the catalog against an injected `PATH` (tests never mutate
/// the process-global `PATH`, which parallel test binaries rely on).
#[must_use]
pub fn probe_catalog_with(path_var: Option<&str>) -> Vec<AgentEntry> {
    CATALOG_CANDIDATES
        .iter()
        .map(|(id, label, binary, args)| {
            let found = if *id == "primecortex" {
                env_explicit(PRIMECORTEX_BIN_ENV)
                    .filter(|p| Path::new(p).is_file())
                    .map(PathBuf::from)
                    .or_else(|| path_var.and_then(|p| find_on_path_in(binary, p.as_ref())))
            } else {
                path_var.and_then(|p| find_on_path_in(binary, p.as_ref()))
            };
            AgentEntry {
                id: (*id).to_owned(),
                label: (*label).to_owned(),
                launch: AgentLaunch {
                    binary: (*binary).to_owned(),
                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                },
                found_path: found.map(|p| p.to_string_lossy().into_owned()),
                acp_probe: None,
            }
        })
        .collect()
}

/// Probe the real machine (`PRIMECORTEX_BIN` override + `PATH`).
#[must_use]
pub fn probe_catalog() -> Vec<AgentEntry> {
    probe_catalog_with(std::env::var("PATH").ok().as_deref())
}

/// Live-probe one installed entry with an ACP `initialize`
/// round-trip over stdio. Uninstalled entries are returned
/// unchanged (probing them would be a fake). Bounded by `timeout`.
pub async fn probe_acp(entry: &AgentEntry, timeout: Duration) -> AgentEntry {
    let mut entry = entry.clone();
    let Some(path) = entry.found_path.clone() else {
        return entry;
    };
    entry.acp_probe = Some(run_initialize_probe(&path, &entry.launch.args, timeout).await);
    entry
}

/// One bounded `initialize` handshake against a candidate binary.
async fn run_initialize_probe(path: &str, args: &[String], timeout: Duration) -> AcpProbe {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let mut cmd = tokio::process::Command::new(path);
    cmd.args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return AcpProbe::NotAcp(format!("spawn failed: {e}")),
    };
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion": 1},
    })
    .to_string();
    let probe = async {
        if let Some(mut stdin) = child.stdin.take() {
            if stdin
                .write_all(format!("{request}\n").as_bytes())
                .await
                .is_err()
            {
                return AcpProbe::NotAcp("could not write initialize request".to_owned());
            }
            let _ = stdin.flush().await;
        }
        let Some(stdout) = child.stdout.take() else {
            return AcpProbe::NotAcp("no stdout pipe".to_owned());
        };
        let mut lines = BufReader::new(stdout).lines();
        match tokio::time::timeout(timeout, lines.next_line()).await {
            Ok(Ok(Some(line))) => match serde_json::from_str::<serde_json::Value>(&line) {
                Ok(v) if v.get("result").is_some() => AcpProbe::Ready {
                    protocol_version: v
                        .pointer("/result/protocolVersion")
                        .and_then(serde_json::Value::as_i64),
                },
                Ok(v) => AcpProbe::NotAcp(format!(
                    "unexpected reply shape: {}",
                    truncate(&v.to_string(), 200)
                )),
                Err(e) => AcpProbe::NotAcp(format!("non-JSON reply: {e}")),
            },
            Ok(Ok(None)) => AcpProbe::NotAcp("agent closed stdout without replying".to_owned()),
            Ok(Err(e)) => AcpProbe::NotAcp(format!("read failed: {e}")),
            Err(_) => AcpProbe::NotAcp(format!(
                "no initialize reply within {} ms",
                timeout.as_millis()
            )),
        }
    }
    .await;
    let _ = child.kill().await;
    let _ = child.wait().await;
    probe
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>())
    }
}

fn env_explicit(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Look one catalog entry up by mention id.
#[must_use]
pub fn catalog_entry<'a>(catalog: &'a [AgentEntry], id: &str) -> Option<&'a AgentEntry> {
    catalog.iter().find(|e| e.id == id)
}

/// Honest error for a mention of an uninstalled agent.
#[must_use]
pub fn not_installed_error(entry: &AgentEntry) -> PrimeCortexError {
    PrimeCortexError::Unsupported(format!(
        "agent {:?} is not installed on this machine (looked for binary {:?} on PATH{}); \
         delegation needs a real ACP agent binary — install it or mention primecortex",
        entry.id,
        entry.launch.binary,
        if entry.id == "primecortex" {
            format!(" / ${PRIMECORTEX_BIN_ENV}")
        } else {
            String::new()
        }
    ))
}

/// `Result` alias convenience for catalog lookups.
pub type CatalogResult<T> = Result<T>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_probe_with_empty_path_finds_nothing() {
        let catalog = probe_catalog_with(Some(""));
        assert!(!catalog.is_empty());
        assert!(catalog.iter().all(|e| !e.installed()));
        assert!(catalog.iter().all(|e| e.acp_probe.is_none()));
        let pc = catalog_entry(&catalog, "primecortex").expect("self entry");
        let err = not_installed_error(pc);
        assert!(
            matches!(err, PrimeCortexError::Unsupported(_)),
            "got: {err:?}"
        );
        assert!(format!("{err}").contains("not installed"), "got: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn catalog_probe_with_stub_dir_finds_stub() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "pc-catalog-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for name in ["primecortex", "hermes"] {
            let stub = dir.join(name);
            std::fs::write(&stub, "#!/bin/sh\nexit 0\n").expect("stub");
            let mut perms = std::fs::metadata(&stub).expect("meta").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&stub, perms).expect("chmod");
        }
        let catalog = probe_catalog_with(Some(dir.to_string_lossy().as_ref()));
        let pc = catalog_entry(&catalog, "primecortex").expect("self");
        assert!(pc.installed(), "stub primecortex must be found");
        assert_eq!(pc.launch.args, vec!["acp".to_owned()]);
        let hermes = catalog_entry(&catalog, "hermes").expect("hermes");
        assert!(hermes.installed());
        let codex = catalog_entry(&catalog, "codex").expect("codex");
        assert!(!codex.installed(), "no codex stub planted");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
