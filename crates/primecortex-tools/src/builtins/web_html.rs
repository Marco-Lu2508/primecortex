//! Minimal HTML-to-text extraction for `web.fetch`.
//!
//! Deliberately dependency-free (no HTML parser crate): removes
//! `script`/`style` blocks and comments, turns block-level tags into
//! line breaks, strips all remaining tags, decodes the common HTML
//! entities (named + numeric), and collapses whitespace per line.
//! This is a text extractor, not a sanitizer or a DOM: malformed
//! markup may lose structure, `<pre>` formatting is flattened, and
//! inline elements never insert spaces (`a<b>b</b>` stays `ab`).
//! That is acceptable for feeding static page text to a model.

/// Block-level tags that become a line break when stripped.
const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "dd",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "td",
    "th",
    "tr",
    "ul",
];

/// Extract readable plain text from an HTML document.
pub(crate) fn html_to_text(html: &str) -> String {
    let without_scripts = remove_block(html, "<script", "</script");
    let without_styles = remove_block(&without_scripts, "<style", "</style");
    let without_comments = remove_block(&without_styles, "<!--", "-->");
    let stripped = strip_tags(&without_comments, true);
    let decoded = decode_entities(&stripped);
    collapse_lines(&decoded)
}

/// Readability-style HTML → clean Markdown extractor for scraping & research.
/// Strips `<script>`, `<style>`, `<nav>`, `<footer>`, `<aside>`, `<noscript>` chrome,
/// converts headings (`<h1>`–`<h3>`), list items (`<li>`), and `<pre>` code blocks
/// into clean Markdown, and decodes HTML entities.
pub(crate) fn html_to_markdown(html: &str) -> String {
    let mut s = remove_block(html, "<script", "</script");
    s = remove_block(&s, "<style", "</style");
    s = remove_block(&s, "<noscript", "</noscript");
    s = remove_block(&s, "<nav", "</nav");
    s = remove_block(&s, "<footer", "</footer");
    s = remove_block(&s, "<aside", "</aside");
    s = remove_block(&s, "<!--", "-->");

    // Promote structural tags into Markdown markers before stripping remaining tags.
    let replacements = [
        ("<h1", "\n\n# <h1"),
        ("<h2", "\n\n## <h2"),
        ("<h3", "\n\n### <h3"),
        ("<li", "\n- <li"),
        ("<pre", "\n```\n<pre"),
        ("</pre>", "\n```\n"),
        ("<blockquote", "\n> <blockquote"),
    ];
    for (pat, rep) in replacements {
        s = replace_ascii_case_insensitive(&s, pat, rep);
    }
    let stripped = strip_tags(&s, true);
    let decoded = decode_entities(&stripped);
    collapse_lines(&decoded)
}

fn replace_ascii_case_insensitive(input: &str, needle: &str, replacement: &str) -> String {
    // `to_ascii_lowercase` preserves byte offsets exactly, so indices
    // found in `lower` are valid boundaries in `input`.
    let lower = input.to_ascii_lowercase();
    let needle_l = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = {
        // SAFETY-UTF8: `cursor` only ever lands just past an ASCII
        // needle match in `lower` (same offsets as `input`).
        #[allow(clippy::string_slice)]
        lower[cursor..]
            .find(&needle_l)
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
    // SAFETY-UTF8: `end_rel` is the byte index of `</title` in the
    // suffix, so `after_open + end_rel` is a boundary in `html` too.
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
fn remove_block(input: &str, open: &str, close: &str) -> String {
    // `to_ascii_lowercase` preserves byte offsets, so indices found in
    // `lower` are valid slice points in `input` (matches found are at
    // ASCII tag boundaries).
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = {
        // SAFETY-UTF8: `search` only ever lands just past an ASCII
        // close tag in `lower` (offset-identical to `input`).
        #[allow(clippy::string_slice)]
        lower[search..]
            .find(open)
    } {
        let start = search + rel;
        // SAFETY-UTF8: `cursor`/`start`` are boundaries per above.
        #[allow(clippy::string_slice)]
        out.push_str(&input[cursor..start]);
        let close_rel = {
            // SAFETY-UTF8: `start` is a boundary in `lower`
            // (offset-identical to `input`).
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
fn strip_tags(input: &str, block_newlines: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(rel) = rest.find('<') {
        // SAFETY-UTF8: `rel` is the byte index of `<` in `rest` per
        // `find` on the same string.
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
            // SAFETY-UTF8: `end_rel` is the byte index of `>` in
            // `after_tag_open` per `find` on the same string.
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

/// Whether a tag's inner text (between `<` and `>`, e.g. `/div` or
/// `p class="x"`) names a block-level element.
fn is_block_tag(inner: &str) -> bool {
    let name = inner
        .trim_start()
        .trim_start_matches('/')
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    BLOCK_TAGS.contains(&name.as_str())
}

/// Decode the common named entities and numeric character references
/// (`&#65;`, `&#x42;`). Unknown or malformed references stay literal.
fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(rel) = rest.find('&') {
        // SAFETY-UTF8: `rel` is the byte index of `&` in `rest` per
        // `find` on the same string.
        #[allow(clippy::string_slice)]
        out.push_str(&rest[..rel]);
        // SAFETY-UTF8: `rel + 1` crosses the ASCII `&`.
        #[allow(clippy::string_slice)]
        let after_amp = &rest[rel + 1..];
        let Some(semi_rel) = after_amp.find(';') else {
            // SAFETY-UTF8: `rel` is a boundary (see above).
            #[allow(clippy::string_slice)]
            out.push_str(&rest[rel..]);
            return out;
        };
        // SAFETY-UTF8: `semi_rel` is the byte index of `;` in
        // `after_amp` per `find` on the same string.
        #[allow(clippy::string_slice)]
        let entity = &after_amp[..semi_rel];
        if entity.len() > 10 || entity.contains(|c: char| c.is_whitespace() || c == '&') {
            out.push('&');
            rest = after_amp;
            continue;
        }
        match decode_entity(entity) {
            Some(decoded) => out.push_str(&decoded),
            None => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        // SAFETY-UTF8: `semi_rel + 1` crosses the ASCII `;`.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &after_amp[semi_rel + 1..]
            }
        };
    }
    out.push_str(rest);
    out
}

/// Decode one entity body (between `&` and `;`, without them).
fn decode_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_owned()),
        "lt" => Some("<".to_owned()),
        "gt" => Some(">".to_owned()),
        "quot" => Some("\"".to_owned()),
        "apos" => Some("'".to_owned()),
        "nbsp" => Some(" ".to_owned()),
        _ => {
            let numeric = entity.strip_prefix('#')?;
            let codepoint = if let Some(hex) = numeric
                .strip_prefix('x')
                .or_else(|| numeric.strip_prefix('X'))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                numeric.parse::<u32>().ok()?
            };
            let ch = char::from_u32(codepoint)?;
            // Control characters other than tab/newline/CR would just
            // pollute the text; substitute a space for them.
            if ch.is_control() && !matches!(ch, '\t' | '\n' | '\r') {
                Some(" ".to_owned())
            } else {
                Some(ch.to_string())
            }
        }
    }
}

/// Trim each line, drop empty lines, collapse inner whitespace runs.
fn collapse_lines(text: &str) -> String {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
