//! Anti-junk guards for discovered-procedure lessons (T32):
//! a draft lesson (template or reflector-drafted) is sanitized
//! before it may enter the lesson store.
//!
//! Rules, in order:
//! 1. **Secrets refuse the lesson outright** — credential-shaped
//!    markers (`password`, `api_key`, `secret`, `authorization:`,
//!    `bearer `, private-key headers) or a long mixed
//!    alphanumeric token (≥32 chars, letters + digits, no path
//!    separators) anywhere in the draft → `None`.
//! 2. **Absolute paths are reduced to the file name** and the
//!    turn's cwd prefix is stripped, so temp-dir roots never
//!    survive.
//! 3. **URLs collapse to their path pattern** (scheme, host and
//!    port excluded, per-instance id segments → `{n}`) and bare
//!    `host:port` tokens lose the port.
//! 4. **Task answer values are stripped**: numbers, prices,
//!    quoted strings, code-like tokens and mid-sentence
//!    capitalized names taken from the turn's final answer are
//!    replaced by `<value>` wherever the draft contains them as
//!    whole tokens.
//!
//! The deterministic templates in `discovered.rs` are built from
//! sanitized shapes (program/flag/tool names only), so the guard
//! is a belt-and-suspenders pass there; for reflector drafts it
//! is the enforcement point.

/// Hard cap applied by the guard (chars).
pub(crate) const GUARD_MAX_CHARS: usize = 600;

const SECRET_MARKERS: &[&str] = &[
    "password",
    "passwd",
    "api_key",
    "api-key",
    "apikey",
    "client_secret",
    "private key",
    "authorization:",
    "bearer ",
    "begin rsa",
    "begin openssh",
    "begin ec ",
];

fn token_core(token: &str) -> (&str, &str, &str) {
    let lead_len = token.len()
        - token
            .trim_start_matches(['"', '\'', '`', '(', '[', '<'])
            .len();
    // SAFETY-UTF8: `lead_len` is the byte length of trimmed ASCII lead
    // punctuation, a boundary of `token`; split_at cannot split a char.
    let (lead, rest) = token.split_at(lead_len);
    let trail_len = rest.len()
        - rest
            .trim_end_matches(['"', '\'', '`', ')', ']', '>', '.', ',', ';', ':'])
            .len();
    // SAFETY-UTF8: `rest.len() - trail_len` is the byte length of the
    // core after trimming ASCII trail punctuation — a boundary.
    let (core, trail) = rest.split_at(rest.len() - trail_len);
    (lead, core, trail)
}

/// Whether `text` carries a secret-shaped marker or token.
#[must_use]
pub(crate) fn contains_secret_like(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if SECRET_MARKERS.iter().any(|m| lower.contains(m)) {
        return true;
    }
    if lower.contains("sk-") && lower.split_whitespace().any(|t| t.len() >= 20) {
        return true;
    }
    for token in text.split_whitespace() {
        let (_, core, _) = token_core(token);
        if core.len() >= 32
            && !core.contains('/')
            && core
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '='))
            && core.chars().any(|c| c.is_ascii_alphabetic())
            && core.chars().any(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

/// Answer values of the final answer that must never appear in a
/// stored lesson: numbers/prices (≥2 chars), quoted strings,
/// code-like tokens (letters + digits, ≥6 chars) and capitalized
/// mid-sentence names.
fn answer_values(final_answer: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |v: &str, out: &mut Vec<String>| {
        let v = v.trim();
        if !v.is_empty() && !out.iter().any(|x| x == v) {
            out.push(v.to_owned());
        }
    };
    // Numbers and prices: digit runs with internal `.`/`,`/`%`.
    let bytes: Vec<char> = final_answer.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() || bytes[i] == '$' || bytes[i] == '€' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit() || matches!(bytes[i], '.' | ',' | '%'))
            {
                i += 1;
            }
            let raw: String = bytes[start..i].iter().collect();
            let cleaned = raw.trim_matches(|c| matches!(c, '.' | ',' | '%'));
            if cleaned.chars().filter(|c| c.is_ascii_digit()).count() >= 2 {
                push(cleaned, &mut out);
            }
        } else {
            i += 1;
        }
    }
    // Quoted strings.
    let mut rest = final_answer;
    while let Some(open) = rest.find('"') {
        // SAFETY-UTF8: `open + 1` crosses the ASCII `"` found by `find`.
        #[allow(clippy::string_slice)]
        let after = &rest[open + 1..];
        match after.find('"') {
            Some(close) if (3..=40).contains(&close) => {
                // SAFETY-UTF8: `close` is the byte index of the closing
                // `"` in `after` per `find` on the same string.
                #[allow(clippy::string_slice)]
                let quoted = &after[..close];
                push(quoted, &mut out);
                // SAFETY-UTF8: `close + 1` crosses that ASCII `"`.
                rest = {
                    #[allow(clippy::string_slice)]
                    {
                        &after[close + 1..]
                    }
                };
            }
            _ => break,
        }
    }
    // Code-like tokens and mid-sentence capitalized names.
    let mut prev_ends_sentence = true;
    for token in final_answer.split_whitespace() {
        let (_, core, _) = token_core(token);
        if core.len() >= 6
            && core
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            && core.chars().any(|c| c.is_ascii_alphabetic())
            && core.chars().any(|c| c.is_ascii_digit())
        {
            push(core, &mut out);
        }
        let mut chars = core.chars();
        if let Some(first) = chars.next()
            && first.is_uppercase()
            && chars.next().is_some_and(|c| c.is_lowercase())
            && core.len() >= 4
            && core.chars().all(|c| c.is_alphabetic())
            && !prev_ends_sentence
        {
            push(core, &mut out);
        }
        prev_ends_sentence = token.ends_with('.') || token.ends_with('!') || token.ends_with('?');
    }
    out.sort_by_key(|v| std::cmp::Reverse(v.len()));
    out
}

fn sanitize_token(token: &str) -> String {
    let (lead, core, trail) = token_core(token);
    if core.is_empty() {
        return token.to_owned();
    }
    let sanitized = if core.contains("://") {
        primecortex_memory::url_path_pattern(core)
    } else if core.starts_with('/') && !core.contains('{') {
        core.rsplit('/').next().unwrap_or(core).to_owned()
    } else if let Some((host, port)) = core.rsplit_once(':')
        && host.contains('.')
        && (2..=5).contains(&port.len())
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        host.to_owned()
    } else {
        core.to_owned()
    };
    format!("{lead}{sanitized}{trail}")
}

pub(crate) fn guard_discovered_text_with_prompt(
    text: &str,
    final_answer: &str,
    cwd: &str,
    task_prompt: &str,
) -> Option<String> {
    // T44: a redacted `<value>` hop is never stored — the guard
    // drops the hop (token) and, if the lesson still carries the
    // placeholder, refuses it (the shared validator also refuses).
    let without_hops: Vec<&str> = text
        .split_whitespace()
        .filter(|t| !t.contains("<value>"))
        .collect();
    let cleaned = without_hops.join(" ");
    guard_discovered_text_inner(&cleaned, final_answer, cwd, task_prompt)
}

/// Sanitize one draft lesson (see module docs). Returns `None`
/// when the draft carries a secret or nothing usable remains.
#[must_use]
pub(crate) fn guard_discovered_text(text: &str, final_answer: &str, cwd: &str) -> Option<String> {
    guard_discovered_text_with_prompt(text, final_answer, cwd, "")
}

fn slot_answer_value(token: &str) -> String {
    // Whole-token role slot (T51): only a TYPED parameter may
    // slot — a digit run (year/n) or an id-like token (letters +
    // digits -> the value slot). An ordinary word that happens
    // to equal an answer value is PROSE: dropping the token
    // (keeping surrounding punctuation) preserves the sentence
    // instead of replacing a word with a placeholder.
    let (lead, core, trail) = token_core(token);
    if core.is_empty() {
        return token.to_owned();
    }
    if core.len() == 4 && core.bytes().all(|b| b.is_ascii_digit()) {
        return format!("{lead}<year from the task>{trail}");
    }
    if core.bytes().all(|b| b.is_ascii_digit()) {
        return format!("{lead}<n from the task>{trail}");
    }
    // Id-like or ordinary word matching an answer value: DROP
    // the token (keep the punctuation frame). An untyped slot is
    // never emitted here (T51) — the validator refuses it, and a
    // dropped value keeps the sentence readable.
    format!("{lead}{trail}")
}

fn guard_discovered_text_inner(
    text: &str,
    final_answer: &str,
    cwd: &str,
    task_prompt: &str,
) -> Option<String> {
    if contains_secret_like(text) {
        return None;
    }
    let stripped_cwd = if cwd.is_empty() {
        text.to_owned()
    } else {
        text.replace(&format!("{cwd}/"), "").replace(cwd, ".")
    };
    let values = answer_values(final_answer);
    let mut tokens: Vec<String> = Vec::new();
    for token in stripped_cwd.split_whitespace() {
        let sanitized = sanitize_token(token);
        let (lead, core, trail) = token_core(&sanitized);
        let _ = (lead, trail);
        if !core.is_empty()
            && values.iter().any(|v| {
                v == core
                    || (v.eq_ignore_ascii_case(core)
                        && v.len() >= 4
                        && !v.chars().all(|c| c.is_ascii_digit()))
            })
        {
            if sanitized.contains('/') || sanitized.contains("://") {
                // Path/URL token: slot digit runs in place.
                tokens.push(primecortex_memory::generalise_lesson_text(
                    &sanitized,
                    task_prompt,
                ));
            } else {
                tokens.push(slot_answer_value(&sanitized));
            }
        } else {
            tokens.push(sanitized);
        }
    }
    let _ = task_prompt;
    let joined: String = tokens.join(" ");
    let capped: String = joined.chars().take(GUARD_MAX_CHARS).collect();
    let capped = capped.trim().to_owned();
    if capped.is_empty() || contains_secret_like(&capped) {
        return None;
    }
    // T35: the shared quality validator is the last gate (raw
    // tool output, JSON echoes, tool chains, plumbing-only).
    let verdict = primecortex_memory::lessons_quality::validate_lesson_text(&capped);
    if std::env::var("PC_GUARD_PROBE").is_ok() {
        eprintln!(
            "GUARD3: {capped:?} => {} / {}",
            verdict.passed, verdict.reason
        );
    }
    if !verdict.passed {
        return None;
    }
    Some(capped)
}
