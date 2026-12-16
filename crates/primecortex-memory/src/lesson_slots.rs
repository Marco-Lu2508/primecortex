//! Typed-parameter predicates (T51, split out of
//! `lesson_generalise` for the file-size cap): the ordinary-
//! word stop set, quoted-literal shape, and the parameter-core
//! test the generaliser consults before slotting any token.

/// Ordinary English words that name no task parameter (T51
/// cause 3): function words and lesson-prose vocabulary. A token
/// in this set is never slotted, even when the prompt contains
/// it ("this site", "the cause", "with changed arguments").
pub const ORDINARY_WORDS: &[&str] = &[
    "this",
    "that",
    "with",
    "from",
    "into",
    "over",
    "under",
    "when",
    "then",
    "than",
    "site",
    "cause",
    "tool",
    "tools",
    "file",
    "files",
    "task",
    "steps",
    "step",
    "instead",
    "before",
    "after",
    "first",
    "again",
    "retry",
    "run",
    "use",
    "using",
    "the",
    "and",
    "for",
    "are",
    "was",
    "were",
    "has",
    "have",
    "will",
    "would",
    "directly",
    "exploring",
    "browsing",
    "broadly",
    "verification",
    "check",
    "checks",
    "changed",
    "arguments",
    "argument",
    "failing",
    "fail",
    "fails",
    "failed",
    "failure",
    "error",
    "errors",
    "workspace",
    "project",
    "test",
    "tests",
    "suite",
    "running",
    "takes",
    "many",
    "much",
    "more",
    "most",
    "only",
    "same",
    "other",
    "another",
    "each",
    "every",
    "all",
    "any",
    "one",
    "two",
    "its",
    "it",
    "is",
    "be",
    "in",
    "on",
    "at",
    "to",
    "of",
    "a",
    "an",
    "as",
    "by",
    "or",
    "if",
    "so",
    "no",
    "not",
    "now",
    "here",
    "there",
    "today",
    "follow",
    "open",
    "read",
    "write",
    "go",
    "get",
    "fix",
    "cause",
    "needs",
    "need",
    "required",
    "requires",
    "plain",
    "module",
    "helper",
    "output",
    "input",
    "result",
    "answer",
    "value",
    "values",
];

/// Whether `core` looks like an ordinary word (T51): length >= 3,
/// alphabetic, and dictionary-common (stopword set). Such tokens
/// are prose, never task parameters.
pub(crate) fn is_ordinary_word(core: &str) -> bool {
    core.len() >= 3
        && core.chars().all(|c| c.is_alphabetic())
        && ORDINARY_WORDS.contains(&core.to_ascii_lowercase().as_str())
}

/// Whether `core` is a quoted literal in `task_prompt`
/// (single/double/backtick-quoted span of length >= 3) AND
/// looks like a parameter value, not a program/word name: it
/// must contain a digit, separator, path or dot, or be a
/// multi-word literal. A bare quoted program name (`python3`,
/// a plain `tool`) stays prose (T51: `python3` must never slot).
pub(crate) fn is_quoted_in_prompt(core: &str, task_prompt: &str) -> bool {
    if core.len() < 3 {
        return false;
    }
    let shaped = core.contains('/')
        || core.contains('.')
        || core.contains('-')
        || core.contains('_')
        || core.contains(' ')
        || (core.bytes().any(|b| b.is_ascii_digit())
            && core.bytes().any(|b| !b.is_ascii_alphanumeric()));
    if !shaped {
        return false;
    }
    for q in ['\'', '"', '`'] {
        let needle = format!("{q}{core}{q}");
        if task_prompt.contains(&needle) {
            return true;
        }
    }
    false
}

/// Whether a bare `core` token (already punctuation-stripped)
/// is a task parameter worth a role slot (T51 cause 3): a digit
/// run, an id-like token (letters+digits), a file/URL token, or
/// a quoted literal — and NEVER an ordinary word.
pub(crate) fn is_parameter_core(core: &str, task_prompt: &str) -> bool {
    if core.bytes().all(|b| b.is_ascii_digit()) && core.len() >= 2 {
        return true;
    }
    if core.len() < 3 || is_ordinary_word(core) {
        return false;
    }
    // Id-like: mixes letters and digits AND carries a separator
    // or mixed-case/digit structure (ZX-9917, shop-2019) — a bare
    // program name (`python3`, `fmt2`) is alphanumeric-only and
    // stays prose (T51).
    let has_digit = core.bytes().any(|b| b.is_ascii_digit());
    let has_alpha = core.bytes().any(|b| b.is_ascii_alphabetic());
    if has_digit && has_alpha && (core.contains('-') || core.contains('_')) {
        return true;
    }
    // File/URL tokens unique to the task.
    if (core.contains('/') || core.contains('.')) && task_prompt.contains(core) {
        return true;
    }
    is_quoted_in_prompt(core, task_prompt)
}

/// Whether `token` (whitespace-split, original punctuation) is
/// a task parameter: its stripped core passes
/// [`is_parameter_core`], or it is a path segment carrying a
/// digit run inside a path-like token.
pub(crate) fn is_task_parameter(token: &str, task_prompt: &str, path_like: bool) -> bool {
    let core = token.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
    if is_parameter_core(core, task_prompt) {
        return true;
    }
    // Path segment carrying a digit run (shop-2019.html): only
    // inside path/URL/command tokens — bare words never qualify.
    path_like
        && core.len() > 4
        && core
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|seg| seg.len() >= 2 && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `text` would carry an UNTYPED `<value from the task>`
/// slot after generalisation (T51): such a lesson is refused
/// into the ledger (reason `untyped_value_slot`) rather than
/// stored with prose replaced by a placeholder.
#[must_use]
pub fn has_untyped_value_slot(text: &str) -> bool {
    text.contains("<value from the task>")
}
