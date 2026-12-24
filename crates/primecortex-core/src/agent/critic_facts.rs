//! Turn-change facts for the critic (W6 T45): at turn start the
//! agent snapshots the content of every file this turn may
//! change; afterwards the unified diffs and the executed
//! commands are derived from those snapshots and the transcript
//! slice — never from the model's prose. Snapshot reads are
//! bounded (per-file and total caps); over-cap files hand the
//! critic a `[changed]` marker instead of content.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use primecortex_types::{ContentPart, Message, Role};

use super::critic::{ChangedFile, ExecutedCommand, TurnChangeFacts};

/// Per-file snapshot cap (chars of UTF-8 text kept for diffing).
pub(super) const MAX_SNAPSHOT_FILE_CHARS: usize = 200_000;
/// Total snapshot budget per turn (chars).
pub(super) const MAX_SNAPSHOT_TOTAL_CHARS: usize = 400_000;
/// Max paths snapshotted per turn (matches the checkpoint cap).
pub(super) const MAX_TRACKED_PATHS: usize = 200;
/// Trailing lines kept per executed command (§3: last 20 lines).
pub(super) const COMMAND_TAIL_LINES: usize = 20;
/// Failed steps handed to the critic.
const MAX_FAILED_STEPS: usize = 8;

/// Turn-start content snapshot of the files the turn changed.
/// `None` = the file did not exist at turn start (or was not
/// readable text within the caps — over-cap content is kept as
/// the `[changed]` string sentinel below, never truncated
/// silently into a partial diff).
pub(super) struct TurnSnapshot {
    cwd: String,
    contents: BTreeMap<String, Option<String>>,
}

impl TurnSnapshot {
    /// Empty snapshot rooted at the turn cwd.
    pub(super) fn new(cwd: &str) -> Self {
        Self {
            cwd: cwd.to_owned(),
            contents: BTreeMap::new(),
        }
    }

    /// Record the turn-start state of one touched path (first
    /// sighting wins — later touches see the same start state).
    pub(super) fn note_path(&mut self, rel_path: &str) {
        if self.contents.len() >= MAX_TRACKED_PATHS || self.contents.contains_key(rel_path) {
            return;
        }
        let path = resolve_inside(&self.cwd, rel_path);
        let content = path.and_then(|p| read_bounded_text(&p));
        self.contents.insert(rel_path.to_owned(), content);
    }

    /// Diff every snapshotted path against its current content.
    /// Created files carry their full content; deleted files an
    /// empty new side; unchanged files are dropped.
    pub(super) fn diffs(&self) -> Vec<ChangedFile> {
        let mut out = Vec::new();
        let mut spent = 0usize;
        for (rel, before) in &self.contents {
            let after = resolve_inside(&self.cwd, rel).and_then(|p| read_bounded_text(&p));
            let (diff, created) = match (before, &after) {
                (None, Some(now)) => (now.clone(), true),
                (Some(old), Some(now)) => (unified_diff(rel, old, now), false),
                (Some(old), None) => (unified_diff(rel, old, ""), false),
                (None, None) => continue,
            };
            if !created && before.as_deref() == after.as_deref() {
                continue;
            }
            spent += diff.chars().count();
            let diff = if spent > MAX_SNAPSHOT_TOTAL_CHARS {
                "[changed: diff over the review size budget]".to_owned()
            } else {
                diff
            };
            out.push(ChangedFile {
                path: rel.clone(),
                diff,
                created,
            });
        }
        out
    }
}

fn resolve_inside(cwd: &str, rel: &str) -> Option<PathBuf> {
    crate::checkpoint::resolve_inside(Path::new(cwd), rel).ok()
}

fn read_bounded_text(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    match String::from_utf8(raw) {
        Ok(text) if text.chars().count() <= MAX_SNAPSHOT_FILE_CHARS => Some(text),
        _ => Some("[changed: non-text or over the review size cap]".to_owned()),
    }
}

/// Minimal LCS-based unified diff (no new dependency): whole-file
/// `---`/`+++` headers plus `-`/`+` line markers. Line counts
/// here are bounded by the snapshot caps above.
pub(super) fn unified_diff(path: &str, old: &str, new: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut out = format!("--- a/{path}\n+++ b/{path}\n");
    // The LCS table is quadratic: over the line budget fall back to
    // a whole-file replace diff (still honest evidence).
    if old_lines.len().saturating_mul(new_lines.len()) > 4_000_000 {
        for line in &old_lines {
            out.push_str(&format!("-{line}\n"));
        }
        for line in &new_lines {
            out.push_str(&format!("+{line}\n"));
        }
        return out;
    }
    let lcs = lcs_table(&old_lines, &new_lines);
    let (mut i, mut j) = (0usize, 0usize);
    while i < old_lines.len() && j < new_lines.len() {
        if old_lines[i] == new_lines[j] {
            out.push_str(&format!(" {}\n", old_lines[i]));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            out.push_str(&format!("-{}\n", old_lines[i]));
            i += 1;
        } else {
            out.push_str(&format!("+{}\n", new_lines[j]));
            j += 1;
        }
    }
    while i < old_lines.len() {
        out.push_str(&format!("-{}\n", old_lines[i]));
        i += 1;
    }
    while j < new_lines.len() {
        out.push_str(&format!("+{}\n", new_lines[j]));
        j += 1;
    }
    out
}

fn lcs_table(old: &[&str], new: &[&str]) -> Vec<Vec<usize>> {
    let mut table = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            table[i][j] = if old[i] == new[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    table
}

/// Derive [`TurnChangeFacts`] from the turn slice (last user
/// message on): fs-changing calls and shell-like commands with
/// exit codes/tails; `created` is filled by the caller from the
/// turn-start snapshot (a fact the transcript alone cannot
/// prove). Tool-error facts ride the turn's own tracking.
pub(super) fn turn_change_facts(history: &[Message]) -> TurnChangeFacts {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    let mut pending: HashMap<String, (String, serde_json::Value, bool)> = HashMap::new();
    let mut facts = TurnChangeFacts::default();
    for message in &history[start..] {
        for part in &message.content {
            match part {
                ContentPart::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    if is_fs_change(name) {
                        for path in crate::checkpoint::affected_paths(name, arguments) {
                            if !facts.fs_changed.contains(&path) {
                                facts.fs_changed.push(path);
                            }
                        }
                    }
                    pending.insert(
                        id.clone(),
                        (name.clone(), arguments.clone(), is_shell_like(name)),
                    );
                }
                ContentPart::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } => {
                    let Some((name, arguments, shell_like)) = pending.remove(tool_call_id) else {
                        continue;
                    };
                    if shell_like {
                        let command = arguments
                            .get("command")
                            .or_else(|| arguments.get("cmd"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_owned();
                        if !command.is_empty() {
                            facts.commands.push(ExecutedCommand {
                                command,
                                exit_code: envelope_exit_code(content),
                                tail: output_tail(content),
                            });
                        }
                    } else if *is_error && facts.failed_steps.len() < MAX_FAILED_STEPS {
                        let step = format!("{name} {arguments}: {content}");
                        facts.failed_steps.push(step.chars().take(300).collect());
                    }
                }
                _ => {}
            }
        }
    }
    facts
}

fn is_shell_like(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.")
}

fn is_fs_change(name: &str) -> bool {
    matches!(
        name,
        "fs.write" | "fs.edit" | "fs.delete" | "fs.move" | "fs.mkdir" | "fs.rename" | "fs.remove"
    )
}

fn envelope_object(
    content: &serde_json::Value,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    match content {
        serde_json::Value::Object(map) => Some(map.clone()),
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned()),
        _ => None,
    }
}

fn envelope_exit_code(content: &serde_json::Value) -> Option<i64> {
    envelope_object(content)?
        .get("exit_code")
        .and_then(|v| v.as_i64())
}

/// stdout when present (else stderr, else the stringified
/// content), reduced to its last [`COMMAND_TAIL_LINES`] lines.
pub(super) fn output_tail(content: &serde_json::Value) -> String {
    let raw = envelope_object(content).and_then(|map| {
        ["stdout", "stderr", "output", "text"]
            .iter()
            .find_map(|key| map.get(*key).and_then(|v| v.as_str()).map(str::to_owned))
    });
    let raw = raw.unwrap_or_else(|| content.to_string());
    let lines: Vec<&str> = raw.lines().collect();
    let keep = lines.len().saturating_sub(COMMAND_TAIL_LINES);
    lines[keep..].join("\n")
}
