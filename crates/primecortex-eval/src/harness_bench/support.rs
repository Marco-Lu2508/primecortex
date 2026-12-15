//! Workspace seeding, capped `command_exit0` evaluation and
//! fixture-page discovery for the harness runner (split out of
//! `runner.rs` to keep modules small).

use super::bank::HarnessTask;
use super::runner::COMMAND_CHECK_TIMEOUT_SECS;
use crate::scenario::{ArtifactCheck, CheckResult, TraceInfo, evaluate_check, safe_join};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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

/// Clone `checks`, substituting the per-seed confirmation-code
/// placeholder (`__BENCH_CODE__`, bank_validate) in
/// `file_contains` needles with the code derived from `seed`
/// (routes::confirmation_code — the exact value the fixture
/// server issued for this run).
pub(crate) fn substitute_seed_code(checks: &[ArtifactCheck], seed: u64) -> Vec<ArtifactCheck> {
    let code = super::routes::confirmation_code(seed);
    substitute_code(checks, &code)
}

/// Substitute an explicit issued code (PROV-23: the random code
/// the fixture server generated for this run) into `__BENCH_CODE__`
/// check needles.
pub(crate) fn substitute_code(checks: &[ArtifactCheck], code: &str) -> Vec<ArtifactCheck> {
    checks
        .iter()
        .map(|c| match c {
            ArtifactCheck::FileContains { path, needle } => ArtifactCheck::FileContains {
                path: path.clone(),
                needle: needle.replace(super::bank_validate::SEED_CODE_PLACEHOLDER, code),
            },
            other => other.clone(),
        })
        .collect()
}

/// Restore every pristine dir of `task` over the workspace (T30
/// code tasks): the destination tree is removed and replaced
/// byte-for-byte from the bank copy, so agent edits to tests or
/// harness scripts cannot reach the checks. Failures are silent
/// here by design — a missing pristine file then fails its check
/// honestly instead of passing.
pub(crate) fn restore_pristine(task: &HarnessTask, root: &Path) {
    for dir in &task.pristine {
        let Some(dest) = safe_join(root, &dir.rel) else {
            continue;
        };
        // PROV-13: if the agent replaced the pristine path with a
        // symlink, remove the LINK itself — following it (or
        // writing through it) would touch files outside the
        // workspace.
        if std::fs::symlink_metadata(&dest)
            .is_ok_and(|md| md.file_type().is_symlink())
        {
            let _ = std::fs::remove_file(&dest);
        } else {
            let _ = std::fs::remove_dir_all(&dest);
        }
        let _ = copy_tree(&dir.abs, &dest);
    }
}

/// Copy a directory tree (files only; symlinks are NEVER followed
/// or copied — PROV-13: a symlinked entry is skipped, so a loop
/// or an escape to the served site page cannot enter a workspace
/// or a scoring copy). Oversize regular files (>512 MiB) fail the
/// copy instead of filling the disk.
fn copy_tree(src: &Path, dest: &Path) -> Option<()> {
    std::fs::create_dir_all(dest).ok()?;
    for entry in std::fs::read_dir(src).ok()? {
        let entry = entry.ok()?;
        let file_type = entry.file_type().ok()?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let target = dest.join(&name);
        if file_type.is_dir() {
            copy_tree(&path, &target)?;
        } else if file_type.is_file() {
            if entry.metadata().ok()?.len() > 512 * 1024 * 1024 {
                return None;
            }
            std::fs::copy(&path, &target).ok()?;
        }
    }
    Some(())
}

/// Copy a whole workspace tree for `bench score` (the scoring
/// temp copy). `None` on any IO failure.
pub(crate) fn copy_workspace_tree(src: &Path, dest: &Path) -> Option<()> {
    copy_tree(src, dest)
}

/// `command_exit0` with the bank's cap — delegates to the shared
/// scenario evaluator (PROV-12: process-group kill, discarded
/// output) so every evaluator behaves identically.
fn evaluate_command_capped(command: &str, args: &[String], root: &Path) -> CheckResult {
    crate::scenario::evaluate_command_capped(
        command,
        args,
        root,
        Duration::from_secs(COMMAND_CHECK_TIMEOUT_SECS),
    )
}

pub(crate) fn first_html_rel(seed: &Path) -> Option<String> {
    fn walk(dir: &Path, base: &Path) -> Option<String> {
        let mut names: Vec<PathBuf> = Vec::new();
        for entry in std::fs::read_dir(dir).ok()? {
            let Ok(entry) = entry else { continue };
            // PROV-13: never walk/serve through symlinks.
            if entry.file_type().is_ok_and(|t| t.is_symlink()) {
                continue;
            }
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
    // PROV-14: fresh private dir with random suffix — never a
    // predictable pid/seq path a prior killed run could dirty.
    let root = crate::scenario::fresh_temp_dir(&format!(
        "pc-harness-bench-{}-{seq}-{}",
        std::process::id(),
        task.id
    ))?;
    if copy_seed(&task.seed_path, &root).is_none() {
        let _ = std::fs::remove_dir_all(&root);
        return None;
    }
    root.canonicalize().ok().or(Some(root))
}

fn copy_seed(seed: &Path, root: &Path) -> Option<()> {
    // PROV-13: a symlinked seed file is never copied (it could
    // leak the served browser page past the browser-only gate);
    // inside the walk, symlinked entries are skipped entirely.
    let seed_md = std::fs::symlink_metadata(seed).ok()?;
    if seed_md.file_type().is_symlink() {
        return None;
    }
    if seed_md.is_file() {
        let name = seed.file_name()?;
        std::fs::copy(seed, root.join(name)).ok()?;
        return Some(());
    }
    fn walk(src_dir: &Path, base: &Path, root: &Path) -> Option<()> {
        for entry in std::fs::read_dir(src_dir).ok()? {
            let entry = entry.ok()?;
            let file_type = entry.file_type().ok()?;
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            let rel = path.strip_prefix(base).ok()?;
            // Reuse the rig-v2 escape rule for every copied name.
            let dest = safe_join(root, &rel.to_string_lossy())?;
            if file_type.is_dir() {
                std::fs::create_dir_all(&dest).ok()?;
                walk(&path, base, root)?;
            } else if file_type.is_file() {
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
