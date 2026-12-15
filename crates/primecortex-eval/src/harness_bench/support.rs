//! Workspace seeding, capped `command_exit0` evaluation and
//! fixture-page discovery for the harness runner (split out of
//! `runner.rs` to keep modules small).

use super::bank::HarnessTask;
use super::runner::COMMAND_CHECK_TIMEOUT_SECS;
use crate::scenario::{ArtifactCheck, CheckResult, TraceInfo, evaluate_check, safe_join};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static RUN_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn evaluate_checks(
    checks: &[ArtifactCheck],
    root: &Path,
    trace: &TraceInfo,
) -> Vec<CheckResult> {
    checks
        .iter()
        .map(|c| match c {
            ArtifactCheck::CommandExit0 { command, args } => {
                evaluate_command_capped(command, args, root)
            }
            other => evaluate_check(other, root, trace),
        })
        .collect()
}

/// `command_exit0` with the bank's 60s cap (the shared rig evaluator
/// applies no timeout; bench tasks must not hang a run forever).
fn evaluate_command_capped(command: &str, args: &[String], root: &Path) -> CheckResult {
    let label = ArtifactCheck::CommandExit0 {
        command: command.to_owned(),
        args: args.to_vec(),
    }
    .label();
    let mut child = match std::process::Command::new(command)
        .args(args)
        .current_dir(root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                label,
                passed: false,
                detail: format!("{command} spawn failed: {e}"),
            };
        }
    };
    let deadline = Instant::now() + Duration::from_secs(COMMAND_CHECK_TIMEOUT_SECS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return CheckResult {
                    label,
                    passed: status.success(),
                    detail: format!("{command} exited {:?}", status.code()),
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CheckResult {
                        label,
                        passed: false,
                        detail: format!("{command} exceeded {}s cap", COMMAND_CHECK_TIMEOUT_SECS),
                    };
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return CheckResult {
                    label,
                    passed: false,
                    detail: format!("{command} wait failed: {e}"),
                };
            }
        }
    }
}

pub(crate) fn first_html_rel(seed: &Path) -> Option<String> {
    fn walk(dir: &Path, base: &Path) -> Option<String> {
        let mut names: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(dir).ok()? {
            let Ok(entry) = entry else { continue };
            names.push(entry.path());
        }
        names.sort();
        // Files first at this level, then subdirs (breadth-ish):
        // fixtures are flat in v1, so this is just determinism.
        for p in &names {
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e == "html" || e == "htm")
            {
                return p
                    .strip_prefix(base)
                    .ok()
                    .map(|r| r.to_string_lossy().replace('\\', "/"));
            }
        }
        for p in &names {
            if p.is_dir()
                && let Some(found) = walk(p, base)
            {
                return Some(found);
            }
        }
        None
    }
    if seed.is_file() {
        return Some(
            seed.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "index.html".to_owned()),
        );
    }
    walk(seed, seed)
}

pub(crate) fn make_workspace(task: &HarnessTask) -> Option<PathBuf> {
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "pc-harness-bench-{}-{seq}-{}",
        std::process::id(),
        task.id
    ));
    std::fs::create_dir_all(&root).ok()?;
    copy_seed(&task.seed_path, &root)?;
    root.canonicalize().ok().or(Some(root))
}

fn copy_seed(seed: &Path, root: &Path) -> Option<()> {
    if seed.is_file() {
        let name = seed.file_name()?;
        std::fs::copy(seed, root.join(name)).ok()?;
        return Some(());
    }
    fn walk(src_dir: &Path, base: &Path, root: &Path) -> Option<()> {
        for entry in std::fs::read_dir(src_dir).ok()? {
            let entry = entry.ok()?;
            let path = entry.path();
            let rel = path.strip_prefix(base).ok()?;
            // Reuse the rig-v2 escape rule for every copied name.
            let dest = safe_join(root, &rel.to_string_lossy())?;
            if path.is_dir() {
                std::fs::create_dir_all(&dest).ok()?;
                walk(&path, base, root)?;
            } else {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).ok()?;
                }
                std::fs::copy(&path, &dest).ok()?;
            }
        }
        Some(())
    }
    walk(seed, seed, root)
}
