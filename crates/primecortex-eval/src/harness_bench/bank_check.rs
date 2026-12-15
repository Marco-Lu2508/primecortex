//! `bank.toml` check conversion for the neutral bank loader
//! (split out of `bank.rs`, T30): TOML check rows become rig-v2
//! [`ArtifactCheck`] values with the same path-safety rules, plus
//! the per-check `allow_in_prompt` exemption the answer-leak
//! validator consumes.

use crate::scenario::{ArtifactCheck, safe_join};
use serde::Deserialize;
use std::path::Path;

/// One `[[tasks.checks]]` row in `bank.toml`.
#[derive(Debug, Deserialize)]
pub(crate) struct CheckToml {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) path: Option<String>,
    pub(crate) text: Option<String>,
    pub(crate) needle: Option<String>,
    pub(crate) pattern: Option<String>,
    pub(crate) min_count: Option<usize>,
    pub(crate) max_count: Option<usize>,
    pub(crate) command: Option<String>,
    pub(crate) args: Option<Vec<String>>,
    pub(crate) prefix: Option<String>,
    /// Exempt this check's needle from the prompt answer-leak gate
    /// (instructional literals only: a required output phrase or a
    /// format word the prompt must name). Default false.
    #[serde(default)]
    pub(crate) allow_in_prompt: bool,
}

/// A converted check plus its leak-validator exemption needle
/// (`Some(needle)` when `allow_in_prompt = true` on a
/// `file_contains` check).
pub(crate) struct ConvertedCheck {
    /// The rig-v2 check.
    pub(crate) check: ArtifactCheck,
    /// Needle exempted from the prompt leak gate, if any.
    pub(crate) allowed_needle: Option<String>,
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

/// Convert one TOML check row. # Errors: missing fields, escaping
/// paths, or an unknown check type.
pub(crate) fn convert_check(
    task: &str,
    idx: usize,
    c: &CheckToml,
) -> Result<ConvertedCheck, String> {
    let path_field = |c: &CheckToml| -> Result<String, String> {
        let p = need_str(task, idx, "path", &c.path)?;
        check_rel_path(task, idx, &p)?;
        Ok(p)
    };
    let check = match c.kind.as_str() {
        "file_exists" => ArtifactCheck::FileExists {
            path: path_field(c)?,
        },
        "file_not_exists" => ArtifactCheck::FileNotExists {
            path: path_field(c)?,
        },
        "file_contains" => ArtifactCheck::FileContains {
            path: path_field(c)?,
            needle: c
                .text
                .clone()
                .or_else(|| c.needle.clone())
                .ok_or_else(|| format!("task {task:?} check {idx}: missing text"))?,
        },
        "file_not_contains" => ArtifactCheck::FileNotContains {
            path: path_field(c)?,
            needle: c
                .text
                .clone()
                .or_else(|| c.needle.clone())
                .ok_or_else(|| format!("task {task:?} check {idx}: missing text"))?,
        },
        "glob_matches" => {
            let pattern = need_str(task, idx, "pattern", &c.pattern)?;
            if Path::new(&pattern).is_absolute() || pattern.split('/').any(|seg| seg == "..") {
                return Err(format!(
                    "task {task:?} check {idx}: glob pattern {pattern:?} escapes the workspace"
                ));
            }
            ArtifactCheck::GlobMatches {
                pattern,
                min_count: c.min_count.unwrap_or(1),
                max_count: c.max_count,
            }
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
            ArtifactCheck::CommandExit0 { command, args }
        }
        "trace_tool_error_seen" => ArtifactCheck::TraceToolErrorSeen,
        "trace_loop_detected" => ArtifactCheck::TraceLoopDetected,
        "tool_used" => {
            let prefix = need_str(task, idx, "prefix", &c.prefix)?;
            if prefix.is_empty() {
                return Err(format!("task {task:?} check {idx}: empty tool_used prefix"));
            }
            ArtifactCheck::ToolUsed { prefix }
        }
        other => {
            return Err(format!(
                "task {task:?} check {idx}: unknown check type {other:?}"
            ));
        }
    };
    let allowed_needle = if c.allow_in_prompt {
        match &check {
            ArtifactCheck::FileContains { needle, .. } => Some(needle.clone()),
            _ => None,
        }
    } else {
        None
    };
    Ok(ConvertedCheck {
        check,
        allowed_needle,
    })
}
