//! Pure-Rust content-addressed versioning engine ("Agent-Git") + optional
//! bridge to a real Git remote (GitHub / Gitea / GitLab / corporate Git) so
//! multiple isolated PrimeCortex containers share the same memory & skills.
//!
//! - Works 100 % standalone in pure Rust (zero `git` binary required) for local
//!   commits, snapshot history, line-level diffs, and point-in-time rollback.
//! - When a real Git remote URL is attached, `sync_with_git_remote` pulls
//!   teammate changes (`git pull --rebase --autostash`), re-indexes the pure-Rust
//!   vault DB, and pushes new commits cleanly.

use crate::db::{now_unix, sha256_hex, write_atomic};
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// One pure-Rust content-addressed commit in `.primecortex-vcs/commits/<sha>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultCommit {
    /// Commit SHA-256 hash.
    pub sha: String,
    /// Optional parent commit SHA.
    pub parent: Option<String>,
    /// Author / container instance name.
    pub author: String,
    /// Commit message.
    pub message: String,
    /// Unix timestamp (seconds).
    pub timestamp: i64,
    /// Map of relative file path -> blob SHA-256.
    pub tree: BTreeMap<String, String>,
}

/// Summary of a diff between two vault trees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultDiff {
    pub added: Vec<String>,
    pub modified: Vec<String>,
    pub removed: Vec<String>,
}

/// Result of syncing a shared vault with a real Git remote.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitSyncReport {
    pub pulled: bool,
    pub pushed: bool,
    pub branch: String,
    pub detail: String,
}

/// Whether `s` is a commit/blob id: exactly 64 lowercase hex chars.
#[must_use]
pub fn is_valid_object_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validate one commit-tree path and return it as a relative path.
///
/// Rejects empty paths, absolute paths, backslashes, drive prefixes,
/// and any empty/`.`/`..` component — a stored commit must never be
/// able to point outside the vault root.
pub fn validate_tree_path(rel: &str) -> Result<PathBuf> {
    let invalid = |why: &str| {
        PrimeCortexError::InvalidInput(format!("invalid vault tree path {rel:?}: {why}"))
    };
    if rel.is_empty() {
        return Err(invalid("empty path"));
    }
    if rel.contains('\\') || rel.contains('\0') {
        return Err(invalid("backslash or NUL in path"));
    }
    if rel.starts_with('/') {
        return Err(invalid("absolute path"));
    }
    let bytes = rel.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Err(invalid("drive-prefixed path"));
    }
    let mut out = PathBuf::new();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(invalid("empty, `.` or `..` component"));
        }
        out.push(part);
    }
    Ok(out)
}

/// Resolve the destination for tree path `rel` under `root`,
/// refusing symlink escapes: the nearest existing ancestor must
/// canonicalize inside the canonical root, and an existing final
/// component must not be a symlink (writing through it would escape).
pub(crate) fn confined_dest(root: &Path, rel: &str) -> Result<PathBuf> {
    let rel_path = validate_tree_path(rel)?;
    let dest = root.join(&rel_path);
    if let Ok(meta) = fs::symlink_metadata(&dest)
        && meta.file_type().is_symlink()
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "vault tree path {rel:?} is a symlink; refusing to write through it"
        )));
    }
    let root_canonical = fs::canonicalize(root)
        .map_err(|e| PrimeCortexError::Storage(format!("canonicalize vault root: {e}")))?;
    let mut probe = dest.clone();
    loop {
        if fs::symlink_metadata(&probe).is_ok() {
            break;
        }
        if !probe.pop() {
            return Err(PrimeCortexError::InvalidInput(format!(
                "vault tree path {rel:?} escapes the vault root"
            )));
        }
    }
    let canonical = fs::canonicalize(&probe)
        .map_err(|e| PrimeCortexError::Storage(format!("canonicalize {rel}: {e}")))?;
    if !canonical.starts_with(&root_canonical) {
        return Err(PrimeCortexError::InvalidInput(format!(
            "vault tree path {rel:?} escapes the vault root (symlink)"
        )));
    }
    Ok(dest)
}

/// Whether `rel` (a vault-relative path) may be staged by Git sync:
/// vault knowledge documents — any `*.md` file, plus extension-less
/// note keys under the knowledge dirs (`notes/`, `skills/`,
/// `memory/`, `infra/` — `put_note` keeps extension-less keys such
/// as `infra/gateway` verbatim) and structured `json`/`toml` data
/// files under those dirs. Everything else (env files, binaries,
/// internal DB dirs) is never `git add`ed.
#[must_use]
pub fn git_sync_allowlisted(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with(".md") {
        return true;
    }
    let structured = lower.ends_with(".json") || lower.ends_with(".toml");
    let in_knowledge_dir = lower.starts_with("notes/")
        || lower.starts_with("skills/")
        || lower.starts_with("memory/")
        || lower.starts_with("infra/");
    if structured {
        return in_knowledge_dir;
    }
    // Extension-less knowledge note (e.g. `infra/gateway`): the
    // final component carries no `.` at all.
    let final_component = lower.rsplit('/').next().unwrap_or("");
    in_knowledge_dir && !final_component.contains('.')
}

fn git_output(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| PrimeCortexError::Tool(format!("git {}: {e}", args.join(" "))))
}

fn git_checked(root: &Path, args: &[&str]) -> Result<std::process::Output> {
    let out = git_output(root, args)?;
    if !out.status.success() {
        return Err(PrimeCortexError::Tool(format!(
            "git {} failed (exit {}): {}",
            args.join(" "),
            out.status
                .code()
                .map_or_else(|| "signal".to_owned(), |c| c.to_string()),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(out)
}

/// Reject remote URLs that git would parse as options (a leading
/// `-`) or that smuggle whitespace/control characters into argv.
fn validate_remote_url(url: &str) -> Result<()> {
    if url.starts_with('-') {
        return Err(PrimeCortexError::InvalidInput(format!(
            "remote_url {url:?} looks like a git option (leading '-'); refusing to pass it to git"
        )));
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(PrimeCortexError::InvalidInput(format!(
            "remote_url {url:?} contains whitespace or control characters"
        )));
    }
    Ok(())
}

/// Reject branch names git would parse as options or that are not
/// valid refnames (subset of `git check-ref-format` rules).
fn validate_git_branch(branch: &str) -> Result<()> {
    let invalid = |why: &str| {
        PrimeCortexError::InvalidInput(format!(
            "invalid git branch {branch:?}: {why} (option-like or malformed branch names are refused)"
        ))
    };
    if branch.is_empty() {
        return Err(invalid("empty branch name"));
    }
    if branch.starts_with('-') {
        return Err(invalid("branch name looks like a git option (leading '-')"));
    }
    if branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("//")
        || branch.contains("@{")
        || branch == "@"
        || branch.ends_with(".lock")
        || branch.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
    {
        return Err(invalid("malformed branch name"));
    }
    Ok(())
}

/// Pure-Rust version control repository living inside `<vault-root>/.primecortex-vcs`.
#[derive(Debug, Clone)]
pub struct VaultVcs {
    root: PathBuf,
}

impl VaultVcs {
    /// Open or initialize pure-Rust VCS metadata under `root`.
    pub fn open(root: &Path) -> Result<Self> {
        let vcs = root.join(".primecortex-vcs");
        fs::create_dir_all(vcs.join("blobs"))
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir vcs blobs: {e}")))?;
        fs::create_dir_all(vcs.join("commits"))
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir vcs commits: {e}")))?;
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    fn vcs_dir(&self) -> PathBuf {
        self.root.join(".primecortex-vcs")
    }

    fn head_path(&self) -> PathBuf {
        self.vcs_dir().join("HEAD")
    }

    /// Current HEAD commit SHA, if any commits exist. A truncated
    /// or garbage HEAD file is ignored (never used as a parent id).
    #[must_use]
    pub fn head(&self) -> Option<String> {
        fs::read_to_string(self.head_path())
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| is_valid_object_id(s))
    }

    /// Snapshot the vault's knowledge files into a new pure-Rust
    /// commit. Only files passing [`git_sync_allowlisted`] and the
    /// pre-share secret scan are snapshotted: arbitrary files dropped
    /// in the vault root (credentials, keys, env files) are never
    /// copied into the blob store.
    pub fn commit(&self, author: &str, message: &str) -> Result<VaultCommit> {
        let mut tree = BTreeMap::new();
        let mut files = Vec::new();
        walk_files(&self.root, &self.root, &mut files);
        for (rel, full) in files {
            if !git_sync_allowlisted(&rel) {
                continue;
            }
            let bytes = fs::read(&full)
                .map_err(|e| PrimeCortexError::Storage(format!("read {rel}: {e}")))?;
            if crate::team_sync::scan_for_secrets(&String::from_utf8_lossy(&bytes)).is_some() {
                continue;
            }
            let blob_sha = sha256_hex(&bytes);
            let blob_path = self.vcs_dir().join("blobs").join(&blob_sha);
            let intact =
                fs::read(&blob_path).is_ok_and(|existing| sha256_hex(&existing) == blob_sha);
            if !intact {
                write_atomic(&blob_path, &bytes)?;
            }
            tree.insert(rel, blob_sha);
        }

        let parent = self.head();
        let timestamp = now_unix();
        let payload = serde_json::json!({
            "parent": parent,
            "author": author,
            "message": message,
            "timestamp": timestamp,
            "tree": tree,
        });
        let sha = sha256_hex(payload.to_string().as_bytes());
        let commit = VaultCommit {
            sha: sha.clone(),
            parent,
            author: author.to_owned(),
            message: message.to_owned(),
            timestamp,
            tree,
        };
        let commit_json = serde_json::to_string_pretty(&commit)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize commit: {e}")))?;
        write_atomic(
            &self.vcs_dir().join("commits").join(format!("{sha}.json")),
            commit_json.as_bytes(),
        )?;
        write_atomic(&self.head_path(), sha.as_bytes())?;
        Ok(commit)
    }

    /// Load one commit object by SHA. The id must be exactly 64 hex
    /// chars (no path traversal into the commits dir), and every
    /// tree path/blob id in the stored commit is re-validated.
    pub fn load_commit(&self, sha: &str) -> Result<VaultCommit> {
        if !is_valid_object_id(sha) {
            return Err(PrimeCortexError::InvalidInput(format!(
                "invalid commit id {sha:?}: expected 64 hex chars"
            )));
        }
        let path = self.vcs_dir().join("commits").join(format!("{sha}.json"));
        let raw = fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::NotFound(format!("commit {sha} not found: {e}")))?;
        let commit: VaultCommit = serde_json::from_str(&raw)
            .map_err(|e| PrimeCortexError::Storage(format!("parse commit {sha}: {e}")))?;
        for (rel, blob_sha) in &commit.tree {
            validate_tree_path(rel)?;
            if !is_valid_object_id(blob_sha) {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "commit {sha}: invalid blob id for {rel:?}"
                )));
            }
        }
        Ok(commit)
    }

    /// Walk commit history newest-first up to `limit` commits.
    #[must_use]
    pub fn log(&self, limit: usize) -> Vec<VaultCommit> {
        let mut out = Vec::new();
        let mut cursor = self.head();
        while let Some(sha) = cursor {
            if out.len() >= limit.max(1) {
                break;
            }
            let Ok(c) = self.load_commit(&sha) else {
                break;
            };
            cursor = c.parent.clone();
            out.push(c);
        }
        out
    }

    /// Compute added/modified/removed files between commit `from_sha` and `to_sha`.
    pub fn diff(&self, from_sha: &str, to_sha: &str) -> Result<VaultDiff> {
        let a = self.load_commit(from_sha)?;
        let b = self.load_commit(to_sha)?;
        let mut added = Vec::new();
        let mut modified = Vec::new();
        let mut removed = Vec::new();
        for (k, v) in &b.tree {
            match a.tree.get(k) {
                None => added.push(k.clone()),
                Some(old) if old != v => modified.push(k.clone()),
                _ => {}
            }
        }
        for k in a.tree.keys() {
            if !b.tree.contains_key(k) {
                removed.push(k.clone());
            }
        }
        Ok(VaultDiff {
            added,
            modified,
            removed,
        })
    }

    /// Restore the working vault files to an earlier commit snapshot `sha` (pure Rust rollback).
    ///
    /// All-or-nothing up to the preflight: every target blob is read,
    /// hash-verified, and its destination confined *before* anything
    /// is deleted or written, and the current tree is first recorded
    /// as a recovery commit. A missing/corrupt blob therefore fails
    /// the rollback with the working tree untouched. Only
    /// snapshot-eligible files are removed when absent from the
    /// target; other files in the vault dir are left alone.
    pub fn rollback(&self, sha: &str) -> Result<VaultCommit> {
        let target = self.load_commit(sha)?;
        // Preflight: resolve + read + hash-verify every blob first.
        let mut plan: Vec<(String, PathBuf, String)> = Vec::with_capacity(target.tree.len());
        for (rel, blob_sha) in &target.tree {
            if !is_valid_object_id(blob_sha) {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "invalid blob id for tree path {rel:?}"
                )));
            }
            let dest = confined_dest(&self.root, rel)?;
            let blob = fs::read(self.vcs_dir().join("blobs").join(blob_sha))
                .map_err(|e| PrimeCortexError::Storage(format!("read blob {blob_sha}: {e}")))?;
            if sha256_hex(&blob) != *blob_sha {
                return Err(PrimeCortexError::Storage(format!(
                    "blob {blob_sha} for {rel:?} is corrupt (hash mismatch); rollback aborted"
                )));
            }
            plan.push((rel.clone(), dest, blob_sha.clone()));
        }
        // Recovery snapshot of the current tree before mutating.
        self.commit(
            "rollback-recovery",
            &format!(
                "pre-rollback snapshot before {}",
                // FIXED (T50): was `&sha[..len.min(12)]` (hex is ASCII,
                // but keep the cut boundary-safe via the helper).
                primecortex_types::text::truncate_bytes(sha, 12)
            ),
        )?;
        // Remove current snapshot-eligible files absent from target.
        let mut current_files = Vec::new();
        walk_files(&self.root, &self.root, &mut current_files);
        for (rel, full) in current_files {
            if !target.tree.contains_key(&rel) && git_sync_allowlisted(&rel) {
                let _ = fs::remove_file(full);
            }
        }
        // Materialize the verified plan.
        for (rel, dest, blob_sha) in &plan {
            let blob = fs::read(self.vcs_dir().join("blobs").join(blob_sha))
                .map_err(|e| PrimeCortexError::Storage(format!("read blob {blob_sha}: {e}")))?;
            if sha256_hex(&blob) != *blob_sha {
                return Err(PrimeCortexError::Storage(format!(
                    "blob {blob_sha} for {rel:?} changed during rollback; \
                     the pre-rollback recovery commit holds the previous tree"
                )));
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| PrimeCortexError::Storage(format!("mkdir restore: {e}")))?;
            }
            write_atomic(dest, &blob)?;
        }
        self.commit(
            "rollback",
            &format!(
                "rollback to {}",
                primecortex_types::text::truncate_bytes(sha, 12)
            ),
        )
    }

    /// Attach or update a real Git remote (`origin`) on this vault directory so
    /// multiple PrimeCortex instances/containers can sync via standard Git.
    pub fn attach_git_remote(&self, remote_url: &str, branch: Option<&str>) -> Result<String> {
        let url = remote_url.trim();
        if url.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "remote_url cannot be empty".into(),
            ));
        }
        let branch_name = branch
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("main");
        // Values are passed positionally to git argv: they must never
        // be parseable as git options or malformed refnames.
        validate_remote_url(url)?;
        validate_git_branch(branch_name)?;
        if !self.root.join(".git").exists() {
            let init = git_output(&self.root, &["init", "-b", branch_name])?;
            if !init.status.success() {
                // Older Git without `-b`: plain init, then check it.
                git_checked(&self.root, &["init"])?;
                let _ = git_output(&self.root, &["checkout", "-B", branch_name]);
            }
            let _ = Command::new("git")
                .args(["config", "user.name", "PrimeCortex Vault"])
                .current_dir(&self.root)
                .output();
            let _ = Command::new("git")
                .args(["config", "user.email", "vault@primecortex.local"])
                .current_dir(&self.root)
                .output();
        }
        let has_origin = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .current_dir(&self.root)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let args = if has_origin {
            ["remote", "set-url", "origin", url]
        } else {
            ["remote", "add", "origin", url]
        };
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.root)
            .output()
            .map_err(|e| PrimeCortexError::Tool(format!("git remote: {e}")))?;
        if !out.status.success() {
            return Err(PrimeCortexError::Tool(format!(
                "git remote failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(url.to_owned())
    }

    /// Return the configured Git `origin` remote URL if this vault is linked to Git.
    #[must_use]
    pub fn git_remote_url(&self) -> Option<String> {
        let out = Command::new("git")
            .args(["remote", "get-url", "origin"])
            .current_dir(&self.root)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if s.is_empty() { None } else { Some(s) }
    }

    /// Sync the vault directory with an attached real Git remote (`origin`) so
    /// multiple PrimeCortex Docker containers share memory & skills seamlessly.
    /// Keeps `.primecortex-db/` and `.primecortex-vcs/` ignored via `.gitignore`.
    ///
    /// Safety contract:
    /// - only allowlisted paths (`*.md` + structured vault data files,
    ///   see [`git_sync_allowlisted`]) are ever staged — never `add -A`;
    /// - every allowlisted file is run through the pre-share secret
    ///   scanner before adding, and a hit aborts the sync;
    /// - every git exit code is checked; a failed `pull --rebase`
    ///   aborts the rebase (`git rebase --abort`) and returns an error
    ///   describing the conflict instead of leaving a half-rebased tree.
    pub fn sync_with_git_remote(&self, message: &str) -> Result<GitSyncReport> {
        if !self.root.join(".git").exists() {
            return Err(PrimeCortexError::Unsupported(
                "Vault is running in standalone pure-Rust VCS mode (no .git remote attached). \
                 Run `git init && git remote add origin <url>` in the vault dir to connect a real Git remote."
                    .into(),
            ));
        }
        // Ensure internal caches are never committed to shared Git.
        let gi = self.root.join(".gitignore");
        let existing_gi = fs::read_to_string(&gi).unwrap_or_default();
        if !existing_gi.contains(".primecortex-db/") {
            let updated = format!("{existing_gi}\n.primecortex-db/\n.primecortex-vcs/\n");
            fs::write(&gi, updated)
                .map_err(|e| PrimeCortexError::Storage(format!("write .gitignore: {e}")))?;
        }

        // Branch name: `symbolic-ref` also works on an unborn HEAD
        // (no commits yet); fall back to `main` when it does not answer.
        let branch = git_output(&self.root, &["symbolic-ref", "--short", "HEAD"])
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "main".to_owned());

        // Collect allowlisted files and scan them *before* staging.
        let mut all_files = Vec::new();
        walk_files(&self.root, &self.root, &mut all_files);
        let mut staged_paths: Vec<String> = Vec::new();
        for (rel, full) in &all_files {
            if !git_sync_allowlisted(rel) {
                continue;
            }
            let bytes = fs::read(full)
                .map_err(|e| PrimeCortexError::Storage(format!("read {rel}: {e}")))?;
            let text = String::from_utf8_lossy(&bytes);
            if let Some(reason) = crate::team_sync::scan_for_secrets(&text) {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "blocked git sync: secret-like content in {rel} ({reason}); \
                     remove it or replace with an env-var placeholder before syncing"
                )));
            }
            staged_paths.push(rel.clone());
        }

        if !staged_paths.is_empty() {
            let mut add_args: Vec<&str> = vec!["add", "-A", "--"];
            add_args.extend(staged_paths.iter().map(String::as_str));
            git_checked(&self.root, &add_args)?;
        }

        let commit = git_output(&self.root, &["commit", "-m", message])?;
        if !commit.status.success() {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&commit.stdout),
                String::from_utf8_lossy(&commit.stderr)
            );
            // "nothing to commit" is a clean no-op, not a failure.
            if !combined.contains("nothing to commit") {
                return Err(PrimeCortexError::Tool(format!(
                    "git commit failed: {}",
                    combined.trim()
                )));
            }
        }

        // Skip the pull when the remote branch does not exist yet
        // (first sync against an empty remote): nothing to rebase onto.
        let remote_heads = git_checked(&self.root, &["ls-remote", "--heads", "origin", &branch])?;
        let remote_exists = !String::from_utf8_lossy(&remote_heads.stdout)
            .trim()
            .is_empty();
        let pull_stdout = if remote_exists {
            let pull = git_output(
                &self.root,
                &["pull", "--rebase", "--autostash", "origin", &branch],
            )?;
            if !pull.status.success() {
                // Abort any half-finished rebase so the tree is usable
                // again, and report the conflict honestly.
                let _ = git_output(&self.root, &["rebase", "--abort"]);
                return Err(PrimeCortexError::Tool(format!(
                    "git pull --rebase origin {branch} failed (rebase aborted; \
                     resolve the conflict manually, then sync again): {}",
                    String::from_utf8_lossy(&pull.stderr).trim()
                )));
            }
            String::from_utf8_lossy(&pull.stdout).trim().to_owned()
        } else {
            "no remote branch yet (first sync)".to_owned()
        };

        let push = git_checked(&self.root, &["push", "origin", &branch])?;

        let detail = format!(
            "staged {} file(s); pull={} push={}",
            staged_paths.len(),
            pull_stdout,
            String::from_utf8_lossy(&push.stdout).trim()
        );
        Ok(GitSyncReport {
            pulled: true,
            pushed: true,
            branch,
            detail,
        })
    }
}

fn walk_files(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        // Never follow symlinks: a symlinked file/dir could point
        // outside the vault (snapshot/commit/rollback escape).
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if file_type.is_dir() {
            walk_files(base, &path, out);
        } else if file_type.is_file()
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push((rel.to_string_lossy().replace('\\', "/"), path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn test_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-vcs-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    /// Hand-craft a stored commit (bypassing `commit()`) with the given
    /// tree, as an attacker with write access to `.primecortex-vcs` could.
    fn craft_commit(vcs: &VaultVcs, root: &Path, tree: BTreeMap<String, String>) -> String {
        let sha = "a".repeat(64);
        let commit = VaultCommit {
            sha: sha.clone(),
            parent: None,
            author: "attacker".into(),
            message: "crafted".into(),
            timestamp: 1,
            tree,
        };
        let json = serde_json::to_string_pretty(&commit).expect("commit json");
        fs::write(
            root.join(".primecortex-vcs/commits")
                .join(format!("{sha}.json")),
            json,
        )
        .expect("write crafted commit");
        let _ = vcs;
        sha
    }

    fn write_blob(root: &Path, content: &[u8]) -> String {
        let sha = sha256_hex(content);
        fs::write(root.join(".primecortex-vcs/blobs").join(&sha), content).expect("blob");
        sha
    }

    #[test]
    fn commit_ids_and_tree_paths_are_validated() {
        let root = test_root("ids");
        let vcs = VaultVcs::open(&root).expect("open");
        assert!(vcs.load_commit("../HEAD").is_err());
        assert!(vcs.load_commit("short").is_err());
        assert!(vcs.load_commit(&"g".repeat(64)).is_err());
        assert!(vcs.load_commit(&"a".repeat(63)).is_err());
        for bad in [
            "",
            "/abs.md",
            "../up.md",
            "a/../b.md",
            "a//b.md",
            "a\\b.md",
            "C:/x.md",
        ] {
            assert!(validate_tree_path(bad).is_err(), "must reject {bad:?}");
        }
        assert!(validate_tree_path("notes/a/b.md").is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rollback_rejects_traversal_tree_path() {
        let root = test_root("trav");
        let vcs = VaultVcs::open(&root).expect("open");
        let blob = write_blob(&root, b"pwned");
        let mut tree = BTreeMap::new();
        tree.insert("../escape.md".to_owned(), blob);
        let sha = craft_commit(&vcs, &root, tree);
        let outside = root.parent().expect("parent").join("escape.md");
        let _ = fs::remove_file(&outside);
        assert!(
            vcs.rollback(&sha).is_err(),
            "traversal commit must be rejected"
        );
        assert!(
            !outside.exists(),
            "rollback must not write outside the vault"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn rollback_rejects_symlink_escape() {
        let root = test_root("link");
        let outside = test_root("link-out");
        std::os::unix::fs::symlink(&outside, root.join("linkdir")).expect("symlink");
        let vcs = VaultVcs::open(&root).expect("open");
        let blob = write_blob(&root, b"pwned");
        let mut tree = BTreeMap::new();
        tree.insert("linkdir/evil.md".to_owned(), blob);
        let sha = craft_commit(&vcs, &root, tree);
        assert!(
            vcs.rollback(&sha).is_err(),
            "symlink escape must be rejected"
        );
        assert!(!outside.join("evil.md").exists());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn git_sync_scans_allowlist_before_staging_and_never_adds_secrets() {
        use std::process::Command as StdCommand;
        let root = test_root("gitsync");
        let bare = test_root("gitsync-bare");
        let init_bare = StdCommand::new("git")
            .args(["init", "--bare", "-b", "main"])
            .current_dir(&bare)
            .output()
            .expect("git init bare");
        assert!(init_bare.status.success(), "bare init failed");
        let vcs = VaultVcs::open(&root).expect("open vcs");
        vcs.attach_git_remote(bare.to_string_lossy().as_ref(), Some("main"))
            .expect("attach remote");

        fs::create_dir_all(root.join("notes")).expect("notes dir");
        fs::write(root.join("notes/ok.md"), "# fine\n").expect("ok note");
        // Fake secret built at run time (no key-shaped literals in source).
        let fake = format!("ghp_{}", "x".repeat(24));
        fs::write(root.join("notes/leak.md"), format!("# leak\n{fake}\n")).expect("leak note");
        fs::write(root.join("evil.env"), format!("TOKEN={fake}\n")).expect("env file");

        // 1) Secret in an allowlisted file aborts before any staging.
        let err = vcs
            .sync_with_git_remote("sync one")
            .expect_err("secret must block git sync");
        assert!(err.to_string().contains("blocked git sync"), "{err}");
        let status = StdCommand::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&root)
            .output()
            .expect("git status");
        let porcelain = String::from_utf8_lossy(&status.stdout);
        for line in porcelain.lines() {
            assert!(
                !line.starts_with("A"),
                "nothing may be staged after a blocked sync: {line:?} ({porcelain})"
            );
        }

        // 2) Without the secret file, sync succeeds and only the
        //    allowlisted markdown reaches the remote (never evil.env).
        fs::remove_file(root.join("notes/leak.md")).expect("remove leak");
        let report = vcs.sync_with_git_remote("sync two").expect("clean sync");
        assert!(report.pushed, "clean sync must push: {report:?}");
        let tree = StdCommand::new("git")
            .args([
                "--git-dir",
                &bare.to_string_lossy(),
                "ls-tree",
                "-r",
                "--name-only",
                "HEAD",
            ])
            .output()
            .expect("ls-tree");
        let names = String::from_utf8_lossy(&tree.stdout);
        assert!(names.contains("notes/ok.md"), "remote tree: {names}");
        assert!(
            !names.contains("evil.env"),
            "env file must never sync: {names}"
        );
        assert!(
            !names.contains("leak.md"),
            "leaked note must never sync: {names}"
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&bare);
    }

    #[test]
    fn ext7_rollback_with_missing_blob_deletes_nothing() {
        let root = test_root("ext7");
        let vcs = VaultVcs::open(&root).expect("open");
        fs::write(root.join("keep.md"), "keep me").expect("keep");
        let _ = vcs.commit("tester", "base").expect("base commit");
        let good = write_blob(&root, b"good content");
        let mut tree = BTreeMap::new();
        tree.insert("a-good.md".to_owned(), good);
        tree.insert("z-missing.md".to_owned(), "b".repeat(64));
        let sha = craft_commit(&vcs, &root, tree);
        assert!(
            vcs.rollback(&sha).is_err(),
            "missing blob must fail rollback"
        );
        assert_eq!(
            fs::read_to_string(root.join("keep.md")).expect("keep survives"),
            "keep me",
            "a failed rollback must not delete current files"
        );
        assert!(
            !root.join("a-good.md").exists(),
            "a failed rollback must not partially restore files"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ext28_attach_git_remote_rejects_option_like_values() {
        let root = test_root("ext28");
        let vcs = VaultVcs::open(&root).expect("open");
        for (url, branch) in [
            ("--upload-pack=touch /tmp/pwned", Some("main")),
            (
                "https://example.com/repo.git",
                Some("--upload-pack=touch /tmp/pwned"),
            ),
            ("https://example.com/repo.git", Some("-x")),
            ("-f", Some("main")),
        ] {
            let err = vcs
                .attach_git_remote(url, branch)
                .expect_err("option-like values must be rejected");
            assert!(
                err.to_string().contains("option") || err.to_string().contains("branch"),
                "rejection must explain itself: {err}"
            );
        }
        assert!(
            !root.join(".git").exists(),
            "rejected values must not reach git at all"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ext34_commit_snapshots_only_knowledge_files_without_secrets() {
        let root = test_root("ext34");
        let vcs = VaultVcs::open(&root).expect("open");
        fs::create_dir_all(root.join("notes")).expect("notes");
        fs::write(root.join("notes/ok.md"), "# Fine\n").expect("ok");
        fs::write(root.join("credentials.json"), "{\"user\":\"synthetic\"}\n").expect("cred");
        fs::write(root.join("id_rsa"), "synthetic key material\n").expect("key");
        let body = format!("password = {}12345", "syntheticvalue");
        fs::write(root.join("notes/leak.md"), format!("# Leak\n{body}\n")).expect("leak");
        let commit = vcs.commit("tester", "snapshot").expect("commit");
        assert!(
            commit.tree.contains_key("notes/ok.md"),
            "{:?}",
            commit.tree.keys().collect::<Vec<_>>()
        );
        for banned in ["credentials.json", "id_rsa", "notes/leak.md"] {
            assert!(
                !commit.tree.contains_key(banned),
                "secret/arbitrary file {banned} must not be snapshotted"
            );
        }
        let _ = fs::remove_dir_all(&root);
    }
}
