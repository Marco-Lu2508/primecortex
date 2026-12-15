//! Neutral task-bank loader (`bench/taskbank/bank.toml`, T18).
//!
//! The TOML check vocabulary deliberately mirrors the rig-v2
//! [`ArtifactCheck`] structs one-to-one (same type names, same path
//! safety via [`safe_join`]) — there is no second check language.
//! Validation fails closed: every task's prompt file and seed must
//! exist, ids must be unique `[a-z0-9-]`, and every check path must
//! be workspace-relative with no `..` escape.

use crate::scenario::{ArtifactCheck, safe_join};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Task kind in the neutral bank.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// File-artifact task scored from the post-run workspace.
    Artifact,
    /// Browser task over a loopback fixture server (`seed/` HTML).
    Browser,
    /// Shell/research task (seed + artifact/`command_exit0` checks).
    Shell,
}

impl TaskKind {
    /// Stable wire label (`artifact` | `browser` | `shell`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::Browser => "browser",
            Self::Shell => "shell",
        }
    }

    /// Parse a wire label.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "artifact" => Some(Self::Artifact),
            "browser" => Some(Self::Browser),
            "shell" => Some(Self::Shell),
            _ => None,
        }
    }
}

/// One validated bank task.
#[derive(Debug, Clone)]
pub struct HarnessTask {
    /// Stable task id (`[a-z0-9-]`).
    pub id: String,
    /// Task kind.
    pub kind: TaskKind,
    /// Prompt file path relative to the bank directory.
    pub prompt_rel: String,
    /// Seed path relative to the bank directory (dir or file).
    pub seed_rel: String,
    /// Site path relative to the bank directory (browser tasks:
    /// served by the fixture server, never copied into the
    /// workspace). Empty for non-browser tasks without `site`.
    pub site_rel: String,
    /// Absolute site path inside the bank (empty when unset).
    pub site_path: PathBuf,
    /// Absolute seed path inside the bank.
    pub seed_path: PathBuf,
    /// Loaded prompt text (browser prompts carry `__BENCH_URL__`,
    /// substituted by the runner).
    pub prompt_text: String,
    /// Per-turn timeout, seconds.
    pub timeout_secs: u64,
    /// Rig-v2 checks evaluated against the post-run workspace.
    pub checks: Vec<ArtifactCheck>,
}

/// A validated task bank.
#[derive(Debug, Clone)]
pub struct HarnessBank {
    /// Bank format version (supported: 1 and 2; the committed bank
    /// is version 2 since the `multi-file-output` check fix).
    pub version: u64,
    /// Bank name from `bank.toml`.
    pub name: String,
    /// Bank directory the tasks were loaded from.
    pub root: PathBuf,
    /// Tasks in `bank.toml` order.
    pub tasks: Vec<HarnessTask>,
}

#[derive(Debug, Deserialize)]
struct BankToml {
    version: u64,
    name: String,
    tasks: Vec<TaskToml>,
}

#[derive(Debug, Deserialize)]
struct TaskToml {
    id: String,
    kind: String,
    prompt: String,
    seed: String,
    #[serde(default)]
    site: Option<String>,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default)]
    checks: Vec<CheckToml>,
}

fn default_timeout() -> u64 {
    300
}

#[derive(Debug, Deserialize)]
struct CheckToml {
    #[serde(rename = "type")]
    kind: String,
    path: Option<String>,
    text: Option<String>,
    needle: Option<String>,
    pattern: Option<String>,
    min_count: Option<usize>,
    max_count: Option<usize>,
    command: Option<String>,
    args: Option<Vec<String>>,
    prefix: Option<String>,
}

fn need_str(task: &str, idx: usize, field: &str, v: &Option<String>) -> Result<String, String> {
    v.clone()
        .ok_or_else(|| format!("task {task:?} check {idx}: missing {field}"))
}

fn check_rel_path(task: &str, idx: usize, rel: &str) -> Result<(), String> {
    // A throwaway absolute root makes safe_join judge the path alone:
    // absolute paths and `..` segments fail closed (rig-v2 rule).
    if safe_join(Path::new("/bank"), rel).is_none() {
        return Err(format!(
            "task {task:?} check {idx}: path {rel:?} escapes the workspace"
        ));
    }
    Ok(())
}

fn convert_check(task: &str, idx: usize, c: &CheckToml) -> Result<ArtifactCheck, String> {
    let path_field = |c: &CheckToml| -> Result<String, String> {
        let p = need_str(task, idx, "path", &c.path)?;
        check_rel_path(task, idx, &p)?;
        Ok(p)
    };
    match c.kind.as_str() {
        "file_exists" => Ok(ArtifactCheck::FileExists {
            path: path_field(c)?,
        }),
        "file_not_exists" => Ok(ArtifactCheck::FileNotExists {
            path: path_field(c)?,
        }),
        "file_contains" => Ok(ArtifactCheck::FileContains {
            path: path_field(c)?,
            needle: c
                .text
                .clone()
                .or_else(|| c.needle.clone())
                .ok_or_else(|| format!("task {task:?} check {idx}: missing text"))?,
        }),
        "file_not_contains" => Ok(ArtifactCheck::FileNotContains {
            path: path_field(c)?,
            needle: c
                .text
                .clone()
                .or_else(|| c.needle.clone())
                .ok_or_else(|| format!("task {task:?} check {idx}: missing text"))?,
        }),
        "glob_matches" => {
            let pattern = need_str(task, idx, "pattern", &c.pattern)?;
            if Path::new(&pattern).is_absolute() || pattern.split('/').any(|seg| seg == "..") {
                return Err(format!(
                    "task {task:?} check {idx}: glob pattern {pattern:?} escapes the workspace"
                ));
            }
            Ok(ArtifactCheck::GlobMatches {
                pattern,
                min_count: c.min_count.unwrap_or(1),
                max_count: c.max_count,
            })
        }
        "command_exit0" => {
            let command = need_str(task, idx, "command", &c.command)?;
            if command.trim().is_empty() {
                return Err(format!("task {task:?} check {idx}: empty command"));
            }
            let args = c.args.clone().unwrap_or_default();
            for a in &args {
                if a.starts_with('/') || a.split('/').any(|seg| seg == "..") {
                    return Err(format!(
                        "task {task:?} check {idx}: command arg {a:?} escapes the workspace"
                    ));
                }
            }
            Ok(ArtifactCheck::CommandExit0 { command, args })
        }
        "trace_tool_error_seen" => Ok(ArtifactCheck::TraceToolErrorSeen),
        "trace_loop_detected" => Ok(ArtifactCheck::TraceLoopDetected),
        "tool_used" => {
            let prefix = need_str(task, idx, "prefix", &c.prefix)?;
            if prefix.is_empty() {
                return Err(format!("task {task:?} check {idx}: empty tool_used prefix"));
            }
            Ok(ArtifactCheck::ToolUsed { prefix })
        }
        other => Err(format!(
            "task {task:?} check {idx}: unknown check type {other:?}"
        )),
    }
}

/// Load and validate the bank rooted at `dir` (`<dir>/bank.toml`).
///
/// # Errors
/// Returns a `String` naming the offending task/check on any
/// validation failure (missing prompt/seed, duplicate or malformed
/// id, escaping path, unknown kind/check type).
pub fn load_bank(dir: &Path) -> Result<HarnessBank, String> {
    let toml_path = dir.join("bank.toml");
    let text = std::fs::read_to_string(&toml_path)
        .map_err(|e| format!("bank.toml unreadable at {}: {e}", toml_path.display()))?;
    let parsed: BankToml = toml::from_str(&text)
        .map_err(|e| format!("bank.toml at {} is invalid: {e}", toml_path.display()))?;
    if parsed.version != 1 && parsed.version != 2 {
        return Err(format!(
            "bank.toml: unsupported version {} (expected 1 or 2)",
            parsed.version
        ));
    }
    if parsed.tasks.is_empty() {
        return Err("bank.toml: no tasks".to_owned());
    }
    let mut seen: Vec<String> = Vec::new();
    let mut tasks = Vec::new();
    for t in &parsed.tasks {
        if t.id.is_empty()
            || !t
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(format!("bank.toml: task id {:?} must be [a-z0-9-]", t.id));
        }
        if seen.contains(&t.id) {
            return Err(format!("bank.toml: duplicate task id {:?}", t.id));
        }
        seen.push(t.id.clone());
        let Some(kind) = TaskKind::parse(&t.kind) else {
            return Err(format!(
                "task {:?}: unknown kind {:?} (artifact|browser|shell)",
                t.id, t.kind
            ));
        };
        if t.timeout_secs == 0 {
            return Err(format!("task {:?}: timeout_secs must be > 0", t.id));
        }
        let prompt_path = safe_join(dir, &t.prompt).ok_or_else(|| {
            format!(
                "task {:?}: prompt path {:?} escapes the bank",
                t.id, t.prompt
            )
        })?;
        let prompt_text = std::fs::read_to_string(&prompt_path)
            .map_err(|e| format!("task {:?}: prompt {:?} unreadable: {e}", t.id, t.prompt))?;
        let seed_path = safe_join(dir, &t.seed)
            .ok_or_else(|| format!("task {:?}: seed path {:?} escapes the bank", t.id, t.seed))?;
        if !seed_path.exists() {
            return Err(format!("task {:?}: seed {:?} does not exist", t.id, t.seed));
        }
        let site_path = match &t.site {
            Some(site) => {
                let p = safe_join(dir, site).ok_or_else(|| {
                    format!("task {:?}: site path {site:?} escapes the bank", t.id)
                })?;
                if !p.is_dir() {
                    return Err(format!(
                        "task {:?}: site {:?} does not exist or is not a directory",
                        t.id, site
                    ));
                }
                p
            }
            None => PathBuf::new(),
        };
        if kind == TaskKind::Browser {
            // Browser tasks must actually require a browser (T25
            // add-on): the page is served from site/ and never
            // copied into the workspace, so the seed must not
            // contain the page (or any .html) at all.
            if t.site.is_none() {
                return Err(format!(
                    "task {:?}: browser task requires a `site` dir (served, never seeded)",
                    t.id
                ));
            }
            if seed_contains_html(&seed_path) {
                return Err(format!(
                    "task {:?}: browser task seed must contain no .html \
                     (the page lives in site/ and is served, never copied)",
                    t.id
                ));
            }
        }
        let mut checks = Vec::new();
        for (idx, c) in t.checks.iter().enumerate() {
            checks.push(convert_check(&t.id, idx, c)?);
        }
        tasks.push(HarnessTask {
            id: t.id.clone(),
            kind,
            prompt_rel: t.prompt.clone(),
            seed_rel: t.seed.clone(),
            site_rel: t.site.clone().unwrap_or_default(),
            site_path: site_path.clone(),
            seed_path,
            prompt_text,
            timeout_secs: t.timeout_secs,
            checks,
        });
    }
    Ok(HarnessBank {
        version: parsed.version,
        name: parsed.name,
        root: dir.to_path_buf(),
        tasks,
    })
}

/// True when `seed` is, or recursively contains, an `.html`/`.htm`
/// file. Browser-task validation uses it to guarantee the served
/// page never also sits in the agent workspace.
fn seed_contains_html(seed: &Path) -> bool {
    fn is_html(p: &Path) -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
    }
    if seed.is_file() {
        return is_html(seed);
    }
    let Ok(entries) = std::fs::read_dir(seed) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        p.is_dir() && !e.file_type().is_ok_and(|t| t.is_symlink()) && seed_contains_html(&p)
            || p.is_file() && is_html(&p)
    })
}
