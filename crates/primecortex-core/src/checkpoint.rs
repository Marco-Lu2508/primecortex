//! Filesystem checkpoints: snapshot affected paths before a mutating
//! tool dispatch so a bad edit can be rolled back.
//!
//! Layout: `<cwd>/.primecortex/checkpoints/<session>/<timestamp>/…`
//! where the manifest (`manifest.json`) records, for every affected
//! path, whether it existed, its workspace-relative path, and its
//! kind (`file`/`dir`). File contents are copied verbatim; for a
//! directory the whole tree (bounded by file count/size) is copied.
//!
//! Rollback restores exactly the manifest state: files that existed
//! are copied back, paths created by the tool call are removed, and
//! directories that did not exist are removed recursively. Restore is
//! cwd-confined (every target must resolve inside the workspace).
//!
//! The agent loop calls [`CheckpointStore::snapshot`] before dispatch
//! of tools whose definition sets `mutates == true` (`fs.write`,
//! `fs.edit`, `git.commit`); a snapshot failure (disk full, …) is
//! logged by the caller and never blocks the tool — checkpoints are
//! a safety net, not a gate.

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Root folder (inside the workspace cwd) holding all checkpoints.
pub const CHECKPOINT_ROOT: &str = ".primecortex/checkpoints";
/// Manifest file name inside each checkpoint directory.
pub const MANIFEST_NAME: &str = "manifest.json";
/// Max files per directory snapshot (bounded copy).
pub const MAX_SNAPSHOT_FILES: usize = 200;
/// Max bytes per file snapshot.
pub const MAX_SNAPSHOT_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Max total bytes per checkpoint.
pub const MAX_SNAPSHOT_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

/// One affected path in a checkpoint manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointEntry {
    /// Workspace-relative path (`/`-separated, `.` = workspace root).
    pub rel_path: String,
    /// `file` or `dir`.
    pub kind: String,
    /// Whether the path existed at snapshot time.
    pub existed: bool,
}

/// A checkpoint manifest on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointManifest {
    /// Session id (folder name, sanitized).
    pub session: String,
    /// Checkpoint id (timestamp folder name).
    pub id: String,
    /// Unix seconds of the snapshot.
    pub created_at: i64,
    /// Tool that triggered the snapshot (diagnostics).
    pub trigger_tool: String,
    /// Affected paths.
    pub entries: Vec<CheckpointEntry>,
}

/// Checkpoint access rooted at one workspace cwd.
#[derive(Debug, Clone)]
pub struct CheckpointStore {
    cwd: PathBuf,
}

impl CheckpointStore {
    /// Store rooted at `cwd` (the workspace root).
    #[must_use]
    pub fn new(cwd: impl AsRef<Path>) -> Self {
        Self {
            cwd: cwd.as_ref().to_path_buf(),
        }
    }

    fn root(&self, session: &str) -> PathBuf {
        self.cwd
            .join(CHECKPOINT_ROOT)
            .join(sanitize_segment(session))
    }

    /// Snapshot `paths` (absolute or cwd-relative; every path must
    /// resolve inside the workspace) under a fresh timestamped folder
    /// for `session`. Returns the manifest. Copying respects the
    /// module caps; paths beyond the caps are recorded with their
    /// pre-state but their content is not copied (rollback then
    /// restores existence/kind only for those — documented limit).
    pub fn snapshot(
        &self,
        session: &str,
        trigger_tool: &str,
        paths: &[String],
    ) -> Result<CheckpointManifest> {
        let created_at = chrono::Utc::now().timestamp();
        let id = format!("{created_at}-{}", random_suffix());
        let dir = self.root(session).join(&id);
        std::fs::create_dir_all(&dir).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint create {}: {e}", dir.display()))
        })?;
        let mut entries: Vec<CheckpointEntry> = Vec::new();
        let mut budget = SnapshotBudget {
            files: MAX_SNAPSHOT_FILES,
            total_bytes: MAX_SNAPSHOT_TOTAL_BYTES,
        };
        for raw in paths {
            let target = resolve_inside(&self.cwd, raw)?;
            let rel = relative_slash(&self.cwd, &target);
            let meta = std::fs::symlink_metadata(&target).ok();
            match meta {
                None => entries.push(CheckpointEntry {
                    rel_path: rel,
                    kind: "file".to_owned(),
                    existed: false,
                }),
                Some(m) if m.is_dir() => {
                    entries.push(CheckpointEntry {
                        rel_path: rel.clone(),
                        kind: "dir".to_owned(),
                        existed: true,
                    });
                    let staging = dir.join("entries").join(&rel);
                    copy_tree_bounded(&target, &staging, &mut budget)?;
                }
                Some(_) => {
                    entries.push(CheckpointEntry {
                        rel_path: rel.clone(),
                        kind: "file".to_owned(),
                        existed: true,
                    });
                    if budget.files > 0 {
                        let staging = dir.join("entries").join(&rel);
                        copy_file_bounded(&target, &staging, &mut budget)?;
                    }
                }
            }
        }
        let manifest = CheckpointManifest {
            session: sanitize_segment(session),
            id: id.clone(),
            created_at,
            trigger_tool: trigger_tool.to_owned(),
            entries,
        };
        let text = serde_json::to_string_pretty(&manifest)?;
        std::fs::write(dir.join(MANIFEST_NAME), text).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint manifest {}: {e}", dir.display()))
        })?;
        Ok(manifest)
    }

    /// All checkpoints of `session`, oldest first.
    pub fn list(&self, session: &str) -> Result<Vec<CheckpointManifest>> {
        let root = self.root(session);
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let read = std::fs::read_dir(&root).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint list {}: {e}", root.display()))
        })?;
        for entry in read {
            let entry = entry.map_err(|e| {
                PrimeCortexError::Storage(format!("checkpoint list {}: {e}", root.display()))
            })?;
            let manifest_path = entry.path().join(MANIFEST_NAME);
            if !manifest_path.is_file() {
                continue;
            }
            let text = std::fs::read_to_string(&manifest_path).map_err(|e| {
                PrimeCortexError::Storage(format!(
                    "checkpoint read {}: {e}",
                    manifest_path.display()
                ))
            })?;
            let manifest: CheckpointManifest = serde_json::from_str(&text)?;
            out.push(manifest);
        }
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    /// Restore checkpoint `id` of `session`: existed paths are copied
    /// back from the snapshot, paths that did not exist are removed.
    /// Every target is re-resolved inside the workspace (a tampered
    /// manifest cannot escape the cwd).
    pub fn restore(&self, session: &str, id: &str) -> Result<CheckpointManifest> {
        let dir = self.root(session).join(sanitize_segment(id));
        let manifest_path = dir.join(MANIFEST_NAME);
        let text = std::fs::read_to_string(&manifest_path).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint read {}: {e}", manifest_path.display()))
        })?;
        let manifest: CheckpointManifest = serde_json::from_str(&text)?;
        for entry in &manifest.entries {
            let target = resolve_inside(&self.cwd, &entry.rel_path)?;
            let staged = dir.join("entries").join(&entry.rel_path);
            if !entry.existed {
                remove_path(&target)?;
                continue;
            }
            if entry.kind == "dir" {
                if staged.is_dir() {
                    // Replace current tree with the snapshot tree.
                    remove_path(&target)?;
                    std::fs::create_dir_all(&target).map_err(|e| {
                        PrimeCortexError::Storage(format!(
                            "checkpoint restore dir {}: {e}",
                            target.display()
                        ))
                    })?;
                    copy_tree_uncapped(&staged, &target)?;
                }
            } else if staged.is_file() {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        PrimeCortexError::Storage(format!(
                            "checkpoint restore parent {}: {e}",
                            parent.display()
                        ))
                    })?;
                }
                std::fs::copy(&staged, &target).map_err(|e| {
                    PrimeCortexError::Storage(format!(
                        "checkpoint restore {}: {e}",
                        target.display()
                    ))
                })?;
            }
            // Existed but not copied (over cap): existence/kind only —
            // current content is left untouched (documented limit).
        }
        Ok(manifest)
    }

    /// Latest checkpoint of `session`, if any.
    pub fn latest(&self, session: &str) -> Result<Option<CheckpointManifest>> {
        let mut all = self.list(session)?;
        Ok(all.pop())
    }
}

struct SnapshotBudget {
    files: usize,
    total_bytes: u64,
}

fn copy_file_bounded(src: &Path, dst: &Path, budget: &mut SnapshotBudget) -> Result<()> {
    let len = std::fs::metadata(src).map(|m| m.len()).unwrap_or(u64::MAX);
    if len > MAX_SNAPSHOT_FILE_BYTES || len > budget.total_bytes {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint mkdir {}: {e}", parent.display()))
        })?;
    }
    std::fs::copy(src, dst).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint copy {}: {e}", src.display()))
    })?;
    budget.files = budget.files.saturating_sub(1);
    budget.total_bytes = budget.total_bytes.saturating_sub(len);
    Ok(())
}

fn copy_tree_bounded(src: &Path, dst: &Path, budget: &mut SnapshotBudget) -> Result<()> {
    std::fs::create_dir_all(dst).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint mkdir {}: {e}", dst.display()))
    })?;
    let read = std::fs::read_dir(src).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", src.display()))
    })?;
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in read {
        let entry = entry.map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", src.display()))
        })?;
        children.push(entry.path());
    }
    children.sort();
    for child in children {
        if budget.files == 0 {
            break;
        }
        let name = child.file_name().unwrap_or_default();
        if name == ".git" || name == ".primecortex" {
            continue;
        }
        let target = dst.join(name);
        let meta = std::fs::symlink_metadata(&child).ok();
        match meta {
            Some(m) if m.is_dir() => copy_tree_bounded(&child, &target, budget)?,
            Some(_) => copy_file_bounded(&child, &target, budget)?,
            None => {}
        }
    }
    Ok(())
}

fn copy_tree_uncapped(src: &Path, dst: &Path) -> Result<()> {
    let read = std::fs::read_dir(src).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", src.display()))
    })?;
    for entry in read {
        let entry = entry.map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", src.display()))
        })?;
        let child = entry.path();
        let target = dst.join(entry.file_name());
        let meta = std::fs::symlink_metadata(&child).ok();
        match meta {
            Some(m) if m.is_dir() => {
                std::fs::create_dir_all(&target).map_err(|e| {
                    PrimeCortexError::Storage(format!(
                        "checkpoint restore mkdir {}: {e}",
                        target.display()
                    ))
                })?;
                copy_tree_uncapped(&child, &target)?;
            }
            Some(_) => {
                std::fs::copy(&child, &target).map_err(|e| {
                    PrimeCortexError::Storage(format!(
                        "checkpoint restore {}: {e}",
                        child.display()
                    ))
                })?;
            }
            None => {}
        }
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path).ok();
    match meta {
        None => Ok(()),
        Some(m) if m.is_dir() => std::fs::remove_dir_all(path).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint remove dir {}: {e}", path.display()))
        }),
        Some(_) => std::fs::remove_file(path).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint remove {}: {e}", path.display()))
        }),
    }
}

/// Resolve `raw` inside `cwd`, rejecting escapes (absolute paths
/// outside, `..`, symlinked ancestors via canonicalization of the
/// deepest existing ancestor — same policy as the tools' resolver).
pub fn resolve_inside(cwd: &Path, raw: &str) -> Result<PathBuf> {
    let denied =
        || PrimeCortexError::PermissionDenied(format!("checkpoint path escapes workspace: {raw}"));
    let base = cwd
        .canonicalize()
        .map_err(|e| PrimeCortexError::Storage(format!("checkpoint cwd {}: {e}", cwd.display())))?;
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        base.join(raw)
    };
    for ancestor in candidate.ancestors() {
        let Ok(canon) = ancestor.canonicalize() else {
            continue;
        };
        let Ok(remainder) = candidate.strip_prefix(ancestor) else {
            continue;
        };
        let mut resolved = canon;
        for component in remainder.components() {
            match component {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                std::path::Component::Normal(part) => resolved.push(part),
                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                    return Err(denied());
                }
            }
        }
        return if resolved.starts_with(&base) {
            Ok(resolved)
        } else {
            Err(denied())
        };
    }
    Err(PrimeCortexError::Storage(format!(
        "cannot resolve checkpoint path: {raw}"
    )))
}

fn relative_slash(base: &Path, path: &Path) -> String {
    let base_canon = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
    match path.strip_prefix(&base_canon) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        _ => ".".to_owned(),
    }
}

fn sanitize_segment(segment: &str) -> String {
    let cleaned: String = segment
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('/');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "session".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn random_suffix() -> u32 {
    // Cheap uniqueness without a new dependency: time nanos mixed
    // with the process id. Collisions only merge two snapshots taken
    // in the same nanosecond by one process (impossible sequentially).
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    nanos ^ (std::process::id().wrapping_mul(31_557_601)) ^ (nanos.rotate_left(13))
}

/// Affected workspace paths for one mutating tool call, extracted from
/// its JSON arguments: `fs.write`/`fs.edit` → `path`; `git.commit` →
/// `paths[]` (empty when committing staged changes — the whole
/// workspace root is snapshotted then, bounded by the copy caps).
#[must_use]
pub fn affected_paths(tool: &str, arguments: &serde_json::Value) -> Vec<String> {
    match tool {
        "fs.write" | "fs.edit" => arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(|p| vec![p.to_owned()])
            .unwrap_or_default(),
        "git.commit" => {
            let mut paths: Vec<String> = arguments
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if paths.is_empty() {
                paths.push(".".to_owned());
            }
            paths
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pc-checkpoint-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp workspace");
        dir.canonicalize().expect("canonical")
    }

    #[test]
    fn write_then_rollback_restores_previous_content() {
        let ws = temp_workspace("restore-file");
        let target = ws.join("note.txt");
        std::fs::write(&target, "v1").expect("seed");
        let store = CheckpointStore::new(&ws);
        let manifest = store
            .snapshot("s1", "fs.write", &["note.txt".to_owned()])
            .expect("snapshot");
        assert_eq!(manifest.entries.len(), 1);
        assert!(manifest.entries[0].existed);
        std::fs::write(&target, "v2 mutated").expect("mutate");
        store.restore("s1", &manifest.id).expect("restore");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "v1");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn rollback_removes_newly_created_file() {
        let ws = temp_workspace("restore-new");
        let store = CheckpointStore::new(&ws);
        let manifest = store
            .snapshot("s2", "fs.write", &["fresh.txt".to_owned()])
            .expect("snapshot");
        assert!(!manifest.entries[0].existed);
        std::fs::write(ws.join("fresh.txt"), "brand new").expect("create");
        store.restore("s2", &manifest.id).expect("restore");
        assert!(
            !ws.join("fresh.txt").exists(),
            "created file must be rolled back"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn dir_snapshot_and_restore_round_trips() {
        let ws = temp_workspace("restore-dir");
        let dir = ws.join("sub");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("a.txt"), "alpha").expect("a");
        let store = CheckpointStore::new(&ws);
        let manifest = store
            .snapshot("s3", "fs.write", &["sub".to_owned()])
            .expect("snapshot");
        std::fs::write(dir.join("a.txt"), "beta").expect("mutate");
        std::fs::write(dir.join("b.txt"), "extra").expect("extra");
        store.restore("s3", &manifest.id).expect("restore");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).expect("a"),
            "alpha"
        );
        assert!(!dir.join("b.txt").exists());
        let listed = store.list("s3").expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, manifest.id);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn escaping_paths_are_rejected() {
        let ws = temp_workspace("escape");
        let store = CheckpointStore::new(&ws);
        assert!(
            store
                .snapshot("s4", "fs.write", &["../outside.txt".to_owned()])
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn affected_paths_extracts_tool_arguments() {
        assert_eq!(
            affected_paths("fs.write", &serde_json::json!({"path": "a/b.txt"})),
            vec!["a/b.txt".to_owned()]
        );
        assert_eq!(
            affected_paths("fs.edit", &serde_json::json!({"path": "x.rs"})),
            vec!["x.rs".to_owned()]
        );
        assert_eq!(
            affected_paths("git.commit", &serde_json::json!({"paths": ["a.rs"]})),
            vec!["a.rs".to_owned()]
        );
        assert_eq!(
            affected_paths("git.commit", &serde_json::json!({})),
            vec![".".to_owned()]
        );
        assert!(affected_paths("fs.read", &serde_json::json!({"path": "a"})).is_empty());
    }
}
