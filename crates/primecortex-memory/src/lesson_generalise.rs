//! Role-slot generalisation (T44 item 2, split out of
//! `lesson_structure` for the file-size cap): task parameters
//! become named slots, path segments collapse across writers,
//! and the recurrence scan the contrast gate consults.

use crate::lessons::Lesson;
use crate::rank::normalize_text;
use primecortex_types::Result;

/// Role-slot rendering for a task-parameter token (T44 item 2):
/// a 4-digit year → `<year from the task>`; a pure-digits token →
/// `<n from the task>`; everything else names its role from the
/// nearest preceding flag (`--id <id from the task>`), else
/// `<value from the task>`.
#[must_use]
pub fn role_slot(token: &str, flag_hint: Option<&str>) -> String {
    let core = token.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
    // A flag-named value wins over the generic numeric slot: the
    // lesson reads `--id <id from the task>`, naming the ROLE the
    // value fills (T44 item 2's example).
    if let Some(flag) = flag_hint
        && !flag.is_empty()
    {
        return format!("<{flag} from the task>");
    }
    if core.len() == 4 && core.bytes().all(|b| b.is_ascii_digit()) {
        return "<year from the task>".to_owned();
    }
    if !core.is_empty() && core.bytes().all(|b| b.is_ascii_digit()) {
        return "<n from the task>".to_owned();
    }
    "<value from the task>".to_owned()
}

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
fn is_ordinary_word(core: &str) -> bool {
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
fn is_quoted_in_prompt(core: &str, task_prompt: &str) -> bool {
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
fn is_parameter_core(core: &str, task_prompt: &str) -> bool {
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
fn is_task_parameter(token: &str, task_prompt: &str, path_like: bool) -> bool {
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

/// Whether a whitespace token is a path/URL/command token worth
/// digit-run slotting: contains `/` or `://`, starts with a flag,
/// or is a backticked filename carrying a digit run. Deliberately
/// narrow — prose (`4213`, `Zweigwerk`) never qualifies.
fn is_path_token(token: &str) -> bool {
    if token.contains('/') || token.contains("://") {
        return true;
    }
    if token.starts_with("--") || token.starts_with("`--") {
        return true;
    }
    token.starts_with('`')
        && token.trim_matches('`').contains('.')
        && token.chars().any(|c| c.is_ascii_digit())
}

/// Rewrite one backticked/path-ish token: every digit run inside a
/// path/URL/command becomes a role slot, the rest is kept. A token
/// with no digit run is returned unchanged.
fn generalise_token(token: &str, flag_hint: Option<&str>) -> String {
    // Split the token into (lead punctuation, core, trail
    // punctuation) so backticks/quotes/parens are preserved and
    // only digit runs inside the CORE become slots. A leading `/`
    // is stripped with the other lead punctuation and re-added
    // only when the core itself is a path (starts with `/`).
    let lead_len = token.len() - token.trim_start_matches(['`', '"', '\'', '(', '[']).len();
    let (lead, rest) = token.split_at(lead_len);
    let trail_len = rest.len()
        - rest
            .trim_end_matches(|c: char| {
                matches!(c, '`' | '"' | '\'' | ')' | ']' | '>' | ',' | ';' | ':')
            })
            .len();
    let (core, trail) = rest.split_at(rest.len() - trail_len);
    // A pure flag (`--format=json`) has no path part worth
    // slotting — only its digit-run VALUES slot (none here).
    let slotted = {
        let mut out = String::with_capacity(core.len());
        let chars: Vec<char> = core.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i].is_ascii_digit() {
                let mut j = i;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                let run: String = chars[i..j].iter().collect();
                if run.len() >= 2 {
                    out.push_str(&role_slot(&run, flag_hint));
                    i = j;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    };
    format!("{lead}{slotted}{trail}")
}

/// Generalise task parameters out of a lesson text (T44 item 2):
/// tokens that also appear in `task_prompt` (numbers, years, ids,
/// quoted names) and digit runs inside paths/URLs/commands are
/// replaced by role slots (`shop-<year from the task>.html`,
/// `--id <id from the task>`). Everything else is untouched, so an
/// already-general lesson passes through byte-identical.
#[must_use]
pub fn generalise_lesson_text(text: &str, task_prompt: &str) -> String {
    // Work token-by-token over the ORIGINAL punctuation, but slot
    // whole cores only: path/URL/command tokens get their digit
    // runs slotted in place (keeping backticks/punctuation), flag
    // values get a named role, everything else is untouched.
    let mut out: Vec<String> = Vec::new();
    let mut prev_flag: Option<String> = None;
    for token in text.split_whitespace() {
        let lowered = token.to_ascii_lowercase();
        let path_like = is_path_token(token);
        if path_like {
            out.push(generalise_token(token, prev_flag.as_deref()));
        } else if is_task_parameter(token, task_prompt, false) {
            out.push(role_slot(token, prev_flag.as_deref()));
        } else {
            out.push(token.to_owned());
        }
        if lowered.starts_with("--") {
            prev_flag = Some(
                lowered
                    .trim_start_matches('-')
                    .split(['=', ':'])
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '('))
                    .to_owned(),
            );
        } else if !token.is_empty() && !token.starts_with('-') {
            // A value token consumes the flag hint.
            prev_flag = None;
        }
    }
    out.join(" ")
}

/// Collapse a path segment that differs across writers (T44 item 2,
/// second bullet): `new_path` against an earlier same-scope
/// lesson's path — segments that differ (and look parametric:
/// digits or `{n}`) become `{n}`. Segment counts must match.
#[must_use]
pub fn collapse_path_pattern(new_path: &str, earlier_path: &str) -> String {
    let new_segs: Vec<&str> = new_path.split('/').collect();
    let old_segs: Vec<&str> = earlier_path.split('/').collect();
    if new_segs.len() != old_segs.len() {
        return new_path.to_owned();
    }
    new_segs
        .iter()
        .zip(old_segs.iter())
        .map(|(n, o)| {
            let parametric = |s: &str| s.contains("{n}") || s.chars().any(|c| c.is_ascii_digit());
            if n == o || !(parametric(n) && parametric(o)) {
                (*n).to_owned()
            } else {
                "{n}".to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Recurrence count (T44 item 3c): how many stored lessons in
/// `scope` share `normalized_text`, excluding rows from
/// `exclude_session`. The caller counts the current proposal as
/// the second sighting when this returns ≥1 from another session.
pub fn same_scope_recurrences(
    store: &crate::store::MemoryStore,
    scope: &str,
    normalized_text: &str,
    exclude_session: &str,
) -> Result<usize> {
    let all = store.all_lessons()?;
    Ok(all
        .iter()
        .filter(|l| {
            l.scope_glob == scope
                && normalize_text(&l.text) == normalized_text
                && l.provenance.source_session != exclude_session
        })
        .count())
}

/// Whether `lesson` is an auto-detected candidate for the contrast
/// gate: not agent-written, not verified, not force. Sub-trajectory
/// and verified-outcome rows from the discovered/pair writers are
/// auto; agent-reported rows are exempt (the agent is the evidence).
#[must_use]
pub fn contrast_gated(lesson: &Lesson) -> bool {
    !lesson.force && !lesson.provenance.agent_reported && !lesson.provenance.verified_outcome
}
