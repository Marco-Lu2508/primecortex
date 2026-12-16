//! T46 followed-detection: match a lesson's concrete action
//! tokens against tool-call arguments logged after injection.
//!
//! The old proxy (`lesson_followed` in `inject.rs`) matched
//! lowercased argument strings against symbol/path keys with
//! trigger-context exclusions that removed every path segment —
//! so the CI lesson's own command `./ci/test.sh --fast` could
//! never match (its segments were excluded as trigger context).
//! This module extracts action tokens from the lesson text
//! (commands, flags, paths, URLs, link texts, tool names),
//! normalises whitespace/quotes/path prefixes, and matches them
//! against later calls given as `name arguments-json` strings.

/// Normalise one token for comparison: strip surrounding quotes
/// and punctuation, collapse backslashes, drop a leading `./`.
fn norm_token(tok: &str) -> String {
    let mut t = tok.trim().replace('\\', "/");
    loop {
        let before = t.len();
        t = t
            .trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']'
                )
            })
            .to_owned();
        if t.len() == before {
            break;
        }
    }
    if let Some(rest) = t.strip_prefix("./") {
        t = rest.to_owned();
    }
    t.to_ascii_lowercase()
}

/// Tokens of one string (whitespace, then quote-aware splitting).
fn tokens_of(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in s.split(|c: char| c.is_whitespace()) {
        let t = norm_token(raw);
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// Concrete action tokens a lesson names: path/URL/tool tokens,
/// flags (`--fast`), quoted link texts, commands in backticks or
/// plain text (first token of a `path/to/x` or `tool --flag`
/// fragment), and identifier keys from the old proxy (kept as a
/// fallback). Trigger-context `exclude` tokens are NOT removed
/// wholesale: only a token that is exactly a scope segment with
/// no path/flag shape is dropped (the old blanket exclusion was
/// the bug).
#[must_use]
pub fn lesson_action_tokens(text: &str, exclude: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let excluded: Vec<String> = exclude.iter().map(|e| norm_token(e)).collect();
    let push = |tok: String, out: &mut Vec<String>| {
        if tok.len() >= 3 && !out.contains(&tok) {
            out.push(tok);
        }
    };
    // Backtick/quoted fragments: whole fragment + its tokens.
    for frag in text.split('`') {
        if frag.contains(' ') || frag.contains('/') {
            push(norm_token(frag), &mut out);
            for t in tokens_of(frag) {
                push(t, &mut out);
            }
        }
    }
    // Plain-text tokens: paths, URLs, flags, dotted tool names,
    // path segments of length >= 4 (e.g. `test.sh`).
    for raw in
        text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ';' | ',' | '"' | '\''))
    {
        let t = norm_token(raw);
        if t.is_empty() {
            continue;
        }
        let shaped = t.contains('/')
            || t.contains("://")
            || t.starts_with("--")
            || t.contains('.')
            || t.contains('_');
        if shaped {
            push(t.clone(), &mut out);
            if t.contains('/') {
                for seg in t.split('/') {
                    if seg.len() >= 4 {
                        push(seg.to_owned(), &mut out);
                    }
                }
            }
        }
    }
    // Quoted link texts ('Catalogue', 'Archive') are prose words:
    // keep only multi-word quoted phrases as navigation evidence.
    for frag in text.split('\'') {
        if frag.contains(' ') && frag.split_whitespace().count() >= 2 {
            push(norm_token(frag), &mut out);
        }
    }
    // Drop exact-excluded pure scope words (no shape, len < 8):
    // e.g. a lone scope segment must not earn credit by itself.
    out.retain(|t| {
        !(excluded.contains(t)
            && !t.contains('/')
            && !t.starts_with("--")
            && !t.contains('.')
            && t.chars().count() < 8)
    });
    out
}

/// Whether a later call string (`tool-name {json-args}` as logged
/// by the loop, or a bare arguments string) follows the lesson:
/// any action token appears (normalised) in the call string.
#[must_use]
#[allow(dead_code)] // kept as the text-only fallback the T46 tests pin
pub fn lesson_followed_v2(text: &str, exclude: &[String], later_calls: &[String]) -> bool {
    let tokens = lesson_action_tokens(text, exclude);
    if tokens.is_empty() {
        return false;
    }
    later_calls.iter().any(|call| {
        let hay = norm_token(call);
        let hay_tokens = tokens_of(&hay);
        tokens.iter().any(|t| {
            hay.contains(t.as_str())
                || hay_tokens.iter().any(|h| {
                    h == t || h.ends_with(&format!("/{t}")) || t.ends_with(&format!("/{h}"))
                })
        })
    })
}

/// Action tokens for followed detection (T44): prefer the
/// structured `action` field when the lesson carries one — it
/// names only the concrete move, without situation prose that
/// could spuriously match later calls. Falls back to the full
/// text for unstructured lessons.
#[must_use]
pub fn lesson_action_tokens_for(text: &str, action: &str, exclude: &[String]) -> Vec<String> {
    if !action.trim().is_empty() {
        lesson_action_tokens(action, exclude)
    } else {
        lesson_action_tokens(text, exclude)
    }
}

/// Whether later calls follow the lesson, preferring its
/// structured `action` (see [`lesson_action_tokens_for`]).
#[must_use]
pub fn lesson_followed_for(
    text: &str,
    action: &str,
    exclude: &[String],
    later_calls: &[String],
) -> bool {
    let tokens = lesson_action_tokens_for(text, action, exclude);
    if tokens.is_empty() {
        return false;
    }
    later_calls.iter().any(|call| {
        let hay = norm_token(call);
        let hay_tokens = tokens_of(&hay);
        tokens.iter().any(|t| {
            hay.contains(t.as_str())
                || hay_tokens.iter().any(|h| {
                    h == t || h.ends_with(&format!("/{t}")) || t.ends_with(&format!("/{h}"))
                })
        })
    })
}
