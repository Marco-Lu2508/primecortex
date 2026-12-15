//! Git-worktree isolation for wave children (T17 item 5).
//!
//! A child task asking for [`crate::wave::IsolationMode::Worktree`]
//! runs in its own linked worktree at
//! `<repo>/.primecortex/worktrees/<label>-<6 hex>`, created with
//! `git worktree add` (argv `Command`, never a shell string) at a
//! detached `HEAD`. The parent tree is untouched by the child's
//! writes; a clean, completed child has its worktree removed again,
//! a dirty or failed child keeps it and reports the path (see
//! `wave.rs`). "Clean" for removal (`remove_worktree` without
//! force) means porcelain-clean AND the detached `HEAD` unmoved
//! AND no ignored files present (CLI-27): a child that commits on
//! the detached HEAD is porcelain-clean but its commits would be
//! orphaned by removal, and ignored files (its own `.env`, say)
//! would be deleted with the tree.
//!
//! The label is reduced to `[a-z0-9-]` by [`sanitize_label`]: a
//! label comes from task definitions, and it must never be able to
//! escape the worktrees directory (`../`, separators, or shell
//! metacharacters play no role once the charset is closed).

use primecortex_types::{PrimeCortexError, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Directory (inside the repo) holding child worktrees.
pub const WORKTREES_DIR: &str = ".primecortex/worktrees";

/// Reduce `label` to the `[a-z0-9-]` charset: ASCII letters are
/// lowercased, digits and `-` kept, `_`/spaces/other separators
/// become `-`, everything else is dropped, runs of `-` collapse and
/// edges are trimmed. An empty result falls back to `"child"`.
#[must_use]
pub fn sanitize_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len().min(48));
    for ch in label.chars() {
        let mapped: Option<char> = match ch {
            'a'..='z' | '0'..='9' | '-' => Some(ch),
            'A'..='Z' => Some(ch.to_ascii_lowercase()),
            '_' | ' ' | '.' | '/' | '\\' => Some('-'),
            _ => None,
        };
        if let Some(c) = mapped {
            if c == '-' && (out.is_empty() || out.ends_with('-')) {
                continue;
            }
            out.push(c);
            if out.len() >= 48 {
                break;
            }
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "child".to_owned()
    } else {
        out
    }
}

/// The `<repo>/.primecortex/worktrees` directory.
#[must_use]
pub fn worktrees_root(repo: &Path) -> PathBuf {
    repo.join(WORKTREES_DIR)
}

fn run_git(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| PrimeCortexError::Storage(format!("run git: {e}")))
}

fn git_err(what: &str, output: &std::process::Output) -> PrimeCortexError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    PrimeCortexError::Storage(format!("{what} failed: {}", stderr.trim()))
}

/// Create a linked worktree for `label` under
/// `<repo>/.primecortex/worktrees/<label>-<6 hex>` at detached
/// `HEAD`. Returns the worktree path.
pub fn create_worktree(repo: &Path, label: &str) -> Result<PathBuf> {
    let suffix: String = uuid::Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(6)
        .collect();
    let path = worktrees_root(repo).join(format!("{}-{suffix}", sanitize_label(label)));
    // Creating `.primecortex/worktrees/` must not dirty the repo:
    // exclude it in info/exclude once (T25 item 6, best effort).
    let _ = primecortex_core::checkpoint::ensure_primecortex_excluded(repo);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| PrimeCortexError::Storage(format!("create {}: {e}", parent.display())))?;
    }
    let path_str = path.to_string_lossy().into_owned();
    let output = run_git(repo, &["worktree", "add", &path_str, "HEAD"])?;
    if !output.status.success() {
        return Err(git_err("git worktree add", &output));
    }
    Ok(path)
}

/// Whether the worktree at `path` has no uncommitted changes
/// (`git status --porcelain` is empty).
pub fn is_clean(path: &Path) -> Result<bool> {
    let output = run_git(path, &["status", "--porcelain"])?;
    if !output.status.success() {
        return Err(git_err("git status", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

/// Current `HEAD` sha at `path`, or `None` when it cannot be
/// resolved (e.g. an unborn branch in a fresh repo).
fn head_sha(path: &Path) -> Result<Option<String>> {
    let output = run_git(path, &["rev-parse", "--verify", "HEAD"])?;
    if !output.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(if sha.is_empty() { None } else { Some(sha) })
}

/// Whether the worktree's `HEAD` moved away from where `create`
/// left it (CLI-27): the child committed on the detached `HEAD`.
/// Detected without recorded state: the worktree `HEAD` counts as
/// moved unless it is the repo `HEAD` or an ancestor of it (the
/// repo simply advanced past the worktree's base without the
/// child committing). Commits made by the child — on top of the
/// base, or diverged from a repo that also advanced — are never
/// an ancestor of the repo `HEAD`, so they read as moved.
pub fn head_moved(repo: &Path, worktree: &Path) -> Result<bool> {
    let (Some(wt_head), Some(repo_head)) = (head_sha(worktree)?, head_sha(repo)?) else {
        return Ok(false);
    };
    if wt_head == repo_head {
        return Ok(false);
    }
    let output = run_git(repo, &["merge-base", "--is-ancestor", &wt_head, &repo_head])?;
    Ok(!output.status.success())
}

/// Whether ignored files are present in the worktree (CLI-27).
/// `git status --porcelain` alone never shows them, so a plain
/// "clean" tree can still hold child-created files (e.g. its own
/// `.env`) that removal would delete. A fresh linked worktree
/// starts without ignored files, so any present were the child's.
pub fn has_ignored_files(path: &Path) -> Result<bool> {
    let output = run_git(path, &["status", "--porcelain", "--ignored=traditional"])?;
    if !output.status.success() {
        return Err(git_err("git status --ignored", &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.starts_with("!!")))
}

/// Remove the worktree at `path`. Refuses a dirty worktree unless
/// `force` is set (then `git worktree remove --force` decides);
/// without force it also refuses a moved detached `HEAD`
/// (CLI-27: removal would orphan the child's commits) and a tree
/// holding ignored files (removal would delete them).
pub fn remove_worktree(repo: &Path, path: &Path, force: bool) -> Result<()> {
    if !force && !is_clean(path)? {
        return Err(PrimeCortexError::InvalidInput(format!(
            "worktree {} is dirty; refusing to remove without force",
            path.display()
        )));
    }
    if !force && head_moved(repo, path)? {
        return Err(PrimeCortexError::InvalidInput(format!(
            "worktree {} HEAD moved (commits on the detached HEAD would be \
             orphaned by removal); refusing to remove without force",
            path.display()
        )));
    }
    if !force && has_ignored_files(path)? {
        return Err(PrimeCortexError::InvalidInput(format!(
            "worktree {} contains ignored files; refusing to remove without force",
            path.display()
        )));
    }
    let path_str = path.to_string_lossy().into_owned();
    let mut args: Vec<&str> = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path_str);
    let output = run_git(repo, &args)?;
    if !output.status.success() {
        return Err(git_err("git worktree remove", &output));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .arg("-c")
            .arg("user.name=PrimeCortex Tests")
            .arg("-c")
            .arg("user.email=tests@example.invalid")
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} must succeed");
    }

    /// Temp repo with one committed file (identity is passed per
    /// command via `-c`, never stored in config).
    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-t17b-worktree-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir repo");
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("seed.txt"), "seed\n").expect("seed file");
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "seed"]);
        dir
    }

    #[test]
    fn sanitize_label_closes_the_charset() {
        assert_eq!(sanitize_label("Good_Child 1"), "good-child-1");
        assert_eq!(sanitize_label("../../etc/passwd"), "etc-passwd");
        assert_eq!(sanitize_label("a/b\\c:d;e|f`g$h"), "a-b-cdefgh");
        assert_eq!(sanitize_label(""), "child");
        assert_eq!(sanitize_label("!!!"), "child");
        assert_eq!(sanitize_label("--x--"), "x");
        for raw in [
            "../escape",
            "A B_C",
            "uni\u{130}code",
            "x".repeat(80).as_str(),
        ] {
            let clean = sanitize_label(raw);
            assert!(
                clean
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "label {raw:?} sanitized to {clean:?} outside [a-z0-9-]"
            );
            assert!(!clean.starts_with('-') && !clean.ends_with('-'));
        }
    }

    #[test]
    fn create_dirty_refusal_and_remove_roundtrip() {
        let repo = temp_repo("roundtrip");
        // A hostile label must land inside the worktrees root with a
        // closed-charset basename (this is the test proven against a
        // temporarily removed sanitizer guard).
        let wt = create_worktree(&repo, "../../Escape/../EVIL LABEL!").expect("create");
        let root = worktrees_root(&repo);
        assert!(
            wt.starts_with(&root),
            "worktree {wt:?} must stay under {root:?}"
        );
        let name = wt.file_name().expect("name").to_string_lossy();
        let stem = name
            .strip_suffix(|c: char| c.is_ascii_hexdigit())
            .unwrap_or(&name);
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "basename {name:?} must be [a-z0-9-] only"
        );
        assert!(
            name.ends_with("evil-label") || stem.contains("evil-label"),
            "{name}"
        );
        assert!(wt.join("seed.txt").exists(), "worktree starts at HEAD");
        assert!(is_clean(&wt).expect("clean"));

        std::fs::write(wt.join("child.txt"), "made by child\n").expect("child write");
        assert!(!is_clean(&wt).expect("clean check"));
        assert!(
            remove_worktree(&repo, &wt, false).is_err(),
            "dirty worktree removal must refuse without force"
        );
        assert!(wt.exists(), "refused removal keeps the tree");
        remove_worktree(&repo, &wt, true).expect("forced remove");
        assert!(!wt.exists(), "forced removal drops the tree");
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn clean_worktree_removes_without_force() {
        let repo = temp_repo("clean");
        let wt = create_worktree(&repo, "tidy").expect("create");
        // T25 item 6: creating .primecortex/worktrees excludes it
        // in the repo's info/exclude exactly once.
        let exclude =
            std::fs::read_to_string(repo.join(".git/info/exclude")).expect("exclude file");
        assert_eq!(
            exclude
                .lines()
                .filter(|l| l.trim() == ".primecortex/")
                .count(),
            1,
            "exactly one exclude line: {exclude:?}"
        );
        assert!(!repo.join(".gitignore").exists());
        remove_worktree(&repo, &wt, false).expect("clean remove");
        assert!(!wt.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// CLI-27: a child that *commits* on the detached HEAD leaves a
    /// clean tree (`git status --porcelain` empty) but moving HEAD:
    /// removing the worktree would orphan that commit. Removal
    /// without force must refuse (same for ignored files).
    #[test]
    fn committed_detached_head_worktree_refuses_removal() {
        let repo = temp_repo("committed");
        let wt = create_worktree(&repo, "committer").expect("create");
        std::fs::write(wt.join("child.txt"), "committed work\n").expect("child write");
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "-q", "-m", "child work"]);
        assert!(
            is_clean(&wt).expect("clean check"),
            "precondition: committed child work leaves a clean tree"
        );
        assert!(
            head_moved(&repo, &wt).expect("head check"),
            "the child's commit moved the detached HEAD"
        );
        assert!(
            remove_worktree(&repo, &wt, false).is_err(),
            "moved detached HEAD must refuse removal without force"
        );
        assert!(wt.exists(), "refused removal keeps the committed work");
        // Forced removal still works (the caller owns that decision).
        remove_worktree(&repo, &wt, true).expect("forced remove");
        assert!(!wt.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// CLI-27 (ignored half): ignored files the child created are
    /// invisible to `git status --porcelain`, so their presence must
    /// also refuse a non-forced removal.
    #[test]
    fn worktree_with_ignored_files_refuses_removal() {
        let repo = temp_repo("ignored");
        // Exclude `secret.env` in the shared info/exclude so the
        // child's file is ignored (never a porcelain line).
        let wt = create_worktree(&repo, "ignorer").expect("create");
        let common = repo.join(".git/info/exclude");
        let mut exclude = std::fs::read_to_string(&common).expect("exclude");
        exclude.push_str("secret.env\n");
        std::fs::write(&common, exclude).expect("write exclude");
        std::fs::write(wt.join("secret.env"), "child-local\n").expect("ignored write");
        assert!(is_clean(&wt).expect("clean check"));
        assert!(
            has_ignored_files(&wt).expect("ignored check"),
            "the child's ignored file is present"
        );
        assert!(
            remove_worktree(&repo, &wt, false).is_err(),
            "ignored files present must refuse removal without force"
        );
        assert!(wt.exists());
        remove_worktree(&repo, &wt, true).expect("forced remove");
        assert!(!wt.exists());
        let _ = std::fs::remove_dir_all(&repo);
    }
}
