//! Find-based tag/entity scanners extracted from web_html (T50 size cap).
//! All indices come from find on the same string (or an
//! offset-identical ASCII-lowercase copy); see SAFETY-UTF8 notes.

use super::web_html::{collapse_lines, decode_entities, is_block_tag};
pub(crate) fn replace_ascii_case_insensitive(
    input: &str,
    needle: &str,
    replacement: &str,
) -> String {
    // `to_ascii_lowercase` preserves byte offsets exactly, so indices
    // found in `lower` are valid boundaries in `input`.
    let lower = input.to_ascii_lowercase();
    let needle_l = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = {
        // SAFETY-UTF8: `cursor` only ever lands just past an ASCII needle match in `lower` (same offsets as `input`).
        #[allow(clippy::string_slice)]
        lower[cursor..].find(&needle_l)
    } {
        let start = cursor + rel;
        // SAFETY-UTF8: `cursor`/`start` are boundaries per the note above.
        #[allow(clippy::string_slice)]
        out.push_str(&input[cursor..start]);
        out.push_str(replacement);
        cursor = start + needle_l.len();
    }
    // SAFETY-UTF8: `cursor` is a boundary (see above) or 0.
    #[allow(clippy::string_slice)]
    out.push_str(&input[cursor..]);
    out
}

/// Extract the document `<title>` text, if present and non-empty.
pub(crate) fn extract_title(html: &str) -> Option<String> {
    // `to_ascii_lowercase` preserves byte offsets exactly.
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    // SAFETY-UTF8: `start` per `find` on the offset-identical copy.
    #[allow(clippy::string_slice)]
    let after_open = start + html[start..].find('>')? + 1;
    // SAFETY-UTF8: `after_open` is a boundary (past ASCII `>`).
    #[allow(clippy::string_slice)]
    let end_rel = lower[after_open..].find("</title")?;
    // SAFETY-UTF8: `end_rel` is the byte index of `</title` in the suffix, so `after_open + end_rel` is a boundary in `html` too.
    #[allow(clippy::string_slice)]
    let raw = &html[after_open..after_open + end_rel];
    let title = collapse_lines(&decode_entities(&strip_tags(raw, false)));
    if title.is_empty() { None } else { Some(title) }
}

/// Strip inline markup from a short fragment (search titles/snippets):
/// tags removed without line breaks, entities decoded, runs of
/// whitespace collapsed to single spaces.
pub(crate) fn inline_text(fragment: &str) -> String {
    let decoded = decode_entities(&strip_tags(fragment, false));
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Remove every `<open…close…>` block. An unclosed block drops the
/// rest of the input (browser-like enough for script/style bodies).
pub(crate) fn remove_block(input: &str, open: &str, close: &str) -> String {
    // `to_ascii_lowercase` preserves byte offsets, so indices found in
    // `lower` are valid slice points in `input` (matches found are at
    // ASCII tag boundaries).
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = {
        // SAFETY-UTF8: `search` only ever lands just past an ASCII close tag in `lower` (offset-identical to `input`).
        #[allow(clippy::string_slice)]
        lower[search..].find(open)
    } {
        let start = search + rel;
        // SAFETY-UTF8: `cursor`/`start`` are boundaries per above.
        #[allow(clippy::string_slice)]
        out.push_str(&input[cursor..start]);
        let close_rel = {
            // SAFETY-UTF8: `start` is a boundary in `lower` (offset-identical to `input`).
            #[allow(clippy::string_slice)]
            lower[start..].find(close)
        };
        match close_rel {
            Some(close_rel) => {
                let after = start + close_rel + close.len();
                cursor = after;
                search = after;
            }
            None => {
                cursor = input.len();
                break;
            }
        }
    }
    // SAFETY-UTF8: `cursor` is a boundary or `input.len()`.
    #[allow(clippy::string_slice)]
    out.push_str(&input[cursor..]);
    out
}

/// Strip all HTML tags. When `block_newlines` is set, block-level
/// tags additionally emit a newline. A stray trailing `<` without a
/// closing `>` is kept as literal text.
pub(crate) fn strip_tags(input: &str, block_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(rel) = rest.find('<') {
        // SAFETY-UTF8: `rel` is the byte index of `<` in `rest` per `find` on the same string.
        #[allow(clippy::string_slice)]
        out.push_str(&rest[..rel]);
        // SAFETY-UTF8: `rel + 1` crosses the ASCII `<`.
        #[allow(clippy::string_slice)]
        let after_tag_open = &rest[rel + 1..];
        let Some(end_rel) = after_tag_open.find('>') else {
            // SAFETY-UTF8: `rel` is a boundary (see above).
            #[allow(clippy::string_slice)]
            out.push_str(&rest[rel..]);
            return out;
        };
        if block_newlines {
            // SAFETY-UTF8: `end_rel` is the byte index of `>` in `after_tag_open` per `find` on the same string.
            #[allow(clippy::string_slice)]
            let tag_inner = &after_tag_open[..end_rel];
            if is_block_tag(tag_inner) {
                out.push('\n');
            }
        }
        // SAFETY-UTF8: `end_rel + 1` crosses the ASCII `>`.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &after_tag_open[end_rel + 1..]
            }
        };
    }
    out.push_str(rest);
    out
}
