//! Shape construction for discovered procedures: the sanitized
//! command/tool structure a lesson may quote — program, changed
//! flags (including enumerated alphabetic values such as
//! `--format=json`), argument *keys* — never free argument
//! values, quoted code, or paths outside the subject itself.
//! Also derives the lesson *subject* (relative program/script
//! path) used for subject scoping.

use std::path::Path;

use super::subtraj::arg_command;

/// Whether a token is a bare alphabetic word (a subcommand or an
/// enumerated flag value), as opposed to a value/code/path.
/// Page title in a tool-result text: `<title>…</title>` or a
/// `"title": "…"` JSON field; empty when neither is present.
/// Shared by the discovered writer and observation-time web
/// lesson injection.
pub(in crate::agent) fn title_from_text(text: &str) -> String {
    if let Some(open) = text.to_ascii_lowercase().find("<title>") {
        // SAFETY-UTF8: `<title>` is ASCII and the lowercase copy is
        // byte-length preserving, so `open + 7` indexes `text` safely.
        #[allow(clippy::string_slice)]
        let after = &text[open + 7..];
        if let Some(close) = after.to_ascii_lowercase().find("</title>") {
            // SAFETY-UTF8: `close` is a boundary in `after` (same
            // offset-preserving copy argument as above).
            #[allow(clippy::string_slice)]
            let title = &after[..close];
            return title.trim().chars().take(200).collect();
        }
    }
    if let Some(idx) = text.find("\"title\"") {
        // SAFETY-UTF8: `"title"` is ASCII; `idx + 7` crosses it.
        #[allow(clippy::string_slice)]
        let after = &text[idx + 7..];
        if let Some(colon) = after.find(':') {
            // SAFETY-UTF8: `colon` is a boundary in `after` per `find`.
            #[allow(clippy::string_slice)]
            let from_colon = &after[colon..];
            if let Some(q1) = from_colon.find('"') {
                // SAFETY-UTF8: `colon + q1 + 1` crosses the ASCII `"`.
                #[allow(clippy::string_slice)]
                let rest = &after[colon + q1 + 1..];
                if let Some(q2) = rest.find('"') {
                    // SAFETY-UTF8: `q2` is a boundary in `rest` per `find`.
                    #[allow(clippy::string_slice)]
                    let value = &rest[..q2];
                    return value.trim().chars().take(200).collect();
                }
            }
        }
    }
    String::new()
}

/// Whether a shell command is a script-style verification run
/// (pattern (b) identity beyond the `reflect` allowlist): the
/// program basename carries a whole `test`/`tests`/`check`
/// segment before an optional extension (`ci/test.sh`,
/// `run-tests.sh`, `check.py`). Deliberately narrow — an
/// arbitrary script that merely mentions test in its name
/// still counts only when *run as a command* here.
pub(super) fn is_script_check(command: &str) -> bool {
    let program = command
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let stem = program.split('.').next().unwrap_or(&program);
    stem.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|seg| matches!(seg, "test" | "tests" | "check" | "checks"))
}

pub(super) fn is_bare_word(tok: &str) -> bool {
    !tok.is_empty() && tok.chars().all(|c| c.is_ascii_alphabetic())
}

/// First token of a command string, as written (`./tool`,
/// `ci/test.sh`, `python3`).
pub(super) fn program_token(command: &str) -> String {
    command
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches(|c: char| matches!(c, '"' | '\''))
        .to_owned()
}

/// Normalized long-flag token: `--fast` stays, `--format=json`
/// keeps its enumerated alphabetic value, `--timeout=30` drops
/// the numeric value. Non-flag tokens yield `None`.
fn normalize_flag(tok: &str) -> Option<String> {
    let (name, value) = match tok.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (tok, None),
    };
    if !name.starts_with("--") || name.len() <= 2 {
        return None;
    }
    match value {
        Some(v) if is_bare_word(v) => Some(format!("{name}={v}")),
        _ => Some(name.to_owned()),
    }
}

/// All normalized long flags of a command, in order, deduplicated.
pub(super) fn command_flags(command: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in command.split_whitespace() {
        if let Some(flag) = normalize_flag(tok)
            && !out.contains(&flag)
        {
            out.push(flag);
        }
    }
    out
}

/// Bare alphabetic subcommand word directly after the program
/// (`git status`, `cargo clippy`), if present.
pub(super) fn subcommand_word(command: &str) -> Option<String> {
    let mut tokens = command.split_whitespace();
    let program = tokens.next()?;
    let second = tokens.next()?;
    let bare_program = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_owned();
    if is_bare_word(second)
        && bare_program
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        Some(second.to_owned())
    } else {
        None
    }
}

/// Full sanitized shape of one command: program as written,
/// optional subcommand word, normalized long flags.
pub(super) fn command_shape(command: &str) -> String {
    let mut parts: Vec<String> = vec![program_token(command)];
    if let Some(sub) = subcommand_word(command) {
        parts.push(sub);
    }
    for flag in command_flags(command) {
        if parts.len() >= 6 {
            break;
        }
        if !parts.contains(&flag) {
            parts.push(flag);
        }
    }
    parts.retain(|p| !p.is_empty());
    parts.join(" ")
}

/// Subject relative path for a program token (T32 review item 2):
/// a token with a slash names a workspace-relative script path
/// (`./tool` → `tool`, `ci/test.sh` → `ci/test.sh`; absolute
/// paths only when under `cwd`); a bare name is a subject only
/// when an executable-looking file of that name exists in `cwd`.
/// Anything else (interpreters, system tools, outside paths)
/// has no subject.
pub(super) fn subject_of_program(token: &str, cwd: &str) -> String {
    let token = token.trim().trim_matches(|c: char| matches!(c, '"' | '\''));
    if token.is_empty() {
        return String::new();
    }
    if token.contains('/') {
        let rel = if token.starts_with('/') {
            let base = cwd.trim_end_matches('/');
            match token.strip_prefix(base) {
                Some(rest) => rest.trim_start_matches('/').to_owned(),
                None => return String::new(),
            }
        } else {
            token.trim_start_matches("./").to_owned()
        };
        if rel.is_empty()
            || rel
                .split('/')
                .any(|s| s.is_empty() || s == ".." || s == ".")
        {
            return String::new();
        }
        rel
    } else if Path::new(cwd).join(token).is_file() {
        token.to_owned()
    } else {
        String::new()
    }
}

/// Argument keys whose JSON value changed between the failed and
/// the succeeded call (new keys included), sorted, capped.
pub(super) fn changed_keys(
    fail_args: &serde_json::Value,
    ok_args: &serde_json::Value,
) -> Vec<String> {
    let Some(ok_map) = ok_args.as_object() else {
        return Vec::new();
    };
    let fail_map = fail_args.as_object();
    let mut out: Vec<String> = ok_map
        .iter()
        .filter(|(key, value)| fail_map.and_then(|m| m.get(key.as_str())) != Some(value))
        .map(|(key, _)| key.clone())
        .collect();
    out.sort();
    out.truncate(6);
    out
}

/// Sanitized shape of one successful call (see `DiscoveredFacts`):
/// shell calls quote their command shape; other tools quote
/// their argument keys only.
pub(super) fn success_shape(name: &str, arguments: &serde_json::Value) -> String {
    let lower = name.to_ascii_lowercase();
    let shell_like = lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.");
    if shell_like {
        return command_shape(&arg_command(arguments));
    }
    let mut keys: Vec<String> = arguments
        .as_object()
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys.truncate(6);
    keys.join(", ")
}
