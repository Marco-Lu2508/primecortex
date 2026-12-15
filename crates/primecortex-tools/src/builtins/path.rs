//! Shared path confinement, argument extraction and output helpers.
//!
//! Every built-in tool resolves user-supplied paths through
//! [`resolve_confined`] before touching the filesystem. The resolver
//! canonicalizes the deepest existing ancestor (following symlinks) and
//! then applies the remaining components logically, so escapes via `..`,
//! absolute paths or symlinked directories are rejected even when the
//! final target does not exist yet (the `fs.write` case).

use primecortex_types::{PrimeCortexError, Result};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt as _;

/// Canonical workspace root for `cwd`.
pub(crate) fn workspace_root(cwd: &str) -> Result<PathBuf> {
    Path::new(cwd).canonicalize().map_err(|e| {
        PrimeCortexError::InvalidInput(format!("working directory {cwd} is not accessible: {e}"))
    })
}

/// Resolve `path` inside `cwd`, rejecting any escape from the workspace.
pub(crate) fn resolve_confined(cwd: &str, path: &str) -> Result<PathBuf> {
    if path.trim().is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "path must not be empty".to_owned(),
        ));
    }
    let denied = || PrimeCortexError::PermissionDenied(format!("path escapes workspace: {path}"));
    let base = workspace_root(cwd)?;
    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        base.join(path)
    };
    for ancestor in candidate.ancestors() {
        let Ok(canon_ancestor) = ancestor.canonicalize() else {
            continue;
        };
        let Ok(remainder) = candidate.strip_prefix(ancestor) else {
            continue;
        };
        let mut resolved = canon_ancestor;
        for component in remainder.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(part) => resolved.push(part),
                Component::RootDir | Component::Prefix(_) => return Err(denied()),
            }
        }
        return if resolved.starts_with(&base) {
            Ok(resolved)
        } else {
            Err(denied())
        };
    }
    Err(PrimeCortexError::Storage(format!(
        "cannot resolve path: {path}"
    )))
}

/// Resolve `path` inside `cwd` and additionally refuse any `.git`
/// component (case-insensitive) in the workspace-relative path.
/// This is the writer-side resolver: writing into `.git/config` or
/// `.git/hooks/` would turn the next operator git invocation into
/// code execution, so every mutating writer (fs.write/fs.edit,
/// screenshot/media output paths) must go through here instead of
/// [`resolve_confined`] alone.
pub(crate) fn resolve_confined_no_git(cwd: &str, path: &str) -> Result<PathBuf> {
    let full = resolve_confined(cwd, path)?;
    let base = workspace_root(cwd)?;
    let rel = full.strip_prefix(&base).unwrap_or(&full);
    if rel.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(".git"))
    }) {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "refusing path inside .git: {path}"
        )));
    }
    Ok(full)
}

/// Path of `path` relative to `base`, with `/` separators (`.` for base).
pub(crate) fn relative_display(base: &Path, path: &Path) -> String {
    let Ok(rel) = path.strip_prefix(base) else {
        return path.to_string_lossy().replace('\\', "/");
    };
    slash_path(rel)
}

/// Join path components with `/` regardless of platform separator.
pub(crate) fn slash_path(path: &Path) -> String {
    if path.as_os_str().is_empty() {
        return ".".to_owned();
    }
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Required string argument.
pub(crate) fn required_string(arguments: &serde_json::Value, name: &str) -> Result<String> {
    arguments
        .get(name)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| PrimeCortexError::InvalidInput(format!("requires string argument `{name}`")))
}

/// Optional string argument (present but non-string is an error).
pub(crate) fn optional_string(arguments: &serde_json::Value, name: &str) -> Result<Option<String>> {
    match arguments.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value.as_str().map(|s| Some(s.to_owned())).ok_or_else(|| {
            PrimeCortexError::InvalidInput(format!("argument `{name}` must be a string"))
        }),
    }
}

/// Optional boolean argument with a default.
pub(crate) fn optional_bool(
    arguments: &serde_json::Value,
    name: &str,
    default: bool,
) -> Result<bool> {
    match arguments.get(name) {
        None | Some(serde_json::Value::Null) => Ok(default),
        Some(value) => value.as_bool().ok_or_else(|| {
            PrimeCortexError::InvalidInput(format!("argument `{name}` must be a boolean"))
        }),
    }
}

/// Optional non-negative integer argument.
pub(crate) fn optional_usize(arguments: &serde_json::Value, name: &str) -> Result<Option<usize>> {
    match arguments.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => {
            let n = value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput(format!(
                        "argument `{name}` must be a non-negative integer"
                    ))
                })?;
            Ok(Some(n))
        }
    }
}

/// Truncate `text` to roughly `max_chars` characters (head + tail window
/// with an explicit marker). Returns the text and whether it was cut.
pub(crate) fn truncate_middle(text: &str, max_chars: usize) -> (String, bool) {
    let total = text.chars().count();
    if total <= max_chars {
        return (text.to_owned(), false);
    }
    let budget = max_chars.saturating_sub(40);
    let head = budget / 2;
    let tail = budget - head;
    let head_text: String = text.chars().take(head).collect();
    let tail_text: String = text.chars().skip(total - tail).collect();
    let omitted = total - head - tail;
    (
        format!("{head_text}\n[... truncated {omitted} characters ...]\n{tail_text}"),
        true,
    )
}

/// Truncate a single line to `max_chars` characters plus an ellipsis.
pub(crate) fn truncate_line(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!("{kept}…")
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `content` to `path` atomically: write a temp file in the same
/// directory, sync it, then rename over the target. Parent directories
/// are created. Existing file permissions are preserved where possible.
pub(crate) async fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        PrimeCortexError::InvalidInput(format!("path has no parent: {}", path.display()))
    })?;
    tokio::fs::create_dir_all(parent).await?;
    if path.is_dir() {
        return Err(PrimeCortexError::InvalidInput(format!(
            "{} is a directory",
            path.display()
        )));
    }
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(
        ".primecortex-tmp-{}-{counter}-{nanos}",
        std::process::id()
    ));
    let attempt = async {
        let mut file = tokio::fs::File::create(&tmp).await?;
        file.write_all(content).await?;
        file.sync_all().await?;
        if let Ok(meta) = tokio::fs::metadata(path).await {
            let _ = tokio::fs::set_permissions(&tmp, meta.permissions()).await;
        }
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if attempt.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    attempt.map_err(PrimeCortexError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pc-path-test-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.canonicalize().expect("canonical temp dir")
    }

    #[test]
    fn resolves_inside_including_missing_parents() {
        let base = temp_base("inside");
        let cwd = base.to_string_lossy().into_owned();
        let got = resolve_confined(&cwd, "a/b/../c.txt").expect("inside must resolve");
        assert_eq!(got, base.join("a/c.txt"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_parent_escape_for_missing_file() {
        let base = temp_base("escape");
        let cwd = base.to_string_lossy().into_owned();
        let err = resolve_confined(&cwd, "../outside.txt").expect_err("must reject");
        assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
        let err = resolve_confined(&cwd, "/etc/passwd").expect_err("must reject");
        assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let base = temp_base("symlink");
        let outside = temp_base("outside");
        std::os::unix::fs::symlink(&outside, base.join("link")).expect("symlink");
        let cwd = base.to_string_lossy().into_owned();
        let err = resolve_confined(&cwd, "link/evil.txt").expect_err("must reject");
        assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn truncation_keeps_head_tail_and_marker() {
        let long = "0123456789".repeat(100);
        let (cut, was_cut) = truncate_middle(&long, 100);
        assert!(was_cut);
        assert!(cut.contains("truncated"));
        assert!(cut.starts_with("0123456789"));
        assert!(cut.ends_with("0123456789"));
        let (same, was_cut) = truncate_middle("short", 100);
        assert!(!was_cut);
        assert_eq!(same, "short");
    }
}
