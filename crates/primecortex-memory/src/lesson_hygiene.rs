//! Lesson hygiene predicates (T37, shared by the validator in
//! [`crate::lessons_quality`], the discovered writers in core,
//! and `prune_invalid_lessons`): the bookkeeping-tool catalogue,
//! garbled command items in backticked lists, and output-only
//! path lessons.
//!
//! The rules are deliberately syntactic and deterministic:
//! - a *meta tool* is a dotted tool name whose first segment is
//!   a bookkeeping family (`memory.*`, `skill.*`, `todo.*`,
//!   reflection/playbook tools, …) — lessons *about* such tools
//!   teach no workspace procedure;
//! - a *garbled command item* is one backticked list item that
//!   is not one complete command: it contains `;` or `---`
//!   fragments, or its first token is a lone flag;
//! - an *output file item* names a file by an output stem
//!   (`answer.txt`, `output.json`, …): a workspace path lesson
//!   ("go directly to …" / "short path …") listing one is
//!   pointing at a file the agent itself writes, not a place to
//!   look.

/// Bookkeeping tool families (first dotted segment) that lesson
/// text must never be *about*: retrying or navigating via a
/// memory/skill/todo/reflection tool teaches no reusable
/// workspace procedure. The single catalogue both the shared
/// validator and the pattern detectors consult.
pub const META_TOOL_PREFIXES: &[&str] = &[
    "memory",
    "skill",
    "todo",
    "reflect",
    "reflection",
    "playbook",
    "lesson",
    "checkpoint",
];

/// File extensions that mark a dotted token as a file name, not
/// a tool name (`memory.rs` is a file; `memory.add` is a tool).
const FILE_EXTENSIONS: &[&str] = &[
    ".rs", ".py", ".sh", ".txt", ".md", ".toml", ".json", ".yaml", ".yml", ".csv", ".ts", ".js",
    ".sql", ".log",
];

/// Output file stems: a bare file with one of these stems is a
/// file the agent writes as its answer, not an input to read.
const OUTPUT_STEMS: &[&str] = &["answer", "output", "result"];

/// Output file extensions for [`is_output_file_item`].
const OUTPUT_EXTENSIONS: &[&str] = &[".txt", ".json", ".md", ".csv", ".log", ".yaml", ".yml"];

fn core_token(token: &str) -> &str {
    token.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
        )
    })
}

/// Whether `name` is a meta/bookkeeping tool name: a dotted,
/// lowercase tool name whose first segment is in
/// [`META_TOOL_PREFIXES`]. Used on actual tool names by the
/// pattern detectors; lesson-text scanning goes through
/// [`contains_meta_tool`] (which also excludes file names).
#[must_use]
pub fn is_meta_tool_name(name: &str) -> bool {
    let lower = core_token(name).to_ascii_lowercase();
    let mut segments = lower.split('.');
    let Some(first) = segments.next() else {
        return false;
    };
    if !META_TOOL_PREFIXES.contains(&first) {
        return false;
    }
    // At least one more segment, every segment a tool-name word.
    let mut any_rest = false;
    for seg in segments {
        any_rest = true;
        if seg.is_empty()
            || !seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            return false;
        }
    }
    any_rest && lower.chars().next().is_some_and(|c| c.is_ascii_lowercase())
}

/// Whether any whitespace token of `text` is a meta tool name
/// (file names such as `memory.rs` do not count). This is the
/// validator's "lesson about a meta tool" detector.
#[must_use]
pub fn contains_meta_tool(text: &str) -> bool {
    text.split_whitespace().any(|token| {
        let core = core_token(token);
        let lower = core.to_ascii_lowercase();
        !FILE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) && is_meta_tool_name(core)
    })
}

/// Backticked spans of `text`, in order (an unpaired trailing
/// backtick is ignored).
#[must_use]
pub fn backticked_items(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('`') {
        // SAFETY-UTF8: `open + 1` crosses the ASCII backtick found by
        // `find` on the same string.
        #[allow(clippy::string_slice)]
        let after = &rest[open + 1..];
        match after.find('`') {
            Some(close) => {
                // SAFETY-UTF8: `close` is the byte index of the closing
                // backtick in `after` per `find` on the same string.
                #[allow(clippy::string_slice)]
                out.push(after[..close].trim().to_owned());
                // SAFETY-UTF8: `close + 1` crosses that ASCII backtick.
                rest = {
                    #[allow(clippy::string_slice)]
                    {
                        &after[close + 1..]
                    }
                };
            }
            None => break,
        }
    }
    out
}

/// Why one backticked list item is not one complete command, if
/// it is garbled: `Some(reason)` for `;` fragments (`./tool;`,
/// `sort ---;`) or `---` tokens. A lone leading flag
/// (`--fast`) is garbled only inside a workspace path lesson —
/// in a retry lesson it is the changed argument itself — see
/// [`path_item_is_garbled`]. Plain file items and complete
/// commands (`./tool --format=json`, `./ci/test.sh --fast`,
/// `cargo test`) return `None`.
#[must_use]
pub fn command_item_problem(item: &str) -> Option<&'static str> {
    let item = item.trim();
    if item.is_empty() {
        return Some("empty_command_item");
    }
    if item.contains("---") {
        return Some("garbled_command_item");
    }
    if item.contains(';') {
        return Some("garbled_command_item");
    }
    None
}

/// Whether `text` is a workspace path lesson (T37 items 2/4):
/// the "go directly to …" / "short path …" exploration shapes.
#[must_use]
pub fn is_workspace_path_lesson(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("go directly to") || lower.contains("short path")
}

/// [`command_item_problem`] plus the path-lesson lone-flag rule:
/// an item whose first token is a flag (`--format`,
/// `--format=json` alone) is a fragment, not a command to run.
#[must_use]
pub fn path_item_is_garbled(item: &str) -> bool {
    let item = item.trim();
    command_item_problem(item).is_some()
        || item
            .split_whitespace()
            .next()
            .is_some_and(|first| first.starts_with('-'))
}

/// Whether a whitespace token (punctuation stripped) is a
/// garbled fragment: starts with `---`. Catches unbackticked
/// command fragments in stored texts.
#[must_use]
pub fn token_is_garbled_fragment(token: &str) -> bool {
    core_token(token).trim_end_matches('.').starts_with("---")
}

/// Whether `item` (one backticked list item) names an output
/// file by stem (`answer.txt`, `output.json`, `result.md`):
/// a single path token whose basename stem is in
/// [`OUTPUT_STEMS`] and whose extension, if any, is a data
/// extension.
#[must_use]
pub fn is_output_file_item(item: &str) -> bool {
    let item = item.trim();
    if item.is_empty() || item.split_whitespace().count() != 1 {
        return false;
    }
    let base = item.rsplit('/').next().unwrap_or(item);
    let (stem, ext) = match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (
            stem.to_ascii_lowercase(),
            format!(".{ext}").to_ascii_lowercase(),
        ),
        _ => (base.to_ascii_lowercase(), String::new()),
    };
    OUTPUT_STEMS.contains(&stem.as_str())
        && (ext.is_empty() || OUTPUT_EXTENSIONS.contains(&ext.as_str()))
}

/// Whether a workspace path lesson points at an output file:
/// the text uses a path-lesson phrasing ("go directly to …" /
/// "short path …") and any backticked item is an
/// [`is_output_file_item`]. A path lesson with no other
/// informative item is the extreme case (the T37 `answer.txt`
/// shape); a list that merely also names the output file is
/// navigation plus the agent's own scratch, and is refused too
/// so old stores prune clean.
#[must_use]
pub fn path_lesson_names_output(text: &str) -> bool {
    if !is_workspace_path_lesson(text) {
        return false;
    }
    backticked_items(text)
        .iter()
        .any(|item| is_output_file_item(item))
}
