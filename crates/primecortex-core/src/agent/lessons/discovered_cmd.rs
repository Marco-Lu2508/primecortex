//! Shell-command hygiene for path lessons (T37 items 2 and 4):
//! a compound `shell.run` command (`cat cities.csv | ./tool
//! --format=json > answer.txt`, `./tool; --format=json`) is
//! split into its complete segments outside quotes; each
//! segment is validated as ONE well-formed command and shaped
//! on its own (program, optional bare subcommand, long flags).
//! Flags never merge across segments — the T35 stores carried
//! `cat --format=json` (cat wearing the tool's flag) and
//! `./tool; --format` fragments. Segments that are lone flags,
//! `---` fragments, redirections-only, or a bare program with
//! nothing informative yield no shape. Redirection targets are
//! reported separately so the caller can treat them as files
//! the turn itself wrote.

use super::discovered_shape::{command_flags, program_token, subcommand_word};

/// Whether a tool name writes/creates its target path(s) for
/// path-lesson purposes: `fs.write`/`fs.edit` and file-managing
/// kin (`delete`/`mkdir`/`move`/`create`). Reads (`fs.read`,
/// `fs.ls`, `fs.grep`) are not writing tools.
#[must_use]
pub(super) fn is_writing_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let verb = lower.rsplit('.').next().unwrap_or(&lower);
    matches!(
        verb,
        "write" | "edit" | "delete" | "mkdir" | "move" | "create" | "delete_file"
    ) && lower.starts_with("fs.")
        || matches!(verb, "write" | "edit")
}

/// Split a shell command string into segments on `;`, `|`, and
/// `&&` outside single/double quotes. Empty segments drop.
fn split_segments(command: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        if escaped {
            current.push(c);
            escaped = false;
            continue;
        }
        if c == '\\' && !in_single {
            escaped = true;
            current.push(c);
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            current.push(c);
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            current.push(c);
            continue;
        }
        if !in_single && !in_double {
            if matches!(c, ';' | '|') {
                out.push(std::mem::take(&mut current));
                continue;
            }
            if c == '&' && chars.peek() == Some(&'&') {
                chars.next();
                out.push(std::mem::take(&mut current));
                continue;
            }
        }
        current.push(c);
    }
    out.push(current);
    out.into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Tokenize one segment on whitespace outside quotes, dropping
/// the quote characters (backslash escapes the next char).
fn tokenize(segment: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for c in segment.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            continue;
        }
        if c == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if c == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if c == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if c.is_whitespace() && !in_single && !in_double {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(c);
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn is_redirection_token(token: &str) -> bool {
    matches!(token, ">" | ">>" | "<" | "2>" | "2>>" | "2>&1" | "&>")
        || token.starts_with('>')
        || token.starts_with("2>")
}

/// Validate one token of a would-be command segment: no shell
/// fragment glue (`;`, `|`, `&`, `<`, `>`, backticks, `$(`),
/// no `---` fragments, and any `--flag` has a well-formed name
/// with a non-empty, metachar-free `=value` when present.
fn token_is_clean(token: &str) -> bool {
    if token.starts_with("---")
        || token
            .chars()
            .any(|c| matches!(c, ';' | '|' | '&' | '<' | '>' | '`'))
        || token.contains("$(")
    {
        return false;
    }
    if let Some(flag) = token.strip_prefix("--") {
        if flag.is_empty() {
            return token == "--";
        }
        let (name, value) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (flag, None),
        };
        if name.is_empty()
            || !name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return false;
        }
        if let Some(value) = value
            && (value.is_empty()
                || value
                    .chars()
                    .any(|c| matches!(c, ';' | '|' | '&' | '<' | '>' | '`' | '$')))
        {
            return false;
        }
    }
    true
}

/// Sanitized shape of one complete segment, or `None` when the
/// segment is not one well-formed informative command (bare
/// program, lone flag, fragment, or metachar soup). The shape
/// is built from this segment alone: program as written,
/// optional bare subcommand, normalized long flags.
fn segment_shape(segment: &str) -> Option<String> {
    let mut tokens = tokenize(segment);
    // A redirection tail (`> answer.txt`) is not part of the
    // command shape; the command before it stands or falls
    // on its own tokens.
    if let Some(pos) = tokens.iter().position(|t| is_redirection_token(t)) {
        tokens.truncate(pos);
    }
    let first = tokens.first()?.clone();
    if first.is_empty()
        || first.starts_with('-')
        || !first
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-' | '+' | '@'))
    {
        return None;
    }
    if !tokens.iter().all(|t| token_is_clean(t)) {
        return None;
    }
    let joined = tokens.join(" ");
    let mut parts: Vec<String> = vec![program_token(&joined)];
    if let Some(sub) = subcommand_word(&joined) {
        parts.push(sub);
    }
    for flag in command_flags(&joined) {
        if parts.len() >= 6 {
            break;
        }
        if !parts.contains(&flag) {
            parts.push(flag);
        }
    }
    parts.retain(|p| !p.is_empty());
    let shape = parts.join(" ");
    // Informative = more than the bare program, and clean as a
    // lesson command item under the shared hygiene check.
    if !shape.contains(' ')
        || primecortex_memory::lesson_hygiene::command_item_problem(&shape).is_some()
    {
        return None;
    }
    Some(shape)
}

/// Informative shapes of the complete segments of one shell
/// command, in order, deduplicated. A command that is a single
/// simple invocation yields exactly its own shape.
#[must_use]
pub(super) fn shell_command_shapes(command: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for segment in split_segments(command) {
        if let Some(shape) = segment_shape(&segment)
            && !out.contains(&shape)
        {
            out.push(shape);
        }
    }
    out
}

/// Redirection target paths of one shell command (the token
/// after each `>`/`>>`), normalized against `cwd` — files the
/// turn itself wrote through the shell.
#[must_use]
pub(super) fn shell_written_paths(command: &str, cwd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for segment in split_segments(command) {
        let tokens = tokenize(&segment);
        for window in tokens.windows(2) {
            let (op, target) = (&window[0], &window[1]);
            if matches!(op.as_str(), ">" | ">>" | "2>" | "2>>") && !target.starts_with('-') {
                let normalized = primecortex_memory::expel::normalize_touched_path(target, cwd);
                if !normalized.is_empty() && !out.contains(&normalized) {
                    out.push(normalized);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{shell_command_shapes, shell_written_paths};

    #[test]
    fn pipeline_keeps_only_complete_segments() {
        let shapes = shell_command_shapes("cat cities.csv | ./tool --format=json > answer.txt");
        assert_eq!(
            shapes,
            vec!["./tool --format=json".to_owned()],
            "{shapes:?}"
        );
        assert_eq!(
            shell_written_paths(
                "cat cities.csv | ./tool --format=json > answer.txt",
                "/tmp/ws"
            ),
            vec!["answer.txt".to_owned()]
        );
    }

    #[test]
    fn fragments_and_lone_flags_yield_nothing() {
        assert!(shell_command_shapes("sort ---;").is_empty());
        assert!(shell_command_shapes("./tool; --format").is_empty());
        assert!(shell_command_shapes("--format=json").is_empty());
        assert!(shell_command_shapes("cat ---; --format=json").is_empty());
    }

    #[test]
    fn simple_commands_keep_their_shape() {
        assert_eq!(
            shell_command_shapes("./ci/test.sh --fast"),
            vec!["./ci/test.sh --fast".to_owned()]
        );
        assert_eq!(
            shell_command_shapes("cargo test --quiet"),
            vec!["cargo test --quiet".to_owned()]
        );
    }
}
