//! Recursive directory walk with rough `.gitignore` support.
//!
//! Respect layer (deliberately coarse, documented honestly):
//! - `.git/` directories are always skipped (VCS internals).
//! - `.gitignore` files are read per directory; patterns `name`,
//!   `name/`, `/anchored`, `dir/file`, `*.ext`, `**` / `*` wildcards and
//!   `!` negations are honored. Negation re-includes when the parent
//!   directory itself was eligible; git's rule "cannot re-include a file
//!   inside an excluded directory" is approximated by pruning excluded
//!   directories, except negations that target a direct child file.
//! - Hidden files (dotfiles) other than `.gitignore` itself are listed
//!   only when they match an explicit negation; this keeps noise down
//!   but is a deviation from git. `fs.ls` shows them explicitly instead
//!   (it does not use this walker with the hidden filter on).
//!
//! The walker is `std`-only and iterative: a simple stack of
//! (dir, ignore-stack) entries, sorted output for determinism.

use super::glob::glob_match;
use super::path::slash_path;
use std::path::{Path, PathBuf};

/// One directory entry found by the walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WalkEntry {
    /// Absolute (canonical-root-relative) path.
    pub path: PathBuf,
    /// Whether the entry is a directory.
    pub is_dir: bool,
}

/// Options for [`walk`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct WalkOptions {
    /// Skip hidden entries (dotfiles/dot-dirs), `.gitignore` included.
    pub skip_hidden: bool,
    /// Collect files only (directories still descended into).
    pub files_only: bool,
    /// Maximum entries returned; walking stops once reached.
    pub max_entries: usize,
}

impl WalkOptions {
    /// Search defaults: hide dotfiles, files only, generous cap.
    pub(crate) const fn search() -> Self {
        Self {
            skip_hidden: true,
            files_only: true,
            max_entries: 5_000,
        }
    }
}

/// A single `.gitignore` pattern, pre-parsed.
#[derive(Debug, Clone)]
struct IgnoreRule {
    /// Pattern with leading `/` stripped; trailing `/` recorded separately.
    pattern: String,
    /// Pattern ended with `/`: directories only.
    dir_only: bool,
    /// Pattern was anchored (contains `/` besides a trailing one).
    anchored: bool,
    /// Pattern starts with `**/` or contains `**`.
    has_double_star: bool,
    /// Negation pattern (`!...`).
    negated: bool,
}

impl IgnoreRule {
    fn parse(line: &str) -> Option<Self> {
        let mut text = line.trim_end();
        if text.is_empty() || text.starts_with('#') {
            return None;
        }
        let mut negated = false;
        if let Some(rest) = text.strip_prefix("!") {
            negated = true;
            text = rest;
        }
        if text.is_empty() {
            return None;
        }
        let dir_only = text.ends_with('/');
        let trimmed = text.trim_end_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let anchored = trimmed.contains('/');
        let pattern = trimmed.trim_start_matches('/').to_owned();
        let has_double_star = pattern.contains("**");
        Some(Self {
            pattern,
            dir_only,
            anchored,
            has_double_star,
            negated,
        })
    }

    /// Whether this rule matches `rel` (slash path relative to the
    /// directory containing the `.gitignore`, `""` for that dir itself).
    fn matches(&self, rel: &str, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        if rel.is_empty() {
            return false;
        }
        let target = if self.anchored {
            rel
        } else {
            rel.rsplit('/').next().unwrap_or(rel)
        };
        glob_match(&self.pattern, target, self.has_double_star)
            || (self.anchored && self.has_double_star && glob_match(&self.pattern, rel, true))
    }
}

/// Ignore rules layered for one walked directory.
#[derive(Debug, Clone, Default)]
struct IgnoreStack {
    /// (directory the rules belong to, rules) — shallowest first.
    layers: Vec<(PathBuf, Vec<IgnoreRule>)>,
}

impl IgnoreStack {
    fn push_dir(&mut self, dir: &Path) {
        let path = dir.join(".gitignore");
        // A symlinked .gitignore is not honored (its target could be
        // anywhere); walker entries are symlink-free by construction.
        if std::fs::symlink_metadata(&path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            return;
        };
        let rules: Vec<_> = content.lines().filter_map(IgnoreRule::parse).collect();
        if !rules.is_empty() {
            self.layers.push((dir.to_path_buf(), rules));
        }
    }

    fn child(&self, dir: &Path) -> Self {
        let mut next = self.clone();
        next.push_dir(dir);
        next
    }

    /// Last matching rule decides; returns true when ignored.
    fn is_ignored(&self, root: &Path, path: &Path, is_dir: bool) -> bool {
        let mut ignored = false;
        for (base, rules) in &self.layers {
            let Ok(rel_to_base) = path.strip_prefix(base) else {
                continue;
            };
            let rel = slash_path(rel_to_base);
            if rel.is_empty() {
                continue;
            }
            for rule in rules {
                if rule.matches(&rel, is_dir) {
                    ignored = !rule.negated;
                }
            }
            let _ = root;
        }
        ignored
    }

    /// Whether any negation rule (in any layer) could re-include a
    /// direct child file of `path` — used to avoid pruning a directory
    /// that only exists to hold a negated file.
    fn has_negation_for_child(&self, path: &Path) -> bool {
        self.layers.iter().any(|(_, rules)| {
            rules.iter().any(|r| {
                r.negated
                    && !r.dir_only
                    && (r.anchored || r.pattern.contains('*') || r.pattern.contains('?'))
            })
        }) && !path.as_os_str().is_empty()
    }
}

/// Walk `root` recursively, returning entries sorted by path.
///
/// Hidden entries are skipped when `options.skip_hidden` is set (except
/// that a name matched by an explicit negation is still included).
/// `.git` is always skipped. Symlinks are never followed or returned:
/// a symlink (to a file or a directory, inside or outside the root) is
/// skipped entirely, so a walker consumer that opens returned paths
/// can never be led out of the root through a planted link.
pub(crate) fn walk(root: &Path, options: WalkOptions) -> Vec<WalkEntry> {
    let mut out: Vec<WalkEntry> = Vec::new();
    let mut stack: Vec<(PathBuf, IgnoreStack)> = Vec::new();
    let mut root_stack = IgnoreStack::default();
    root_stack.push_dir(root);
    stack.push((root.to_path_buf(), root_stack));

    while let Some((dir, ignores)) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = read.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        // Push subdirectories in reverse so traversal is deterministic.
        let mut subdirs: Vec<(PathBuf, IgnoreStack)> = Vec::new();
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let file_type = entry.file_type().ok();
            // Never follow or return symlinks: `DirEntry::file_type`
            // does not traverse the link, so a symlink-to-file would
            // otherwise be classified as a plain file and a later
            // `fs::read` by a walker consumer would follow it out of
            // the workspace.
            if file_type.map(|t| t.is_symlink()).unwrap_or(false) {
                continue;
            }
            let is_dir = file_type
                .map(|t| t.is_dir())
                .unwrap_or_else(|| path.is_dir());
            if name == ".git" {
                continue;
            }
            let hidden = name.starts_with('.');
            if options.skip_hidden
                && hidden
                && name != ".gitignore"
                && !ignores.has_negation_for_child(&path)
                && !negation_matches(&ignores, root, &path, is_dir)
            {
                continue;
            }
            if ignores.is_ignored(root, &path, is_dir) {
                // A negated direct child file keeps the directory
                // walkable; otherwise prune (git semantics, approximated).
                if !(is_dir && ignores.has_negation_for_child(&path)) {
                    continue;
                }
            }
            if is_dir {
                subdirs.push((path.clone(), ignores.child(&path)));
                if !options.files_only {
                    out.push(WalkEntry { path, is_dir: true });
                }
            } else {
                out.push(WalkEntry {
                    path,
                    is_dir: false,
                });
            }
            if out.len() >= options.max_entries {
                break;
            }
        }
        for item in subdirs.into_iter().rev() {
            stack.push(item);
        }
        if out.len() >= options.max_entries {
            break;
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.truncate(options.max_entries);
    out
}

fn negation_matches(ignores: &IgnoreStack, root: &Path, path: &Path, is_dir: bool) -> bool {
    !ignores.is_ignored(root, path, is_dir)
        && ignores.layers.iter().any(|(_, rules)| {
            rules
                .iter()
                .any(|r| r.negated && matches_negation(r, root, path, is_dir))
        })
}

fn matches_negation(rule: &IgnoreRule, _root: &Path, path: &Path, is_dir: bool) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    rule.matches(&name, is_dir)
}

#[cfg(test)]
#[path = "walk_tests.rs"]
mod tests;
