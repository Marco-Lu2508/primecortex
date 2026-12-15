//! Blocking filesystem/git helpers for the TUI, run off the event
//! loop via `spawn_blocking` (see `runtime`).
//!
//! File previews are confined to the workspace root exactly like the
//! web workspace reader (`web/routes/workspace.rs`): both the root
//! and the target are canonicalized (so symlinks resolve) and the
//! target must stay under the root.

use std::path::{Path, PathBuf};

/// Byte cap for one file preview (matches the previous inline read).
pub const PREVIEW_MAX_BYTES: usize = 16_384;
/// Char cap for a git-diff preview (matches the previous inline read).
pub const DIFF_MAX_CHARS: usize = 16_000;

/// Resolve `rel` under `root`, refusing anything that escapes.
///
/// Canonicalizes both sides (symlink-safe) like the web workspace
/// reader. Absolute `rel` values are joined by `Path::join`
/// semantics (absolute replaces), then still confined by the
/// canonical prefix check.
pub fn confined_preview_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let root =
        std::fs::canonicalize(root).map_err(|e| format!("workspace root unavailable: {e}"))?;
    let target = std::fs::canonicalize(root.join(rel))
        .map_err(|e| format!("cannot resolve {rel:?}: {e}"))?;
    if !target.starts_with(&root) {
        return Err(format!("path {rel:?} escapes the workspace"));
    }
    Ok(target)
}

fn git_output(root: &Path, args: &[&str]) -> String {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// Read a confined file preview: `(display_path, content, git_status)`.
/// Never panics; read/confine failures come back as content text,
/// matching the previous inline behaviour's honest error line.
#[must_use]
pub fn read_file_preview(root: &Path, rel: &str) -> (String, String, String) {
    let content = match confined_preview_path(root, rel) {
        Ok(full) => match std::fs::File::open(&full) {
            // CLI-32: bounded read — at most the preview cap ever
            // enters memory (never the whole file).
            Ok(file) => {
                use std::io::Read as _;
                let mut bytes = Vec::new();
                match file
                    .take(u64::try_from(PREVIEW_MAX_BYTES).unwrap_or(u64::MAX))
                    .read_to_end(&mut bytes)
                {
                    Ok(_) => String::from_utf8_lossy(&bytes).into_owned(),
                    Err(e) => format!("failed to read {}: {e}", root.join(rel).display()),
                }
            }
            Err(e) => format!("failed to read {}: {e}", root.join(rel).display()),
        },
        Err(e) => format!("failed to read {rel}: {e}"),
    };
    let git_status = git_output(root, &["status", "-s"]);
    (rel.to_owned(), content, git_status)
}

/// Read the unstaged git diff preview: `(content, git_status)`.
/// Empty diffs report the clean-tree note (previous behaviour).
#[must_use]
pub fn read_git_diff(root: &Path) -> (String, String) {
    let diff = git_output(root, &["diff", "--no-color"]);
    let content = if diff.trim().is_empty() {
        "(working tree clean — no unstaged git diff)".to_owned()
    } else {
        diff.chars().take(DIFF_MAX_CHARS).collect()
    };
    let git_status = git_output(root, &["status", "--short"]);
    (content, git_status)
}

/// Collect up to `limit` workspace-relative file paths (skips the
/// usual build/dependency directories). Moved from `runtime` so the
/// hub refresh can run it on a blocking thread.
#[must_use]
pub fn collect_workspace_files(root: &Path, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    // CLI-32: visited canonical dirs (cycle-safe) and never descend
    // into symlinked directories (names outside the root, unbounded
    // path growth on link cycles).
    let mut visited: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    while let Some(dir) = stack.pop() {
        if let Ok(canon) = std::fs::canonicalize(&dir)
            && !visited.insert(canon)
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, ".git" | "target" | "node_modules" | ".venv" | "dist") {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                if p.is_dir() {
                    continue;
                }
                if let Ok(rel) = p.strip_prefix(root) {
                    out.push(rel.to_string_lossy().into_owned());
                    if out.len() >= limit {
                        out.sort();
                        return out;
                    }
                }
                continue;
            }
            if file_type.is_dir() {
                stack.push(p);
            } else if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.to_string_lossy().into_owned());
                if out.len() >= limit {
                    out.sort();
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("pc-tui-preview-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("mkdir");
        root
    }

    #[test]
    fn preview_reads_inside_workspace_and_caps_bytes() {
        let root = temp_root("inside");
        std::fs::write(root.join("a.txt"), "hello preview").expect("write");
        let (path, content, _status) = read_file_preview(&root, "a.txt");
        assert_eq!(path, "a.txt");
        assert_eq!(content, "hello preview");

        std::fs::write(root.join("big.txt"), "x".repeat(20_000)).expect("write big");
        let (_p, capped, _s) = read_file_preview(&root, "big.txt");
        assert_eq!(capped.len(), PREVIEW_MAX_BYTES);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn preview_refuses_parent_escape_absolute_and_missing() {
        let root = temp_root("escape");
        std::fs::write(root.join("a.txt"), "inside").expect("write");
        let outside =
            std::env::temp_dir().join(format!("pc-tui-outside-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&outside, "secret outside").expect("write outside");

        // `../` traversal to a real file outside the root.
        let rel = format!(
            "../{}",
            outside.file_name().expect("name").to_string_lossy()
        );
        let (_p, content, _s) = read_file_preview(&root, &rel);
        assert!(content.contains("escapes the workspace"), "{content}");
        assert!(!content.contains("secret outside"), "{content}");

        // Absolute path outside the root.
        let abs = outside.to_string_lossy().into_owned();
        let (_p, content, _s) = read_file_preview(&root, &abs);
        assert!(content.contains("escapes the workspace"), "{content}");

        // Missing file: honest error text, no panic.
        let (_p, content, _s) = read_file_preview(&root, "nope.txt");
        assert!(content.starts_with("failed to read"), "{content}");

        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn preview_refuses_symlink_escape() {
        let root = temp_root("symlink");
        let outside =
            std::env::temp_dir().join(format!("pc-tui-link-target-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&outside, "linked secret").expect("write target");
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).expect("symlink");
        let (_p, content, _s) = read_file_preview(&root, "link.txt");
        assert!(content.contains("escapes the workspace"), "{content}");
        assert!(!content.contains("linked secret"), "{content}");
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(all(test, unix))]
mod symlink_collect_tests {
    use super::collect_workspace_files;

    /// CLI-32: symlinked directories are never descended (no
    /// outside-root names, no cycle hang).
    #[test]
    fn collect_skips_symlinked_dirs_and_cycles() {
        let base =
            std::env::temp_dir().join(format!("pc-cli32-{}", uuid::Uuid::new_v4()));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(root.join("real.txt"), "real").expect("real");
        std::fs::write(outside.join("secret.txt"), "secret").expect("secret");
        std::os::unix::fs::symlink(&outside, root.join("linkdir")).expect("linkdir");
        std::os::unix::fs::symlink(&root, root.join("loop")).expect("loop");
        let files = collect_workspace_files(&root, 100);
        assert_eq!(files, vec!["real.txt".to_owned()], "files: {files:?}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
