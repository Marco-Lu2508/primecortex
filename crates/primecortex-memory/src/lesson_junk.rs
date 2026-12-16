//! T44 junk predicates (moved out of `lesson_hygiene` for the
//! file-size cap): batch/meta retry subjects, generic-container
//! changed-keys lists, retry-only actions, and entry-page-only
//! paths. The shared validator in `crate::lessons_quality`
//! consults these at write, prune and serving time.

fn junk_core_token(token: &str) -> &str {
    token.trim_matches(|c: char| {
        matches!(
            c,
            '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
        )
    })
}

use crate::lesson_hygiene::{backticked_items, contains_meta_tool};

/// Whether a lesson text is *about* a batch/meta tool retry
/// (T44 item 5): a `browser.run`/`browser.cua` (multi-action batch
/// dispatch) or any `{meta}.…` tool named as the retry subject,
/// when the text is a retry lesson. `browser.run` is a batch tool:
/// its `actions` container carries the real procedure, and
/// "keys: actions" teaches nothing.
#[must_use]
pub fn is_batch_or_meta_subject(text: &str) -> bool {
    if contains_meta_tool(text) {
        return true;
    }
    const BATCH_TOOLS: &[&str] = &["browser.run", "browser.cua"];
    text.split_whitespace().any(|token| {
        let core = junk_core_token(token);
        BATCH_TOOLS.contains(&core.to_ascii_lowercase().as_str())
    })
}

/// Generic container keys a retry lesson's changed-keys list may
/// name without teaching an interface (T44 item 5): the changed
/// "structure" is only the envelope the real arguments ride in.
pub const GENERIC_CONTAINER_KEYS: &[&str] =
    &["actions", "args", "params", "input", "options", "query"];

/// Whether a `(keys: …)` list in `text` names only generic
/// containers (see [`GENERIC_CONTAINER_KEYS`]) — the junk shape
/// "retry it with changed arguments (keys: actions)".
#[must_use]
pub fn keys_list_is_generic_containers(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let Some(open) = lower.find("(keys:") else {
        return false;
    };
    // SAFETY-UTF8: `(keys:` is ASCII, so indices into `lower` (an
    // ASCII-lowercase copy, byte-length preserving) are boundaries.
    #[allow(clippy::string_slice)]
    let rest = &lower[open + 6..];
    let Some(close) = rest.find(')') else {
        return false;
    };
    // SAFETY-UTF8: `close` is the byte index of `)` in `rest` per
    // `find` on the same string.
    #[allow(clippy::string_slice)]
    let keys: Vec<&str> = rest[..close]
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .collect();
    !keys.is_empty() && keys.iter().all(|k| GENERIC_CONTAINER_KEYS.contains(k))
}

/// Whether the lesson's action is only "retry / try again" (T44
/// item 5): after the situation colon (or the whole text), the
/// imperative is a bare retry with no concrete follow-up — every
/// content token is a retry synonym or filler.
#[must_use]
pub fn action_is_only_retry(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let action = match lower.find(": ") {
        // SAFETY-UTF8: `colon + 2` crosses the ASCII ": " matched by
        // `find` on the same (ASCII-lowercased) string.
        #[allow(clippy::string_slice)]
        Some(colon) => lower[colon + 2..].trim(),
        None => lower.trim(),
    };
    if !(action.contains("retry") || action.contains("try again")) {
        return false;
    }
    const FILLER: &[&str] = &[
        "retry",
        "try",
        "again",
        "it",
        "the",
        "same",
        "call",
        "instead",
        "of",
        "repeating",
        "when",
        "if",
        "then",
        "and",
        "with",
        "a",
        "an",
        "once",
        "more",
    ];
    action
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty())
        .all(|w| FILLER.contains(&w))
}

/// Whether a path lesson names only an entry page (T44 items 2/5):
/// the named path is `index.html` (or the chain head alone) with no
/// further hop — an uninformative "go to the start page". Matches
/// backticked/`(path …)` mentions of an `index.html` basename.
#[must_use]
pub fn path_names_only_entry_page(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("path `") && !backticked_items(text).iter().any(|i| i.contains("index")) {
        return false;
    }
    backticked_items(text).iter().any(|item| {
        let base = item
            .trim()
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        base == "index.html" || base == "index.htm"
    })
}
