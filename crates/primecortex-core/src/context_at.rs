//! `@`-reference expansion extracted from context (T50 size cap).

use super::context::{
    MAX_AT_DIR_ENTRIES, MAX_AT_FILE_CHARS, MAX_AT_URL_CHARS, MAX_GIT_DIFF_CHARS, UrlFetcher,
    read_capped_text, read_prefix_text,
};
use primecortex_types::{PrimeCortexError, Result};
use std::io::Read as _;
use std::path::Path;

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
            #[allow(clippy::string_slice)]
            let next = &tail[1..];
            rest = next;
            continue;
        }
        // SAFETY-UTF8: `tail` starts at `@`; byte 1 is a boundary.
        #[allow(clippy::string_slice)]
        let after_at = &tail[1..];
        let body_end = after_at
            .find(char::is_whitespace)
            .map(|i| i + 1)
            .unwrap_or(tail.len());
        // SAFETY-UTF8: `body_end` is a boundary in `tail` per `find`.
        #[allow(clippy::string_slice)]
        let token = &tail[..body_end];
        // SAFETY-UTF8: `token` starts with ASCII `@`.
        #[allow(clippy::string_slice)]
        let body = &token[1..];
        if body.is_empty() {
            out.push_str(head);
            out.push('@');
            // SAFETY-UTF8: `tail` starts at `@` (see above).
            #[allow(clippy::string_slice)]
            let next = &tail[1..];
            rest = next;
            continue;
        }
        out.push_str(head);
        out.push_str(&expand_one(body, cwd, fetcher).await);
        // SAFETY-UTF8: `body_end` is a boundary in `tail` (see above).
        #[allow(clippy::string_slice)]
        let next = &tail[body_end..];
        rest = next;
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

