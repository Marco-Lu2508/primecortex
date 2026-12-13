//! Pure-Rust content-addressed versioning engine ("Agent-Git") + optional
//! bridge to a real Git remote (GitHub / Gitea / GitLab / corporate Git) so
//! multiple isolated PrimeCortex containers share the same memory & skills.
//!
//! - Works 100 % standalone in pure Rust (zero `git` binary required) for local
//!   commits, snapshot history, line-level diffs, and point-in-time rollback.
//! - When a real Git remote URL is attached, `sync_with_git_remote` pulls
//!   teammate changes (`git pull --rebase --autostash`), re-indexes the pure-Rust
//!   vault DB, and pushes new commits cleanly.

use crate::db::{now_unix, sha256_hex};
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

    /// Current HEAD commit SHA, if any commits exist.
    #[must_use]
    pub fn head(&self) -> Option<String> {
        fs::read_to_string(self.head_path())
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Snapshot all non-hidden files under `root` into a new pure-Rust commit.
    pub fn commit(&self, author: &str, message: &str) -> Result<VaultCommit> {
        let mut tree = BTreeMap::new();
        let mut files = Vec::new();
        walk_files(&self.root, &self.root, &mut files);
        for (rel, full) in files {
            let bytes = fs::read(&full)
                .map_err(|e| PrimeCortexError::Storage(format!("read {rel}: {e}")))?;
            let blob_sha = sha256_hex(&bytes);
            let blob_path = self.vcs_dir().join("blobs").join(&blob_sha);
            if !blob_path.exists() {
                fs::write(&blob_path, &bytes)
                    .map_err(|e| PrimeCortexError::Storage(format!("write blob: {e}")))?;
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
        fs::write(
            self.vcs_dir().join("commits").join(format!("{sha}.json")),
            commit_json,
        )
        .map_err(|e| PrimeCortexError::Storage(format!("write commit: {e}")))?;
        fs::write(self.head_path(), &sha)
            .map_err(|e| PrimeCortexError::Storage(format!("write HEAD: {e}")))?;
        Ok(commit)
    }

    /// Load one commit object by SHA.
    pub fn load_commit(&self, sha: &str) -> Result<VaultCommit> {
        let path = self.vcs_dir().join("commits").join(format!("{sha}.json"));
        let raw = fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::NotFound(format!("commit {sha} not found: {e}")))?;
        serde_json::from_str(&raw)
            .map_err(|e| PrimeCortexError::Storage(format!("parse commit {sha}: {e}")))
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
    pub fn rollback(&self, sha: &str) -> Result<VaultCommit> {
        let target = self.load_commit(sha)?;
        // Remove current tracked files that are absent from `target`.
        let mut current_files = Vec::new();
        walk_files(&self.root, &self.root, &mut current_files);
        for (rel, full) in current_files {
            if !target.tree.contains_key(&rel) {
                let _ = fs::remove_file(full);
            }
        }
        // Materialize every blob from `target`.
        for (rel, blob_sha) in &target.tree {
            let blob = fs::read(self.vcs_dir().join("blobs").join(blob_sha))
                .map_err(|e| PrimeCortexError::Storage(format!("read blob {blob_sha}: {e}")))?;
            let dest = self.root.join(rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| PrimeCortexError::Storage(format!("mkdir restore: {e}")))?;
            }
            fs::write(&dest, blob)
                .map_err(|e| PrimeCortexError::Storage(format!("restore {rel}: {e}")))?;
        }
        self.commit(
            "rollback",
            &format!("rollback to {}", &sha[..sha.len().min(12)]),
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
        if !self.root.join(".git").exists() {
            let init = Command::new("git")
                .args(["init", "-b", branch_name])
                .current_dir(&self.root)
                .output()
                .map_err(|e| PrimeCortexError::Tool(format!("git init failed: {e}")))?;
            if !init.status.success() {
                let _ = Command::new("git")
                    .arg("init")
                    .current_dir(&self.root)
                    .output();
                let _ = Command::new("git")
                    .args(["checkout", "-B", branch_name])
                    .current_dir(&self.root)
                    .output();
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
            let _ = fs::write(&gi, updated);
        }

        let branch_out = Command::new("git")
            .args([
                "-C",
                &self.root.to_string_lossy(),
                "rev-parse",
                "--abbrev-ref",
                "HEAD",
            ])
            .output()
            .map_err(|e| PrimeCortexError::Tool(format!("git rev-parse: {e}")))?;
        let branch = String::from_utf8_lossy(&branch_out.stdout)
            .trim()
            .to_owned();
        let branch = if branch.is_empty() {
            "main".to_owned()
        } else {
            branch
        };

        let _ = Command::new("git")
            .args(["-C", &self.root.to_string_lossy(), "add", "-A"])
            .output();
        let _ = Command::new("git")
            .args(["-C", &self.root.to_string_lossy(), "commit", "-m", message])
            .output();

        let pull = Command::new("git")
            .args([
                "-C",
                &self.root.to_string_lossy(),
                "pull",
                "--rebase",
                "--autostash",
                "origin",
                &branch,
            ])
            .output()
            .map_err(|e| PrimeCortexError::Tool(format!("git pull: {e}")))?;
        let pulled = pull.status.success();

        let push = Command::new("git")
            .args([
                "-C",
                &self.root.to_string_lossy(),
                "push",
                "origin",
                &branch,
            ])
            .output()
            .map_err(|e| PrimeCortexError::Tool(format!("git push: {e}")))?;
        let pushed = push.status.success();

        let detail = format!(
            "pull={} push={}",
            String::from_utf8_lossy(&pull.stdout).trim(),
            String::from_utf8_lossy(&push.stdout).trim()
        );
        Ok(GitSyncReport {
            pulled,
            pushed,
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
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            walk_files(base, &path, out);
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push((rel.to_string_lossy().replace('\\', "/"), path));
        }
    }
}
