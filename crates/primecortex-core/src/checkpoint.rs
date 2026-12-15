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
//! Restore safety (audit F-01/F-03): the snapshot tree is first copied
//! to a staging directory **outside** the workspace, so deleting or
//! replacing workspace content can never destroy the restore source.
//! `.git` and `.primecortex` are excluded from both the delete and
//! the copy phase — a restore of the workspace root (`"."`) merges
//! over the tree and deletes post-snapshot extras, but it never
//! removes or overwrites `.git/` or the checkpoint store itself.
//! An over-cap (incomplete) snapshot entry refuses the destructive
//! phase with an honest `incomplete snapshot` error instead of a
//! silent partial restore, and a file restore only reports success
//! after the restored bytes verify equal to the staged bytes.
//! Symlinks are never followed: they are stored as link entries
//! (target text) and recreated as links, so no content from outside
//! the workspace is ever copied into a snapshot.
//!
//! The agent loop calls [`CheckpointStore::snapshot`] before dispatch
//! of tools whose definition sets `mutates == true` (`fs.write`,
//! `fs.edit`, `fs.delete`, `fs.move`, `git.commit`) — in `spawn_blocking`, fail-closed: a
//! snapshot failure blocks the mutating call unless the operator
//! disabled checkpoints (spec T7B item 3). Honest scope: shell,
//! code-exec and MCP mutations are NOT snapshotted — `affected_paths`
//! covers only the fs/git paths above.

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
/// Max checkpoints retained per session (CORE-12): oldest snapshots
/// are pruned in [`CheckpointStore::snapshot`] past this count so a
/// long session cannot accumulate snapshots without bound.
pub const MAX_CHECKPOINTS_PER_SESSION: usize = 20;

/// One affected path in a checkpoint manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointEntry {
    /// Workspace-relative path (`/`-separated, `.` = workspace root).
    pub rel_path: String,
    /// `file`, `dir` or `symlink`.
    pub kind: String,
    /// Whether the path existed at snapshot time.
    pub existed: bool,
    /// Whether the entry's content was fully copied into the
    /// snapshot. `false` = over-cap / incomplete: restore refuses
    /// the destructive phase for such entries. Legacy manifests
    /// without the field default to `true` (pre-flag snapshots
    /// cannot be proven incomplete from the flag alone; restore
    /// re-checks that the staged content actually exists).
    #[serde(default = "default_copied_true")]
    pub copied: bool,
    /// Symlink target text for `kind == "symlink"` entries (stored
    /// verbatim, never followed). `None` for files/directories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
}

fn default_copied_true() -> bool {
    true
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
    /// module caps; paths beyond the caps are recorded with
    /// `copied == false` (incomplete) and restore refuses them
    /// instead of silently restoring a partial state. Symlinks are
    /// stored as link entries (target text) and never followed, so
    /// no content from outside the workspace enters a snapshot.
    pub fn snapshot(
        &self,
        session: &str,
        trigger_tool: &str,
        paths: &[String],
    ) -> Result<CheckpointManifest> {
        let created_at = chrono::Utc::now().timestamp();
        let id = format!("{created_at}-{}", random_suffix());
        // Workspace hygiene (T25 item 6): creating the checkpoint
        // tree must not dirty the user's git status — exclude
        // `.primecortex/` in the repo's info/exclude once. Best
        // effort: an exclude failure never blocks a checkpoint.
        let _ = ensure_primecortex_excluded(&self.cwd);
        let dir = self.root(session).join(&id);
        std::fs::create_dir_all(&dir).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint create {}: {e}", dir.display()))
        })?;
        // On any copy failure, remove the half-filled snapshot dir
        // best-effort instead of leaving an orphan without manifest.
        match self.snapshot_into(&dir, session, trigger_tool, paths, created_at, &id) {
            Ok(manifest) => {
                // CORE-12 retention: prune oldest snapshots for this
                // session past the cap (best-effort — a prune failure
                // must never block the mutating call about to run;
                // the new snapshot itself is never pruned).
                let _ = self.prune_oldest(session, &id, MAX_CHECKPOINTS_PER_SESSION);
                Ok(manifest)
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }

    /// Remove oldest checkpoint dirs for `session` until at most
    /// `keep` remain (CORE-12), never removing `newest_id`. Ordering
    /// is by directory mtime (oldest first). Returns how many were
    /// removed.
    pub fn prune_oldest(
        &self,
        session: &str,
        newest_id: &str,
        keep: usize,
    ) -> Result<usize> {
        let root = self.root(session);
        let read = match std::fs::read_dir(&root) {
            Ok(read) => read,
            Err(_) => return Ok(0),
        };
        let mut dirs: Vec<(std::time::SystemTime, PathBuf, String)> = Vec::new();
        for entry in read.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            if name == newest_id {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            dirs.push((modified, path, name));
        }
        dirs.sort_by_key(|(modified, _, _)| *modified);
        let removable = (dirs.len() + 1).saturating_sub(keep.max(1));
        let mut removed = 0usize;
        for (_, path, _) in dirs.into_iter().take(removable) {
            if std::fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn snapshot_into(
        &self,
        dir: &Path,
        session: &str,
        trigger_tool: &str,
        paths: &[String],
        created_at: i64,
        id: &str,
    ) -> Result<CheckpointManifest> {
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
                    copied: true,
                    link_target: None,
                }),
                Some(m) if m.file_type().is_symlink() => {
                    // Never follow: record the link target text only.
                    // (resolve_inside above already rejected a
                    // top-level link escaping the workspace.)
                    let link_target = std::fs::read_link(&target)
                        .map(|t| t.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    entries.push(CheckpointEntry {
                        rel_path: rel,
                        kind: "symlink".to_owned(),
                        existed: true,
                        copied: !link_target.is_empty(),
                        link_target: Some(link_target),
                    });
                }
                Some(m) if m.is_dir() => {
                    let staging = staged_path(&dir.join("entries"), &rel)?;
                    let complete = copy_tree_bounded(&target, &staging, &mut budget)?;
                    entries.push(CheckpointEntry {
                        rel_path: rel,
                        kind: "dir".to_owned(),
                        existed: true,
                        copied: complete,
                        link_target: None,
                    });
                }
                Some(_) => {
                    let staging = staged_path(&dir.join("entries"), &rel)?;
                    let copied =
                        budget.files > 0 && copy_file_bounded(&target, &staging, &mut budget)?;
                    entries.push(CheckpointEntry {
                        rel_path: rel,
                        kind: "file".to_owned(),
                        existed: true,
                        copied,
                        link_target: None,
                    });
                }
            }
        }
        let manifest = CheckpointManifest {
            session: sanitize_segment(session),
            id: id.to_owned(),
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
    /// manifest cannot escape the cwd), and the staged snapshot tree
    /// is first copied to a staging directory **outside** the
    /// workspace, so the delete/copy phases can never destroy the
    /// restore source (audit F-01). `.git` and `.primecortex` are
    /// excluded from both phases; a root (`"."`) entry merges over
    /// the workspace instead of replacing it. Incomplete
    /// (over-cap) entries refuse the restore with an
    /// `incomplete snapshot` error before anything is touched
    /// (audit F-03), and file restores verify the restored bytes
    /// against the staged bytes before reporting success.
    pub fn restore(&self, session: &str, id: &str) -> Result<CheckpointManifest> {
        let dir = self.root(session).join(sanitize_segment(id));
        let manifest_path = dir.join(MANIFEST_NAME);
        let text = std::fs::read_to_string(&manifest_path).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint read {}: {e}", manifest_path.display()))
        })?;
        let manifest: CheckpointManifest = serde_json::from_str(&text)?;
        let cwd_canon = self.cwd.canonicalize().map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint cwd {}: {e}", self.cwd.display()))
        })?;
        let entries_dir = dir.join("entries");

        // Pre-validate every entry before touching anything: target
        // confinement, protected paths, staged confinement,
        // completeness, and source/destination separation.
        struct Planned {
            rel: String,
            kind: String,
            existed: bool,
            target: PathBuf,
            link_target: Option<String>,
        }
        let mut plans: Vec<Planned> = Vec::new();
        for entry in &manifest.entries {
            let target = resolve_inside(&self.cwd, &entry.rel_path)?;
            let staged = staged_path(&entries_dir, &entry.rel_path)?;
            let entries_canon = cwd_canon
                .join(CHECKPOINT_ROOT)
                .join(sanitize_segment(session))
                .join(sanitize_segment(id))
                .join("entries");
            if target == entries_canon || target.starts_with(&entries_canon) {
                return Err(PrimeCortexError::PermissionDenied(format!(
                    "checkpoint restore refuses target inside the checkpoint store: {}",
                    entry.rel_path
                )));
            }
            if is_protected_rel(&entry.rel_path) {
                return Err(PrimeCortexError::PermissionDenied(format!(
                    "checkpoint restore refuses to touch protected path: {}",
                    entry.rel_path
                )));
            }
            if entry.rel_path == "." && !entry.existed {
                return Err(PrimeCortexError::PermissionDenied(
                    "checkpoint restore refuses to delete the workspace root".to_owned(),
                ));
            }
            if entry.existed && !entry.copied {
                return Err(PrimeCortexError::Storage(format!(
                    "incomplete snapshot: entry {} was not fully copied (over cap); \
                     refusing destructive restore",
                    entry.rel_path
                )));
            }
            if entry.existed {
                match entry.kind.as_str() {
                    "dir" => {
                        if !staged.is_dir() {
                            return Err(PrimeCortexError::Storage(format!(
                                "incomplete snapshot: staged directory missing for {}",
                                entry.rel_path
                            )));
                        }
                    }
                    "symlink" => {
                        if entry.link_target.is_none() {
                            return Err(PrimeCortexError::Storage(format!(
                                "incomplete snapshot: symlink entry {} has no link target",
                                entry.rel_path
                            )));
                        }
                    }
                    _ => {
                        if !staged.is_file() {
                            return Err(PrimeCortexError::Storage(format!(
                                "incomplete snapshot: staged file missing for {}",
                                entry.rel_path
                            )));
                        }
                    }
                }
            }
            plans.push(Planned {
                rel: entry.rel_path.clone(),
                kind: entry.kind.clone(),
                existed: entry.existed,
                target,
                link_target: entry.link_target.clone(),
            });
        }

        // Copy the snapshot tree to staging OUTSIDE the workspace
        // before any delete phase runs. Refuse when the staging
        // would land inside a restore target (or the workspace).
        let staging = RestoreStaging::create(&cwd_canon)?;
        let outside_entries = staging.path().join("entries");
        if entries_dir.is_dir() {
            copy_tree_preserve_links(&entries_dir, &outside_entries, false)?;
        }
        for plan in &plans {
            let outside = staged_path(&outside_entries, &plan.rel)?;
            if plan.target == outside
                || outside.starts_with(&plan.target)
                || plan.target.starts_with(staging.path())
            {
                return Err(PrimeCortexError::PermissionDenied(format!(
                    "checkpoint restore refuses staging/target overlap for {}",
                    plan.rel
                )));
            }
        }

        for plan in &plans {
            let outside = staged_path(&outside_entries, &plan.rel)?;
            if !plan.existed {
                remove_path(&plan.target)?;
                continue;
            }
            match plan.kind.as_str() {
                "dir" => {
                    restore_dir_tree(&outside, &plan.target)?;
                }
                "symlink" => {
                    let link_target = plan.link_target.clone().unwrap_or_default();
                    restore_symlink(&plan.target, &link_target)?;
                }
                _ => {
                    restore_file_verified(&outside, &plan.target)?;
                }
            }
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

/// Copy one regular file within budget. Returns `false` (copied
/// nothing) when the file or the remaining budget is over cap.
/// Callers must have established via `symlink_metadata` that `src`
/// is not a symlink — this function never follows links itself
/// because `fs::copy` of a symlink would dereference it.
fn copy_file_bounded(src: &Path, dst: &Path, budget: &mut SnapshotBudget) -> Result<bool> {
    let len = std::fs::symlink_metadata(src)
        .map(|m| m.len())
        .unwrap_or(u64::MAX);
    if len > MAX_SNAPSHOT_FILE_BYTES || len > budget.total_bytes || budget.files == 0 {
        return Ok(false);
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
    Ok(true)
}

/// Recreate `src`'s symlink at `dst` (target text only, never
/// followed). On non-Unix platforms symlink creation may be
/// unavailable; the caller treats that as an incomplete snapshot.
fn create_link_entry(src: &Path, dst: &Path) -> Result<bool> {
    let target = std::fs::read_link(src).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint readlink {}: {e}", src.display()))
    })?;
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint mkdir {}: {e}", parent.display()))
        })?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, dst).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint symlink {}: {e}", dst.display()))
        })?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = target;
        Ok(false)
    }
}

/// Copy a directory tree within budget, storing symlinks as link
/// entries (never following them — a link to a file outside the
/// workspace must not pull its content into the snapshot, audit
/// 05/F-03). `.git`/`.primecortex` children are excluded by design
/// and do not count as incompleteness. Returns `false` when the
/// tree was truncated by a cap (budget exhausted or a file over
/// the size cap), so the manifest can flag the entry incomplete.
fn copy_tree_bounded(src: &Path, dst: &Path, budget: &mut SnapshotBudget) -> Result<bool> {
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
    let mut complete = true;
    for child in children {
        let name = child.file_name().unwrap_or_default();
        if name == ".git" || name == ".primecortex" {
            continue;
        }
        let target = dst.join(name);
        let meta = std::fs::symlink_metadata(&child).ok();
        match meta {
            Some(m) if m.file_type().is_symlink() => {
                if !create_link_entry(&child, &target)? {
                    complete = false;
                }
            }
            Some(m) if m.is_dir() => {
                if !copy_tree_bounded(&child, &target, budget)? {
                    complete = false;
                }
            }
            Some(_) => {
                if budget.files == 0 {
                    complete = false;
                    break;
                }
                if !copy_file_bounded(&child, &target, budget)? {
                    complete = false;
                }
            }
            None => {}
        }
    }
    Ok(complete)
}

/// Copy a tree without caps, recreating symlinks as links and never
/// descending into a linked directory. With `skip_protected`, any
/// child named `.git` or `.primecortex` (at every level) is left
/// out — used for the workspace copy phase so restore can never
/// overwrite the repository metadata or the checkpoint store.
fn copy_tree_preserve_links(src: &Path, dst: &Path, skip_protected: bool) -> Result<()> {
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
        let name = child.file_name().unwrap_or_default();
        if skip_protected && (name == ".git" || name == ".primecortex") {
            continue;
        }
        let target = dst.join(name);
        let meta = std::fs::symlink_metadata(&child).ok();
        match meta {
            Some(m) if m.file_type().is_symlink() => {
                // Recreate the link itself; never copy its target.
                let _ = remove_path(&target);
                create_link_entry(&child, &target)?;
            }
            Some(m) if m.is_dir() => {
                match std::fs::symlink_metadata(&target) {
                    Ok(tm) if !tm.is_dir() || tm.file_type().is_symlink() => {
                        remove_path(&target)?;
                    }
                    _ => {}
                }
                copy_tree_preserve_links(&child, &target, skip_protected)?;
            }
            Some(_) => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        PrimeCortexError::Storage(format!(
                            "checkpoint restore mkdir {}: {e}",
                            parent.display()
                        ))
                    })?;
                }
                match std::fs::symlink_metadata(&target) {
                    Ok(tm) if tm.is_dir() && !tm.file_type().is_symlink() => {
                        remove_path(&target)?;
                    }
                    _ => {}
                }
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

/// Delete entries inside `target_dir` that are absent from
/// `staged_dir`, recursing into shared directories. Children named
/// `.git`/`.primecortex` are always excluded so a root restore can
/// never delete repository metadata or the checkpoint store.
/// Symlinks are removed as links, never followed.
fn delete_extras(target_dir: &Path, staged_dir: &Path) -> Result<()> {
    let read = std::fs::read_dir(target_dir).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", target_dir.display()))
    })?;
    let mut children: Vec<PathBuf> = Vec::new();
    for entry in read {
        let entry = entry.map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", target_dir.display()))
        })?;
        children.push(entry.path());
    }
    children.sort();
    for child in children {
        let name = child.file_name().unwrap_or_default();
        if name == ".git" || name == ".primecortex" {
            continue;
        }
        let staged_child = staged_dir.join(name);
        let child_meta = std::fs::symlink_metadata(&child).ok();
        if std::fs::symlink_metadata(&staged_child).is_err() {
            remove_path(&child)?;
            continue;
        }
        match child_meta {
            Some(m) if m.is_dir() && !m.file_type().is_symlink() => {
                delete_extras(&child, &staged_child)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Verify every staged entry is really present at the target with
/// equal content (files byte-for-byte, links by target text).
/// Any mismatch is an error — restore must never report success
/// for content that is not actually back in place.
fn verify_tree(staged_dir: &Path, target_dir: &Path) -> Result<()> {
    let read = std::fs::read_dir(staged_dir).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", staged_dir.display()))
    })?;
    for entry in read {
        let entry = entry.map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint read dir {}: {e}", staged_dir.display()))
        })?;
        let child = entry.path();
        let name = entry.file_name();
        if name == ".git" || name == ".primecortex" {
            continue;
        }
        let target = target_dir.join(&name);
        let meta = std::fs::symlink_metadata(&child).map_err(|e| {
            PrimeCortexError::Storage(format!("checkpoint verify {}: {e}", child.display()))
        })?;
        if meta.file_type().is_symlink() {
            let want = std::fs::read_link(&child).map_err(|e| {
                PrimeCortexError::Storage(format!("checkpoint verify {}: {e}", child.display()))
            })?;
            let got = std::fs::read_link(&target).map_err(|e| {
                PrimeCortexError::Storage(format!(
                    "checkpoint restore verification failed for {}: {e}",
                    target.display()
                ))
            })?;
            if want != got {
                return Err(PrimeCortexError::Storage(format!(
                    "checkpoint restore verification failed for {}: link target differs",
                    target.display()
                )));
            }
        } else if meta.is_dir() {
            verify_tree(&child, &target)?;
        } else {
            let staged_bytes = std::fs::read(&child).map_err(|e| {
                PrimeCortexError::Storage(format!("checkpoint verify {}: {e}", child.display()))
            })?;
            let target_bytes = std::fs::read(&target).map_err(|e| {
                PrimeCortexError::Storage(format!(
                    "checkpoint restore verification failed for {}: {e}",
                    target.display()
                ))
            })?;
            if staged_bytes != target_bytes {
                return Err(PrimeCortexError::Storage(format!(
                    "checkpoint restore verification failed for {}: content differs",
                    target.display()
                )));
            }
        }
    }
    Ok(())
}

/// Restore one directory entry in sync mode: copy the staged tree
/// over the target (protected names excluded), then delete extras
/// (protected names excluded), then verify. The target directory
/// itself is never wholesale removed — a root target therefore
/// survives with `.git/` and the checkpoint store intact.
fn restore_dir_tree(staged: &Path, target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(target) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
        Ok(_) => remove_path(target)?,
        Err(_) => {}
    }
    std::fs::create_dir_all(target).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint restore dir {}: {e}", target.display()))
    })?;
    copy_tree_preserve_links(staged, target, true)?;
    delete_extras(target, staged)?;
    verify_tree(staged, target)
}

/// Restore one file entry and verify the bytes really landed.
fn restore_file_verified(staged: &Path, target: &Path) -> Result<()> {
    match std::fs::symlink_metadata(target) {
        Ok(m) if m.is_dir() && !m.file_type().is_symlink() => remove_path(target)?,
        _ => {}
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            PrimeCortexError::Storage(format!(
                "checkpoint restore parent {}: {e}",
                parent.display()
            ))
        })?;
    }
    std::fs::copy(staged, target).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint restore {}: {e}", target.display()))
    })?;
    let want = std::fs::read(staged).map_err(|e| {
        PrimeCortexError::Storage(format!("checkpoint verify {}: {e}", staged.display()))
    })?;
    let got = std::fs::read(target).map_err(|e| {
        PrimeCortexError::Storage(format!(
            "checkpoint restore verification failed for {}: {e}",
            target.display()
        ))
    })?;
    if want != got {
        return Err(PrimeCortexError::Storage(format!(
            "checkpoint restore verification failed for {}: content differs",
            target.display()
        )));
    }
    Ok(())
}

/// Restore one symlink entry as a link (never followed), replacing
/// whatever currently sits at the target path.
fn restore_symlink(target: &Path, link_target: &str) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            PrimeCortexError::Storage(format!(
                "checkpoint restore parent {}: {e}",
                parent.display()
            ))
        })?;
    }
    let _ = remove_path(target);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(link_target, target).map_err(|e| {
            PrimeCortexError::Storage(format!(
                "checkpoint restore symlink {}: {e}",
                target.display()
            ))
        })?;
        let got = std::fs::read_link(target).map_err(|e| {
            PrimeCortexError::Storage(format!(
                "checkpoint restore verification failed for {}: {e}",
                target.display()
            ))
        })?;
        if got.to_string_lossy() != link_target {
            return Err(PrimeCortexError::Storage(format!(
                "checkpoint restore verification failed for {}: link target differs",
                target.display()
            )));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = link_target;
        Err(PrimeCortexError::Unsupported(format!(
            "checkpoint symlink restore unsupported on this platform: {}",
            target.display()
        )))
    }
}

/// Join `rel` onto the staged entries dir with confinement: any
/// `..`/root component in a (possibly tampered) manifest path is
/// rejected instead of escaping the checkpoint directory.
fn staged_path(entries_dir: &Path, rel: &str) -> Result<PathBuf> {
    let mut out = entries_dir.to_path_buf();
    for component in Path::new(rel).components() {
        match component {
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(PrimeCortexError::PermissionDenied(format!(
                    "checkpoint manifest path escapes staged dir: {rel}"
                )));
            }
        }
    }
    Ok(out)
}

/// Workspace-relative paths restore must never touch: the
/// repository metadata and PrimeCortex's own store.
fn is_protected_rel(rel: &str) -> bool {
    let mut parts = Path::new(rel).components();
    matches!(parts.next(), Some(std::path::Component::Normal(p)) if p == ".git" || p == ".primecortex")
}

/// Staging directory for one restore, created **outside** the
/// workspace (system temp dir) and removed on drop. Creation is
/// refused when the temp dir resolves inside the workspace.
struct RestoreStaging {
    path: PathBuf,
}

impl RestoreStaging {
    fn create(workspace_canon: &Path) -> Result<Self> {
        let base = std::env::temp_dir();
        let base_canon = base.canonicalize().unwrap_or(base);
        // Refuse when the temp root itself is inside the workspace:
        // staging could then land in a restore target and be deleted
        // mid-restore. (The reverse — workspace inside the temp
        // root, the usual test layout — is fine: the per-restore
        // subdir below is checked separately.)
        if base_canon.starts_with(workspace_canon) {
            return Err(PrimeCortexError::PermissionDenied(
                "checkpoint restore staging would be inside the workspace".to_owned(),
            ));
        }
        let path = base_canon.join(format!(
            "pc-checkpoint-restore-{}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
            random_suffix()
        ));
        std::fs::create_dir_all(&path).map_err(|e| {
            PrimeCortexError::Storage(format!(
                "checkpoint restore staging {}: {e}",
                path.display()
            ))
        })?;
        let canon = path.canonicalize().unwrap_or(path);
        if canon.starts_with(workspace_canon) {
            let _ = std::fs::remove_dir_all(&canon);
            return Err(PrimeCortexError::PermissionDenied(
                "checkpoint restore staging would be inside the workspace".to_owned(),
            ));
        }
        Ok(Self { path: canon })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RestoreStaging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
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

/// Workspace hygiene (T25 item 6): when PrimeCortex is about to
/// create `<workspace>/.primecortex/` (checkpoints, worktrees)
/// inside a git repository, add the workspace-relative
/// `.primecortex/` pattern to that repo's `.git/info/exclude`
/// exactly once. The tracked `.gitignore` is never edited, linked
/// worktrees resolve through the gitfile + `commondir`, and a
/// workspace outside any repository writes nothing. Returns
/// `true` when a line was added.
pub fn ensure_primecortex_excluded(workspace: &Path) -> Result<bool> {
    let storage = |what: &str, e: std::io::Error| {
        PrimeCortexError::Storage(format!("primecortex exclude {what}: {e}"))
    };
    let start = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    for ancestor in start.ancestors() {
        let marker = ancestor.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&marker) else {
            continue;
        };
        let git_dir = if meta.is_dir() {
            marker.clone()
        } else {
            // Linked worktree / submodule gitfile: `gitdir: <path>`.
            let text = std::fs::read_to_string(&marker).map_err(|e| storage("read gitfile", e))?;
            let Some(raw) = text
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("gitdir:"))
                .map(str::trim)
                .filter(|r| !r.is_empty())
            else {
                return Ok(false);
            };
            let target = PathBuf::from(raw);
            if target.is_absolute() {
                target
            } else {
                ancestor.join(target)
            }
        };
        // Linked worktrees keep shared state in the common dir.
        let common = match std::fs::read_to_string(git_dir.join("commondir")) {
            Ok(raw) => {
                let rel = PathBuf::from(raw.trim());
                let joined = if rel.is_absolute() {
                    rel
                } else {
                    git_dir.join(rel)
                };
                joined.canonicalize().unwrap_or(joined)
            }
            Err(_) => git_dir.clone(),
        };
        let rel = start.strip_prefix(ancestor).unwrap_or(Path::new(""));
        let pattern = if rel.as_os_str().is_empty() {
            ".primecortex/".to_owned()
        } else {
            let rel_slash = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            format!("{rel_slash}/.primecortex/")
        };
        let exclude = common.join("info").join("exclude");
        let existing = std::fs::read_to_string(&exclude).unwrap_or_default();
        let bare = pattern.trim_end_matches('/');
        if existing
            .lines()
            .any(|l| l.trim() == pattern || l.trim() == bare)
        {
            return Ok(false);
        }
        if let Some(parent) = exclude.parent() {
            std::fs::create_dir_all(parent).map_err(|e| storage("create info dir", e))?;
        }
        let mut content = existing.clone();
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&pattern);
        content.push('\n');
        std::fs::write(&exclude, content).map_err(|e| storage("write exclude", e))?;
        return Ok(true);
    }
    Ok(false)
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
/// its JSON arguments: `fs.write`/`fs.edit`/`fs.delete` → `path`;
/// `fs.move` → source + destination (`from`/`source`/`path` and
/// `to`/`destination`/`new_path`/`target`, whichever present);
/// `git.commit` →
/// `paths[]` (empty when committing staged changes — the whole
/// workspace root is snapshotted then, bounded by the copy caps).
#[must_use]
pub fn affected_paths(tool: &str, arguments: &serde_json::Value) -> Vec<String> {
    match tool {
        "fs.write" | "fs.edit" | "fs.delete" => arguments
            .get("path")
            .and_then(|v| v.as_str())
            .map(|p| vec![p.to_owned()])
            .unwrap_or_default(),
        "fs.move" => {
            let mut paths = Vec::new();
            for name in ["from", "source", "path"] {
                if let Some(p) = arguments.get(name).and_then(|v| v.as_str()) {
                    paths.push(p.to_owned());
                    break;
                }
            }
            for name in ["to", "destination", "new_path", "target"] {
                if let Some(p) = arguments.get(name).and_then(|v| v.as_str()) {
                    paths.push(p.to_owned());
                    break;
                }
            }
            paths
        }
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
    fn delete_then_rollback_restores_file_and_move_round_trips() {
        let ws = temp_workspace("restore-delete-move");
        std::fs::write(ws.join("gone.txt"), "precious").expect("seed gone");
        std::fs::write(ws.join("a.txt"), "A").expect("seed a");
        let store = CheckpointStore::new(&ws);
        // fs.delete: snapshot via affected_paths, delete, restore.
        let del_paths = affected_paths("fs.delete", &serde_json::json!({"path": "gone.txt"}));
        let manifest = store
            .snapshot("sdel", "fs.delete", &del_paths)
            .expect("snapshot delete");
        std::fs::remove_file(ws.join("gone.txt")).expect("delete");
        store.restore("sdel", &manifest.id).expect("restore delete");
        assert_eq!(
            std::fs::read_to_string(ws.join("gone.txt")).expect("restored"),
            "precious",
            "checkpoint restore after delete must bring the file back"
        );
        // fs.move: snapshot source+destination, rename, restore.
        let mv_paths = affected_paths(
            "fs.move",
            &serde_json::json!({"from": "a.txt", "to": "b.txt"}),
        );
        assert_eq!(mv_paths, vec!["a.txt".to_owned(), "b.txt".to_owned()]);
        let manifest = store
            .snapshot("smv", "fs.move", &mv_paths)
            .expect("snapshot move");
        std::fs::rename(ws.join("a.txt"), ws.join("b.txt")).expect("move");
        store.restore("smv", &manifest.id).expect("restore move");
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).expect("a"), "A");
        assert!(
            !ws.join("b.txt").exists(),
            "moved-away destination must be rolled back"
        );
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
            affected_paths("fs.delete", &serde_json::json!({"path": "gone.txt"})),
            vec!["gone.txt".to_owned()]
        );
        assert_eq!(
            affected_paths(
                "fs.move",
                &serde_json::json!({"from": "a.txt", "to": "b.txt"})
            ),
            vec!["a.txt".to_owned(), "b.txt".to_owned()]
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

    #[test]
    fn dot_restore_preserves_git_and_checkpoint_store() {
        let ws = temp_workspace("restore-dot");
        std::fs::create_dir_all(ws.join(".git")).expect("git dir");
        std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/main").expect("git marker");
        std::fs::write(ws.join("a.txt"), "v1").expect("seed a");
        let store = CheckpointStore::new(&ws);
        let manifest = store
            .snapshot("sdot", "git.commit", &[".".to_owned()])
            .expect("snapshot");
        assert_eq!(manifest.entries.len(), 1);
        assert_eq!(manifest.entries[0].rel_path, ".");
        assert!(
            manifest.entries[0].copied,
            "small workspace must snapshot complete"
        );
        // Mutate after the snapshot, including inside .git.
        std::fs::write(ws.join("a.txt"), "v2 mutated").expect("mutate a");
        std::fs::write(ws.join("b.txt"), "created after").expect("create b");
        std::fs::write(ws.join(".git/HEAD"), "ref: refs/heads/tampered").expect("tamper git");
        store.restore("sdot", &manifest.id).expect("restore dot");
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).expect("a"), "v1");
        assert!(
            !ws.join("b.txt").exists(),
            "post-snapshot extra must be gone"
        );
        // .git must be untouched (neither deleted nor overwritten)…
        assert_eq!(
            std::fs::read_to_string(ws.join(".git/HEAD")).expect("git marker"),
            "ref: refs/heads/tampered",
            ".git must be excluded from restore delete/copy phases"
        );
        // …and the checkpoint store itself must survive + stay listable.
        let listed = store.list("sdot").expect("list after dot restore");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, manifest.id);
        assert!(ws.join(".git").is_dir());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(unix)]
    #[test]
    fn interior_symlink_to_outside_is_stored_as_link_not_content() {
        let ws = temp_workspace("symlink-out");
        let outside = temp_workspace("symlink-secret");
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "TOPSECRET-OUTSIDE").expect("secret");
        let data = ws.join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        std::fs::write(data.join("real.txt"), "real v1").expect("real");
        std::os::unix::fs::symlink(&secret, data.join("leak")).expect("symlink leak");
        let store = CheckpointStore::new(&ws);
        let manifest = store
            .snapshot("ssym", "fs.write", &["data".to_owned()])
            .expect("snapshot");
        // The staged leak must be a link entry, never a content copy.
        let staged_leak = store
            .root("ssym")
            .join(&manifest.id)
            .join("entries/data/leak");
        let staged_meta = std::fs::symlink_metadata(&staged_leak).expect("staged leak exists");
        assert!(
            staged_meta.file_type().is_symlink(),
            "interior symlink must be stored as a link, not dereferenced content"
        );
        assert_eq!(
            std::fs::read_link(&staged_leak).expect("link target"),
            secret,
            "link target text is preserved verbatim"
        );
        // No staged regular file may contain the outside secret.
        fn assert_no_secret(dir: &Path) {
            for entry in std::fs::read_dir(dir).expect("read staged") {
                let entry = entry.expect("entry");
                let path = entry.path();
                let meta = std::fs::symlink_metadata(&path).expect("meta");
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    assert_no_secret(&path);
                } else {
                    let content = std::fs::read_to_string(&path).expect("staged content");
                    assert!(
                        !content.contains("TOPSECRET-OUTSIDE"),
                        "outside secret must not be copied into the snapshot: {}",
                        path.display()
                    );
                }
            }
        }
        assert_no_secret(&store.root("ssym").join(&manifest.id).join("entries"));
        // Mutate real file + replace the link with a regular file;
        // restore must bring back content and the link-as-link.
        std::fs::write(data.join("real.txt"), "real v2").expect("mutate real");
        std::fs::remove_file(data.join("leak")).expect("remove leak");
        std::fs::write(data.join("leak"), "now a regular file").expect("regular leak");
        store.restore("ssym", &manifest.id).expect("restore");
        assert_eq!(
            std::fs::read_to_string(data.join("real.txt")).expect("real"),
            "real v1"
        );
        let restored_meta = std::fs::symlink_metadata(data.join("leak")).expect("restored leak");
        assert!(
            restored_meta.file_type().is_symlink(),
            "link restored as link"
        );
        assert_eq!(std::fs::read_link(data.join("leak")).expect("link"), secret);
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn incomplete_snapshot_refuses_destructive_restore() {
        let ws = temp_workspace("incomplete");
        let dir = ws.join("big");
        std::fs::create_dir_all(&dir).expect("mkdir");
        for i in 0..(MAX_SNAPSHOT_FILES + 5) {
            std::fs::write(dir.join(format!("f{i:03}.txt")), format!("content {i}"))
                .expect("seed file");
        }
        let store = CheckpointStore::new(&ws);
        let manifest = store
            .snapshot("sinc", "fs.write", &["big".to_owned()])
            .expect("snapshot");
        assert!(
            !manifest.entries[0].copied,
            "over-cap snapshot must be flagged incomplete in the manifest"
        );
        std::fs::write(dir.join("f000.txt"), "MUTATED").expect("mutate");
        std::fs::write(dir.join("extra.txt"), "extra").expect("extra");
        let err = store
            .restore("sinc", &manifest.id)
            .expect_err("restore must refuse");
        assert!(
            err.to_string().contains("incomplete snapshot"),
            "honest incomplete error expected, got: {err}"
        );
        // Nothing destructive may have run.
        assert_eq!(
            std::fs::read_to_string(dir.join("f000.txt")).expect("mutated stays"),
            "MUTATED",
            "refused restore must not touch the tree"
        );
        assert!(
            dir.join("extra.txt").exists(),
            "extras must survive a refused restore"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn missing_staged_file_fails_restore_and_leaves_target_untouched() {
        let ws = temp_workspace("missing-staged");
        let target = ws.join("note.txt");
        std::fs::write(&target, "v1").expect("seed");
        let store = CheckpointStore::new(&ws);
        let manifest = store
            .snapshot("smiss", "fs.write", &["note.txt".to_owned()])
            .expect("snapshot");
        std::fs::write(&target, "v2 mutated").expect("mutate");
        // Simulate a torn/incomplete snapshot: staged copy gone.
        let staged = store
            .root("smiss")
            .join(&manifest.id)
            .join("entries/note.txt");
        std::fs::remove_file(&staged).expect("remove staged");
        let err = store
            .restore("smiss", &manifest.id)
            .expect_err("restore must fail");
        assert!(
            err.to_string().contains("incomplete snapshot"),
            "missing staged content must be an honest error, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("target untouched"),
            "v2 mutated"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn exclude_line_added_exactly_once_in_git_repo() {
        let ws = temp_workspace("exclude-repo");
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(["init", "-q"])
            .status()
            .expect("git init");
        assert!(status.success(), "git init must succeed");
        // Direct helper: first call adds, second is a no-op.
        assert!(
            ensure_primecortex_excluded(&ws).expect("exclude"),
            "first call adds the line"
        );
        assert!(
            !ensure_primecortex_excluded(&ws).expect("exclude again"),
            "second call adds nothing"
        );
        // A snapshot (the real .primecortex creator) also stays at
        // exactly one line and never edits a tracked .gitignore.
        let store = CheckpointStore::new(&ws);
        std::fs::write(ws.join("a.txt"), "v1").expect("seed");
        store
            .snapshot("sexcl", "fs.write", &["a.txt".to_owned()])
            .expect("snapshot");
        let exclude = std::fs::read_to_string(ws.join(".git/info/exclude")).expect("exclude file");
        assert_eq!(
            exclude
                .lines()
                .filter(|l| l.trim() == ".primecortex/")
                .count(),
            1,
            "exactly one exclude line: {exclude:?}"
        );
        assert!(
            !ws.join(".gitignore").exists(),
            "tracked .gitignore must never be created/edited"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn exclude_helper_writes_nothing_outside_a_repo() {
        let ws = temp_workspace("exclude-nonrepo");
        assert!(
            !ensure_primecortex_excluded(&ws).expect("exclude"),
            "non-repo workspace adds nothing"
        );
        assert!(!ws.join(".git").exists(), "no .git may be fabricated");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn legacy_manifest_without_new_fields_still_restores() {
        let ws = temp_workspace("legacy-manifest");
        std::fs::write(ws.join("old.txt"), "legacy v1").expect("seed");
        let store = CheckpointStore::new(&ws);
        // Hand-build a pre-flag manifest + staged copy, exactly as
        // an older binary would have written them (no `copied`, no
        // `link_target` fields).
        let dir = store.root("slegacy").join("1700000000-legacy");
        std::fs::create_dir_all(dir.join("entries")).expect("entries dir");
        std::fs::write(dir.join("entries/old.txt"), "legacy v1").expect("staged");
        let legacy = r#"{
          "session": "slegacy",
          "id": "1700000000-legacy",
          "created_at": 1700000000,
          "trigger_tool": "fs.write",
          "entries": [
            {"rel_path": "old.txt", "kind": "file", "existed": true}
          ]
        }"#;
        std::fs::write(dir.join(MANIFEST_NAME), legacy).expect("legacy manifest");
        std::fs::write(ws.join("old.txt"), "mutated").expect("mutate");
        store
            .restore("slegacy", "1700000000-legacy")
            .expect("legacy restore");
        assert_eq!(
            std::fs::read_to_string(ws.join("old.txt")).expect("restored"),
            "legacy v1"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn prune_oldest_keeps_newest_and_caps_retention() {
        // CORE-12: snapshots accumulate forever without pruning.
        // `prune_oldest` must remove the oldest dirs past the cap
        // and never the newest snapshot.
        let ws = temp_workspace("checkpoint-prune");
        let store = CheckpointStore::new(&ws);
        std::fs::write(ws.join("a.txt"), "v1").expect("seed");
        let mut manifests = Vec::new();
        for _ in 0..3 {
            manifests.push(
                store
                    .snapshot("sess-prune", "fs.write", &["a.txt".to_owned()])
                    .expect("snapshot"),
            );
        }
        let newest = manifests.last().expect("manifest").id.clone();
        let removed = store
            .prune_oldest("sess-prune", &newest, 2)
            .expect("prune");
        assert_eq!(removed, 1, "one oldest snapshot pruned past cap 2");
        let root = store.root("sess-prune");
        let remaining: Vec<String> = std::fs::read_dir(&root)
            .expect("root")
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .collect();
        assert_eq!(remaining.len(), 2, "cap retained: {remaining:?}");
        assert!(remaining.contains(&newest), "newest never pruned");
        let _ = std::fs::remove_dir_all(&ws);
    }
}
