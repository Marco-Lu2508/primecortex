//! Stamp the build-time git SHA into the binary (T28 bench
//! honesty): rows must name the code that was BUILT, not whatever
//! checkout happens to be the process cwd at run time. The build
//! script records `HEAD` at compile time as `PC_BUILD_GIT_SHA`;
//! the runtime falls back to cwd `HEAD` only when the build had
//! none (e.g. built from a tarball), and the row says which
//! source produced its `git_sha` (`git_src=build|cwd-head`).
//!
//! Rerun triggers watch the resolved git dir's `HEAD` (and
//! `packed-refs`) so a new commit in the same checkout rebuilds
//! the stamp instead of leaving a stale SHA in a cached binary.

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn watch(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
}

fn main() {
    if let Some(sha) = git(&["rev-parse", "HEAD"]) {
        println!("cargo:rustc-env=PC_BUILD_GIT_SHA={sha}");
    }
    match git(&["rev-parse", "--git-dir"]) {
        Some(git_dir) => {
            let dir = PathBuf::from(&git_dir);
            let dir = if dir.is_absolute() {
                dir
            } else {
                Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default()).join(dir)
            };
            watch(&dir.join("HEAD"));
            watch(&dir.join("packed-refs"));
            // Worktrees keep refs in the common dir; watching its
            // heads dir too makes a commit on this branch rebuild.
            if let Ok(common) = std::fs::read_to_string(dir.join("commondir")) {
                let common = PathBuf::from(common.trim());
                let common = if common.is_absolute() {
                    common
                } else {
                    dir.join(common)
                };
                watch(&common.join("refs").join("heads"));
            }
        }
        None => {
            // No git available: only this script's own edits rerun.
            println!("cargo:rerun-if-changed=build.rs");
        }
    }
}
