//! T56 durability gate for environment facts and corrections.
//!
//! Refuses content that is only a result value tied to one
//! specific request. Rules are generic with no task-specific
//! strings. A request reference (the words question, item,
//! task or request followed by a number, or a compact Q plus
//! digits) combined with a value or answer, and without a
//! reusable rule, is refused. Reusable rules state structure,
//! units, naming, joins, formats or traps with identifiers.
//! Mixed texts keep only the reusable clause when it cuts
//! cleanly at a clause boundary.

/// Ledger reason for durability refusals (T56).
pub const REJECT_ONE_OFF: &str = "one_off_result";

/// Outcome of the durability gate for one fact text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DurabilityVerdict {
    /// Durable: keep as-is.
    Keep,
    /// One-off result: refuse (`one_off_result`).
    Refuse,
    /// Mixed: keep only this rewritten text (rule part).
    KeepPart(String),
}

/// Whether `text` references one specific request by number.
fn has_request_ref(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for kw in [
        "question", "item", "task", "request", "scan", "step", "round", "turn", "hand", "trial",
    ] {
        let mut rest = lower.as_str();
        while let Some(pos) = rest.find(kw) {
            let Some(after) = rest.get(pos + kw.len()..) else {
                break;
            };
            let after = after.trim_start();
            if after.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                return true;
            }
            let Some(next) = rest.get(pos + kw.len()..) else {
                break;
            };
            rest = next;
        }
    }
    // Compact `Q<digits>` form (word-boundary-ish: preceded by
    // start/space/punctuation, followed by digit then boundary).
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'q'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && i + 1 < bytes.len()
            && bytes[i + 1].is_ascii_digit()
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Reusable-rule shape: identifiers, units or structure words.
fn has_reusable_shape(text: &str) -> bool {
    let lower0 = text.to_ascii_lowercase();
    if text.contains('`')
        && (lower0.contains("cents")
            || lower0.contains("dollars")
            || lower0.contains("divide")
            || lower0.contains("per "))
    {
        return true;
    }
    let mut ident_like = 0usize;
    for raw in text.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '"' | '\'')
    }) {
        let tok = raw.trim_matches(|c: char| matches!(c, '`' | '<' | '>' | '=' | ':'));
        let shaped = (tok.contains('_') && tok.len() >= 5)
            || (tok.contains('.') && tok.chars().any(|c| c.is_ascii_alphabetic()))
            || (tok.contains('=') && tok.chars().any(|c| c.is_ascii_alphabetic()));
        if shaped {
            ident_like += 1;
        }
    }
    if ident_like >= 2 {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    [
        " is in cents",
        " is in dollars",
        " joined to ",
        " join ",
        "column",
        "stores ",
        "denotes",
        "means ",
        "filter",
        "denominator",
        "distinct ",
        "schema",
        "table ",
        "unit",
        "format",
        "contains ",
        "holds ",
        "covers ",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// Statement ends in a bare result value.
fn ends_in_value(text: &str) -> bool {
    let t = text.trim().trim_end_matches('.');
    let last = t.rsplit([' ', ':']).next().unwrap_or(t).trim();
    !last.is_empty()
        && last
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '%' | '-' | '/'))
        && last.chars().any(|c| c.is_ascii_digit())
}

/// Computed-value framing (see gate docs).
fn is_computed_value_framing(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("correct ") {
        return false;
    }
    // `correct ...(...)=<digits>.<many digits>`
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            let mut j = i + 1;
            let mut digits = 0;
            let mut dot = false;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
                if bytes[j] == b'.' {
                    if dot {
                        break;
                    }
                    dot = true;
                } else {
                    digits += 1;
                }
                j += 1;
            }
            if dot && digits >= 9 {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Scoped-incorrect framing (see gate docs).
fn is_scoped_incorrect_framing(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("this question")
        && (lower.contains("incorrect") || lower.contains("is wrong"))
        && (ends_in_value(text) || lower.contains("is right"))
}

/// Scoped-answer framing (see gate docs).
fn is_scoped_answer_framing(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("question")
        && (lower.contains("correct scope was")
            || lower.contains("correct scope is")
            || lower.contains("correct answer"))
        && text.contains('(')
}

/// Answer framing: the statement IS one request's answer
/// ("correct answer is 8, reached via ...") — even with
/// identifiers, the content is that request's result.
fn is_answer_framing(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("answer is") || lower.contains("correct answer")
}

/// Gate one fact/correction text (T56 item 1, exact rule):
/// REFUSE when (a) it references one specific request by
/// number AND (b) it carries no reusable shape (identifiers /
/// units / structure language) — OR it is a bare wrong/right
/// value contrast ending in a value with nothing reusable.
/// MIXED (request ref + reusable shape): keep only the clause
/// carrying the reusable shape when it cuts cleanly at a
/// `, and ` / `; ` / `, with ` boundary, else refuse.
#[must_use]
pub fn gate_fact_durability(text: &str) -> DurabilityVerdict {
    let req_ref = has_request_ref(text);
    let reusable = has_reusable_shape(text);
    if is_computed_value_framing(text) {
        return DurabilityVerdict::Refuse;
    }
    if is_scoped_incorrect_framing(text) {
        return DurabilityVerdict::Refuse;
    }
    if is_scoped_answer_framing(text) {
        return DurabilityVerdict::Refuse;
    }
    if !req_ref && is_value_contrast(text) {
        return DurabilityVerdict::Refuse;
    }
    if !req_ref && !looks_value_only(text) {
        return DurabilityVerdict::Keep;
    }
    if req_ref && is_answer_framing(text) {
        return DurabilityVerdict::Refuse;
    }
    if req_ref && reusable {
        if let Some(part) = reusable_clause(text) {
            return DurabilityVerdict::KeepPart(part);
        }
        // No clean cut: refuse only value-terminated one-offs;
        // long rule-bearing statements keep (incidental ref).
        if ends_in_value(text) && text.chars().count() <= 220 {
            return DurabilityVerdict::Refuse;
        }
        return DurabilityVerdict::Keep;
    }
    if req_ref {
        return DurabilityVerdict::Refuse;
    }
    // No request ref but value-only contrast: wrong/right
    // framing whose content is counts/values, not a rule.
    if looks_value_only(text) && !reusable {
        return DurabilityVerdict::Refuse;
    }
    if is_value_contrast(text) {
        return DurabilityVerdict::Refuse;
    }
    DurabilityVerdict::Keep
}

/// Wrong/right bare-value contrast.
fn is_value_contrast(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if !(lower.contains("wrong") && lower.contains("right")) {
        return false;
    }
    // Bare count/value contrast: starts with a number and the
    // "right" side states another number — identifiers naming
    // where the count came from do not make it a rule.
    let starts_number = text
        .trim_start()
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit());
    if starts_number && lower.contains(" is right") {
        return true;
    }
    let rules = [
        " is in cents",
        " is in dollars",
        "denotes",
        "joined to",
        "stores ",
        "means ",
        "filter",
        "denominator",
        "schema",
        "column",
        "is the ",
        "is used",
        "use ",
        "using ",
        "counting ",
        "must ",
        "so ",
    ];
    !rules.iter().any(|r| lower.contains(r))
}

/// Bare value contrast helper.
fn looks_value_only(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let contrast = lower.contains("wrong") || lower.contains("incorrect");
    contrast && ends_in_value(text) && !has_reusable_shape(text) && text.chars().count() <= 140
}

/// Extract the reusable clause of a mixed text at a clean
/// boundary (the clause WITH reusable shape, request refs
/// stripped). `None` when no clean cut exists.
fn reusable_clause(text: &str) -> Option<String> {
    for sep in [", and ", "; ", ";", ", with ", ", where ", " — ", ": "] {
        if let Some((left, right)) = text.split_once(sep) {
            for cand in [left, right] {
                let c = cand.trim().trim_end_matches('.');
                if has_reusable_shape(c) && !has_request_ref(c) && c.chars().count() >= 25 {
                    return Some(c.to_owned());
                }
            }
        }
    }
    None
}
