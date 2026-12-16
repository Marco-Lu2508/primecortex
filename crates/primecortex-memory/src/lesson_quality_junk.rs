//! T44 junk verdicts for the shared lesson validator (split
//! out of `lessons_quality` for the file-size cap): the
//! bare-`<value>` placeholder rule, batch/meta retries,
//! retry-only actions, and entry-page-only paths. Returns the
//! first refusal reason, or `None` when the text passes.

/// First T44 junk refusal reason for `text`, if any.
#[must_use]
pub fn junk_verdict_reason(text: &str) -> Option<&'static str> {
    // T44 junk (batch/meta subjects, generic-container retries,
    // retry-only actions, entry-page-only paths, redacted
    // `<value>` placeholders): checked here so write, prune and
    // serving all refuse the same shapes.
    // T44: a BARE `<value>` placeholder (a redacted answer hop)
    // is refused. Two legitimate shapes pass: a backticked
    // template (`` `<setting>_ms = <value>` `` — a pattern the
    // reader fills from the task, and the token carrying it is
    // the LAST word of the span, so "backticked" is judged over
    // the span, not the whitespace token), and prose naming the
    // same value under any other key. A quoted navigation hop
    // (`'<value>'`) and a standalone un-backticked token refuse.
    let spans: Vec<String> = crate::lesson_hygiene::backticked_items(text)
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let in_template = spans.iter().any(|s| s.contains("<value>"));
    if !in_template
        && text.split_whitespace().any(|t| {
            let core = t.trim_matches(|c: char| {
                matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';' | ':')
            });
            core == "<value>" || core == "'<value>'"
        })
    {
        return Some("redacted_value_placeholder");
    }
    // T51 cause 3: an UNTYPED role slot (`<value from the task>`)
    // means generalisation replaced prose it could not type —
    // refuse into the ledger rather than store it. Typed slots
    // (`<year from the task>`, `<id from the task>`, `<n ...>`)
    // stay.
    if crate::lesson_generalise::has_untyped_value_slot(text) {
        return Some("untyped_value_slot");
    }
    let lower_retry = text.to_ascii_lowercase();
    let is_retry_lesson = lower_retry.contains("retry") || lower_retry.contains("try again");
    if is_retry_lesson
        && (crate::lesson_junk::is_batch_or_meta_subject(text)
            || crate::lesson_junk::keys_list_is_generic_containers(text))
    {
        return Some("batch_or_meta_retry");
    }
    if crate::lesson_junk::action_is_only_retry(text) {
        return Some("retry_only_action");
    }
    if crate::lesson_junk::path_names_only_entry_page(text) {
        return Some("entry_page_only_path");
    }
    None
}
