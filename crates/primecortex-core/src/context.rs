//! Session-start context files, personality presets, and `@`-reference
//! expansion (research wave: Hermes/Prime/Grok patterns reimplemented
//! natively — no code copied).
//!
//! - **Context files**: at session start, `SOUL.md`, `AGENTS.md`,
//!   `CLAUDE.md`, `.hermes.md` are collected from the cwd upward
//!   through parent directories (nearest wins per file name, order:
//!   SOUL → AGENTS → CLAUDE → .hermes) and injected into the system
//!   prompt. `SOUL.md` is the identity file and comes *first*.
//!   Size caps: per file 8 KiB (head+tail truncation with a marker),
//!   total 24 KiB. Missing/unreadable files are skipped silently
//!   (they are conventions, not requirements) — except that the
//!   collected list is returned so callers can log what was loaded.
//! - **Personality presets**: named system-prompt prefixes.
//!   `default` = the built-in agent system prompt; a custom preset
//!   names a file (env `PRIMECORTEX_PERSONALITY_FILE`, else
//!   `$XDG_CONFIG_HOME/primecortex/personality.md`) whose content
//!   replaces the default prefix. A missing/unreadable custom file
//!   falls back to `default` honestly (the caller logs it via the
//!   returned resolution note).
//! - **`@`-references**: `@path`, `@dir/`, `@git-diff`, `@url:<url>` in
//!   a user prompt expand inline before the model sees it:
//!   file text (cwd-confined, capped), a bounded directory listing,
//!   the working-copy diff (`git diff`, argv-only, capped), and a URL
//!   fetch through the same SSRF-guarded path as `web.fetch`
//!   (injected as a fetcher seam so tests stay on loopback). Unknown
//!   or failing references expand to an honest `[unresolved @…: …]`
//!   marker instead of failing the turn.

use primecortex_types::{PrimeCortexError, Result};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

/// Context file names collected at session start, in injection order.
pub const CONTEXT_FILE_NAMES: [&str; 4] = ["SOUL.md", "AGENTS.md", "CLAUDE.md", ".hermes.md"];
/// Per-file context cap in bytes (head+tail truncation beyond this).
pub const MAX_CONTEXT_FILE_BYTES: usize = 8 * 1024;
/// Total context cap in bytes across all files (later files are
/// truncated/skipped once the budget is spent, SOUL first).
pub const MAX_CONTEXT_TOTAL_BYTES: usize = 24 * 1024;
/// Max characters of one `@file` expansion.
pub const MAX_AT_FILE_CHARS: usize = 20_000;
/// Max entries of one `@dir` listing expansion.
pub const MAX_AT_DIR_ENTRIES: usize = 100;
/// Max characters of one `@git-diff` expansion.
pub const MAX_GIT_DIFF_CHARS: usize = 20_000;
/// Max characters of one `@url:` expansion.
pub const MAX_AT_URL_CHARS: usize = 20_000;
/// Personality preset name for the built-in system prompt.
pub const PERSONALITY_DEFAULT: &str = "default";
/// Env var naming a custom personality file path.
pub const PERSONALITY_FILE_ENV: &str = "PRIMECORTEX_PERSONALITY_FILE";

/// One loaded context file (for logging/diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    /// File name (`SOUL.md`, …).
    pub name: String,
    /// Absolute path it was loaded from.
    pub path: PathBuf,
    /// Injected section text (possibly truncated, marker included).
    pub text: String,
}

/// Collected session-start context: files in injection order plus the
/// rendered system-prompt suffix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionContext {
    /// Loaded files (SOUL first).
    pub files: Vec<ContextFile>,
}

impl SessionContext {
    /// Rendered prompt section (empty when nothing was loaded).
    #[must_use]
    pub fn prompt_section(&self) -> String {
        if self.files.is_empty() {
            return String::new();
        }
        let mut out = String::from("\n\n## Project context files\n");
        for file in &self.files {
            out.push_str(&format!("\n### {}\n{}\n", file.path.display(), file.text));
        }
        out
    }

    /// Whether any context file was loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

/// Cached session context with the (path, mtime) fingerprint of
/// every file it was loaded from (spec T7B item 7).
///
/// The agent loop loads context files ONCE per session (first turn
/// of a `(session_id, cwd)` pair, via `spawn_blocking`) and serves
/// the cached copy afterwards: editing `AGENTS.md` mid-session no
/// longer busts the stable system prompt on the next turn. The
/// cache is dropped only by an explicit session-level reload
/// (`Agent::reload_context_files`, the `/reload` seam) or by a new
/// session id. The fingerprints let a reload/report path show
/// whether the on-disk files moved since the load
/// ([`CachedSessionContext::stale`]) without re-reading them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedSessionContext {
    /// The loaded context (served verbatim from cache).
    pub context: SessionContext,
    /// `(path, mtime at load)` per loaded file, in injection order.
    /// `None` when the metadata read failed at load time.
    pub fingerprints: Vec<(PathBuf, Option<std::time::SystemTime>)>,
}

impl CachedSessionContext {
    /// Load the context for `cwd` (sync file I/O — async callers use
    /// `spawn_blocking`) and fingerprint every loaded file.
    #[must_use]
    pub fn load(cwd: &str) -> Self {
        let context = collect_context_files(cwd);
        let fingerprints = context
            .files
            .iter()
            .map(|f| {
                (
                    f.path.clone(),
                    std::fs::metadata(&f.path).and_then(|m| m.modified()).ok(),
                )
            })
            .collect();
        Self {
            context,
            fingerprints,
        }
    }

    /// Whether any loaded file's mtime differs from load time (or
    /// the file vanished). Diagnostic only — the loop deliberately
    /// does not auto-reload on staleness (see type docs).
    #[must_use]
    pub fn stale(&self) -> bool {
        self.fingerprints.iter().any(|(path, loaded_at)| {
            std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .as_ref()
                != loaded_at.as_ref()
        })
    }
}

/// Collect context files from `cwd` upward (cwd first, then parents
/// to the filesystem root). Per file name the nearest occurrence
/// wins. Unreadable files are skipped. Total budget
/// [`MAX_CONTEXT_TOTAL_BYTES`] is spent in injection order.
#[must_use]
pub fn collect_context_files(cwd: &str) -> SessionContext {
    let start = Path::new(cwd);
    let mut found: Vec<ContextFile> = Vec::new();
    let mut remaining = MAX_CONTEXT_TOTAL_BYTES;
    for name in CONTEXT_FILE_NAMES {
        if remaining == 0 {
            break;
        }
        if let Some(path) = find_upward(start, name) {
            // CORE-9: capped read (head+tail window) — never load a
            // potentially huge context file whole into memory.
            let budget = remaining.min(MAX_CONTEXT_FILE_BYTES);
            if let Some(raw) = read_capped_text(&path, budget) {
                let used = raw.len();
                remaining = remaining.saturating_sub(used);
                found.push(ContextFile {
                    name: name.to_owned(),
                    path,
                    text: raw,
                });
            }
        }
    }
    SessionContext { files: found }
}

fn find_upward(start: &Path, name: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dir = Some(start);
    while let Some(current) = dir {
        // Never walk into an unrelated `$HOME` directory when invoked inside a
        // nested project/workspace (avoids leaking another agent's `$HOME/SOUL.md`).
        if current != start && home.as_deref() == Some(current) {
            break;
        }
        let candidate = current.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        // Stop at the enclosing Git repository root so unrelated parent folders
        // cannot pollute project context.
        if current.join(".git").exists() {
            break;
        }
        dir = current.parent();
    }
    None
}

/// Read at most `budget` bytes of `path` (CORE-9): for oversized
/// files read a head+tail window via seek instead of loading the
/// whole file into memory. The returned text is at most ~`budget`
/// bytes (plus the truncation marker); unreadable files yield `None`.
fn read_capped_text(path: &Path, budget: usize) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len <= budget as u64 {
        let mut buf = Vec::new();
        file.by_ref()
            .take((budget as u64).saturating_add(1))
            .read_to_end(&mut buf)
            .ok()?;
        return Some(String::from_utf8_lossy(&buf).into_owned());
    }
    let marker = "\n[... context truncated ...]\n";
    let usable = budget.saturating_sub(marker.len());
    let head_len = usable / 2;
    let tail_len = usable - head_len;
    let mut head = Vec::new();
    file.by_ref()
        .take(head_len as u64)
        .read_to_end(&mut head)
        .ok()?;
    file.seek(SeekFrom::End(-(tail_len as i64))).ok()?;
    let mut tail = Vec::new();
    file.by_ref()
        .take(tail_len as u64)
        .read_to_end(&mut tail)
        .ok()?;
    Some(format!(
        "{}{marker}{}",
        String::from_utf8_lossy(&head),
        String::from_utf8_lossy(&tail)
    ))
}

/// Read at most `byte_limit` leading bytes of `path` as lossy text
/// (CORE-9 `@file` expansion: never read the whole target first).
fn read_prefix_text(path: &Path, byte_limit: usize) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.by_ref()
        .take(byte_limit as u64)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Resolve a personality preset to its system-prompt prefix.
///
/// - `default` (or empty) → `default_system` (the built-in prompt).
/// - any other name → a file: `$PRIMECORTEX_PERSONALITY_FILE` when
///   set, else `$XDG_CONFIG_HOME/primecortex/personality.md`
///   (`~/.config/primecortex/personality.md` without XDG). The file
///   content (capped at 8 KiB) replaces the default prefix. A
///   missing/unreadable file falls back to `default_system` and the
///   note says so — never silently empty.
#[must_use]
pub fn resolve_personality(preset: &str, default_system: &str) -> (String, String) {
    let preset = preset.trim();
    if preset.is_empty() || preset == PERSONALITY_DEFAULT {
        return (default_system.to_owned(), "default".to_owned());
    }
    let path = personality_file_path();
    match path
        .as_ref()
        .and_then(|p| read_capped_text(p, MAX_CONTEXT_FILE_BYTES))
    {
        Some(raw) if !raw.trim().is_empty() => (raw, format!("custom:{preset}")),
        _ => (
            default_system.to_owned(),
            format!("custom:{preset} (file missing/unreadable — default applied)"),
        ),
    }
}

/// Path of the custom personality file, if locatable.
#[must_use]
pub fn personality_file_path() -> Option<PathBuf> {
    if let Ok(value) = std::env::var(PERSONALITY_FILE_ENV)
        && !value.trim().is_empty()
    {
        return Some(PathBuf::from(value));
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(
            PathBuf::from(xdg)
                .join("primecortex")
                .join("personality.md"),
        );
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| {
            PathBuf::from(h)
                .join(".config")
                .join("primecortex")
                .join("personality.md")
        })
}

/// Build the effective system prompt for a session: personality
/// prefix first (SOUL/custom identity leads), then the SOUL.md
/// context section head, then the remaining context files. When a
/// custom personality is active it replaces the built-in prompt;
/// the context section (incl. SOUL.md when distinct) is appended.
#[must_use]
pub fn effective_system_prompt(
    preset: &str,
    default_system: &str,
    context: &SessionContext,
) -> String {
    let (prefix, _note) = resolve_personality(preset, default_system);
    let mut out = prefix;
    let section = context.prompt_section();
    if !section.is_empty() {
        out.push_str(&section);
    }
    out
}

// ---------------------------------------------------------------------------
// @-reference expansion

/// Fetcher seam for `@url:` expansion (production: the SSRF-guarded
/// `web.fetch` path; tests: a loopback fake).
#[async_trait::async_trait]
pub trait UrlFetcher: Send + Sync {
    /// Fetch `url` and return its text content (already size-capped
    /// by the implementation).
    async fn fetch_text(&self, url: &str) -> Result<String>;
}

/// Expand `@`-references in `prompt` against workspace `cwd`.
///
/// Recognized forms (whitespace-delimited tokens):
/// - `@git-diff` — working-copy diff (`git diff`, capped).
/// - `@url:<http(s)://…>` — fetched text via `fetcher` (capped);
///   without a fetcher it expands to an honest unresolved marker.
/// - `@<path>` ending in `/` or naming a directory — bounded listing.
/// - `@<path>` otherwise — cwd-confined file text (capped).
///
/// A reference that cannot be resolved becomes
/// `[unresolved @…: reason]` and never fails the turn. Plain `@`
/// words without a following token-ish body (e.g. an email
/// `a@b`) are left untouched: expansion only triggers on tokens
/// starting with `@` followed by a non-empty body at a word boundary.
pub async fn expand_at_references(
    prompt: &str,
    cwd: &str,
    fetcher: Option<&dyn UrlFetcher>,
) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    loop {
        let Some(at) = rest.find('@') else {
            out.push_str(rest);
            break;
        };
        let (head, tail) = rest.split_at(at);
        // Word boundary: '@' must start the string or follow whitespace.
        let boundary = head.is_empty() || head.ends_with(char::is_whitespace);
        if !boundary {
            out.push_str(head);
            out.push('@');
            // SAFETY-UTF8: `tail` starts at `@` (ASCII, per `find`).
            rest = {
                #[allow(clippy::string_slice)]
                {
                    &tail[1..]
                }
            };
            continue;
        }
        // SAFETY-UTF8: `tail` starts at `@`; byte 1 is a boundary.
        #[allow(clippy::string_slice)]
        let after_at = &tail[1..];
        let body_end = after_at
            .find(char::is_whitespace)
            .map(|i| i + 1)
            .unwrap_or(tail.len());
        // SAFETY-UTF8: `body_end` is a boundary in `tail` (whitespace
        // start or `tail.len()`).
        #[allow(clippy::string_slice)]
        let token = &tail[..body_end];
        // SAFETY-UTF8: `token` starts with ASCII `@`.
        #[allow(clippy::string_slice)]
        let body = &token[1..];
        if body.is_empty() {
            out.push_str(head);
            out.push('@');
            // SAFETY-UTF8: `tail` starts at `@` (see above).
            rest = {
                #[allow(clippy::string_slice)]
                {
                    &tail[1..]
                }
            };
            continue;
        }
        out.push_str(head);
        out.push_str(&expand_one(body, cwd, fetcher).await);
        // SAFETY-UTF8: `body_end` is a boundary in `tail` (see above).
        rest = {
            #[allow(clippy::string_slice)]
            {
                &tail[body_end..]
            }
        };
    }
    out
}

async fn expand_one(body: &str, cwd: &str, fetcher: Option<&dyn UrlFetcher>) -> String {
    if body == "git-diff" {
        // CORE-9: `git diff` runs off-thread (`spawn_blocking`),
        // timed out, and output-capped — never synchronously on a
        // runtime worker with unbounded capture.
        let cwd_owned = cwd.to_owned();
        let joined = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            tokio::task::spawn_blocking(move || git_diff(&cwd_owned)),
        )
        .await;
        return match joined {
            Ok(Ok(Ok(diff))) if diff.trim().is_empty() => {
                "[@git-diff: no working-copy diff]".to_owned()
            }
            Ok(Ok(Ok(diff))) => {
                format!("[@git-diff]\n{}", truncate_chars(&diff, MAX_GIT_DIFF_CHARS))
            }
            Ok(Ok(Err(e))) => format!("[unresolved @git-diff: {e}]"),
            Ok(Err(e)) => format!("[unresolved @git-diff: git diff task failed: {e}]"),
            Err(_) => "[unresolved @git-diff: git diff timed out after 10s]".to_owned(),
        };
    }
    if let Some(url) = body.strip_prefix("url:") {
        let Some(fetcher) = fetcher else {
            return format!("[unresolved @url:{url}: no URL fetcher configured]");
        };
        return match fetcher.fetch_text(url).await {
            Ok(text) => {
                format!("[@url:{url}]\n{}", truncate_chars(&text, MAX_AT_URL_CHARS))
            }
            Err(e) => format!("[unresolved @url:{url}: {e}]"),
        };
    }
    // File or directory reference.
    let is_dir_hint = body.ends_with('/');
    let target = match crate::checkpoint::resolve_inside(Path::new(cwd), body) {
        Ok(p) => p,
        Err(e) => return format!("[unresolved @{body}: {e}]"),
    };
    let meta = std::fs::symlink_metadata(&target).ok();
    match meta {
        Some(m) if m.is_dir() => {
            let listing = list_dir_bounded(&target, MAX_AT_DIR_ENTRIES);
            format!("[@{body}]\n{listing}")
        }
        Some(_) => match read_prefix_text(&target, MAX_AT_FILE_CHARS.saturating_mul(4)) {
            // CORE-9: bounded prefix read; `truncate_chars` applies
            // the exact character cap afterwards.
            Some(text) => {
                format!("[@{body}]\n{}", truncate_chars(&text, MAX_AT_FILE_CHARS))
            }
            None => {
                let _ = is_dir_hint;
                format!("[unresolved @{body}: cannot read file]")
            }
        },
        None => format!("[unresolved @{body}: not found]"),
    }
}

fn list_dir_bounded(dir: &Path, limit: usize) -> String {
    let Ok(read) = std::fs::read_dir(dir) else {
        return "(cannot list)".to_owned();
    };
    let mut names: Vec<String> = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        names.push(if is_dir { format!("{name}/") } else { name });
        if names.len() > limit {
            break;
        }
    }
    names.sort();
    let mut out = names.join("\n");
    if names.len() > limit {
        out.push_str(&format!("\n[... listing truncated at {limit} entries ...]"));
    }
    out
}

fn git_diff(cwd: &str) -> Result<String> {
    // CORE-9: spawn + poll with a deadline and capped captures.
    // Runs inside `spawn_blocking` (see `expand_one`); the deadline
    // here bounds a thread the async timeout can no longer reap.
    let mut child = std::process::Command::new("git")
        .args(["diff"])
        .current_dir(Path::new(cwd))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| PrimeCortexError::Tool(format!("git diff: {e}")))?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out_reader = stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let cap = (MAX_GIT_DIFF_CHARS.saturating_mul(4)) as u64;
            let _ = s.by_ref().take(cap).read_to_end(&mut buf);
            buf
        })
    });
    let err_reader = stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.by_ref().take(8 * 1024).read_to_end(&mut buf);
            buf
        })
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PrimeCortexError::Tool(
                        "git diff timed out after 10s".to_owned(),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => {
                return Err(PrimeCortexError::Tool(format!("git diff: {e}")));
            }
        }
    };
    let out = out_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    let err = err_reader.and_then(|h| h.join().ok()).unwrap_or_default();
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&err);
        let first = stderr_text.lines().next().unwrap_or("git diff failed");
        return Err(PrimeCortexError::Tool(format!("git diff: {first}")));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let omitted = text.chars().count() - max;
    let kept: String = text.chars().take(max).collect();
    format!("{kept}\n[... truncated {omitted} characters ...]")
}

/// Count `@`-references (diagnostics/tests).
#[must_use]
pub fn count_at_references(prompt: &str) -> usize {
    prompt
        .split_whitespace()
        .filter(|t| t.starts_with('@') && t.len() > 1)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pc-context-{}-{tag}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp workspace");
        dir.canonicalize().expect("canonical")
    }

    struct FakeFetcher;
    #[async_trait::async_trait]
    impl UrlFetcher for FakeFetcher {
        async fn fetch_text(&self, url: &str) -> Result<String> {
            if url.starts_with("http://127.0.0.1") || url.starts_with("https://") {
                Ok(format!("fetched body of {url}"))
            } else {
                Err(PrimeCortexError::InvalidInput(format!("bad url {url}")))
            }
        }
    }

    #[test]
    fn context_files_load_nearest_first_with_soul_first() {
        let root = temp_workspace("ctx-root");
        let child = root.join("proj").join("sub");
        std::fs::create_dir_all(&child).expect("mkdir");
        std::fs::write(root.join("AGENTS.md"), "root agents").expect("root agents");
        std::fs::write(child.join("AGENTS.md"), "child agents (nearest wins)")
            .expect("child agents");
        std::fs::write(child.join("SOUL.md"), "soul identity").expect("soul");
        std::fs::write(root.join("CLAUDE.md"), "claude notes").expect("claude");

        let ctx = collect_context_files(&child.to_string_lossy());
        let names: Vec<&str> = ctx.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names.first(),
            Some(&"SOUL.md"),
            "SOUL must be injected first: {names:?}"
        );
        let agents = ctx
            .files
            .iter()
            .find(|f| f.name == "AGENTS.md")
            .expect("agents");
        assert!(agents.text.contains("nearest wins"), "{}", agents.text);
        let section = ctx.prompt_section();
        assert!(
            section.find("SOUL.md").expect("soul in section")
                < section.find("AGENTS.md").expect("agents in section")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_files_absent_means_empty_section() {
        // An empty temp workspace has no context files of its own.
        // (Parents above /tmp could in theory carry some on a shared
        // host; the assertion is therefore scoped to files *inside*
        // the workspace — collect must never invent workspace files.)
        let ws = temp_workspace("ctx-empty");
        let ctx = collect_context_files(&ws.to_string_lossy());
        assert!(
            ctx.files.iter().all(|f| !f.path.starts_with(&ws)),
            "empty workspace must contribute no files: {:?}",
            ctx.files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
        if ctx.files.is_empty() {
            assert_eq!(ctx.prompt_section(), "");
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn at_file_dir_and_url_expand_inline() {
        let ws = temp_workspace("at-expand");
        std::fs::write(ws.join("note.txt"), "hello from note").expect("note");
        std::fs::create_dir_all(ws.join("docs")).expect("mkdir");
        std::fs::write(ws.join("docs").join("a.md"), "doc a").expect("a");
        let cwd = ws.to_string_lossy().into_owned();
        let fetcher = FakeFetcher;

        let expanded = expand_at_references(
            "read @note.txt and @docs/ then @url:https://example.test/page please mail a@b",
            &cwd,
            Some(&fetcher),
        )
        .await;
        assert!(expanded.contains("hello from note"), "{expanded}");
        assert!(
            expanded.contains("a.md/") || expanded.contains("a.md"),
            "{expanded}"
        );
        assert!(
            expanded.contains("fetched body of https://example.test/page"),
            "{expanded}"
        );
        assert!(
            expanded.contains("a@b"),
            "email-like @ must stay untouched: {expanded}"
        );
        // The bracketed marker legitimately names the file; what
        // matters is that the body was inlined right after it.
        let marker_pos = expanded.find("[@note.txt]").expect("marker in expanded");
        let body_pos = expanded.find("hello from note").expect("inlined body");
        assert!(marker_pos < body_pos, "marker before body: {expanded}");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn at_missing_and_escape_expand_to_honest_markers() {
        let ws = temp_workspace("at-missing");
        let cwd = ws.to_string_lossy().into_owned();
        let expanded = expand_at_references("see @nope.txt and @../secret.txt", &cwd, None).await;
        assert!(expanded.contains("[unresolved @nope.txt"), "{expanded}");
        assert!(
            expanded.contains("[unresolved @../secret.txt"),
            "{expanded}"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn at_git_diff_expands_in_repo_or_honest_marker() {
        let ws = temp_workspace("at-git");
        let cwd = ws.to_string_lossy().into_owned();
        // Not a git repo: honest unresolved marker, never a panic.
        let expanded = expand_at_references("review @git-diff", &cwd, None).await;
        assert!(
            expanded.contains("[@git-diff") || expanded.contains("[unresolved @git-diff"),
            "{expanded}"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn personality_default_and_missing_custom_fall_back() {
        let (text, note) = resolve_personality("default", "BASE");
        assert_eq!(text, "BASE");
        assert_eq!(note, "default");
        let (text2, note2) = resolve_personality("no-such-preset-xyz", "BASE");
        assert_eq!(
            text2, "BASE",
            "missing custom file must fall back to default"
        );
        assert!(note2.contains("missing/unreadable"), "{note2}");
    }

    #[test]
    fn cached_context_fingerprints_detect_mtime_changes() {
        let ws = temp_workspace("ctx-cache");
        std::fs::write(ws.join("AGENTS.md"), "v1").expect("agents");
        let cached = CachedSessionContext::load(&ws.to_string_lossy());
        assert_eq!(cached.context.files.len(), 1);
        assert_eq!(cached.fingerprints.len(), 1);
        assert!(cached.fingerprints[0].1.is_some(), "mtime recorded");
        assert!(!cached.stale(), "fresh load is not stale");
        std::fs::write(ws.join("AGENTS.md"), "v2 changed").expect("agents v2");
        // Explicit future mtime (std-only touch): a same-tick rewrite
        // can share the load mtime at coarse fs granularity.
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(ws.join("AGENTS.md"))
            .expect("open");
        file.set_times(std::fs::FileTimes::new().set_modified(future))
            .expect("set mtime");
        assert!(cached.stale(), "mtime move must be detectable");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn effective_prompt_puts_personality_first_then_context() {
        let ws = temp_workspace("personality");
        std::fs::write(ws.join("SOUL.md"), "SOUL-TEXT").expect("soul");
        let ctx = collect_context_files(&ws.to_string_lossy());
        let prompt = effective_system_prompt("default", "BASE-PROMPT", &ctx);
        assert!(prompt.starts_with("BASE-PROMPT"), "{prompt}");
        assert!(prompt.contains("SOUL-TEXT"), "{prompt}");
        assert!(
            prompt.find("BASE-PROMPT").expect("base") < prompt.find("SOUL-TEXT").expect("soul")
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn huge_context_file_is_capped_via_head_tail_window() {
        // CORE-9: an oversized AGENTS.md must be read through the
        // capped head+tail window, never whole into memory; the
        // injected text stays within the per-file byte cap and
        // keeps both ends of the file.
        let ws = temp_workspace("ctx-huge");
        let mut body = String::from("HEADMARK-START ");
        body.push_str(&"filler ".repeat(200_000));
        body.push_str(" TAILMARK-END");
        std::fs::write(ws.join("AGENTS.md"), &body).expect("huge agents");
        let ctx = collect_context_files(&ws.to_string_lossy());
        assert_eq!(ctx.files.len(), 1);
        let text = &ctx.files[0].text;
        assert!(
            text.len() <= MAX_CONTEXT_FILE_BYTES,
            "capped at per-file budget, got {} bytes",
            text.len()
        );
        assert!(text.contains("HEADMARK-START"), "head preserved");
        assert!(text.contains("TAILMARK-END"), "tail preserved");
        assert!(text.contains("context truncated"), "truncation marked");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn expansion_is_single_pass_fetched_content_is_data() {
        // CORE-19: one expansion pass only — `@tokens` inside
        // referenced file content stay verbatim data, and the
        // `[@file]` marker itself is never rescanned/mangled.
        let ws = temp_workspace("at-single-pass");
        std::fs::write(
            ws.join("note.txt"),
            "line1\n@other.txt should-not-expand\nline3",
        )
        .expect("note");
        std::fs::write(ws.join("other.txt"), "OTHER-CONTENT").expect("other");
        let expanded =
            expand_at_references("see @note.txt please", &ws.to_string_lossy(), None).await;
        assert!(expanded.contains("[@note.txt]"), "{expanded}");
        assert!(
            expanded.contains("@other.txt should-not-expand"),
            "file content is data, not a new reference source: {expanded}"
        );
        assert!(
            !expanded.contains("OTHER-CONTENT"),
            "nested reference must not expand in the same pass: {expanded}"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[tokio::test]
    async fn huge_at_file_expansion_is_char_capped() {
        let ws = temp_workspace("at-huge");
        std::fs::write(ws.join("big.txt"), "y".repeat(500_000)).expect("big file");
        let expanded =
            expand_at_references("see @big.txt please", &ws.to_string_lossy(), None).await;
        assert!(
            expanded.chars().count() <= MAX_AT_FILE_CHARS + 200,
            "expansion must stay near the char cap, got {}",
            expanded.chars().count()
        );
        assert!(expanded.contains("[@big.txt]"), "{expanded:.80}");
        let _ = std::fs::remove_dir_all(&ws);
    }
}
