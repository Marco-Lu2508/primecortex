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

use super::web_html_scan::{remove_block, replace_ascii_case_insensitive, strip_tags};

pub(crate) use super::web_html_scan::{extract_title, inline_text};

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


/// Whether a tag's inner text (between `<` and `>`, e.g. `/div` or
/// `p class="x"`) names a block-level element.
pub(crate) fn is_block_tag(inner: &str) -> bool {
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
pub(crate) fn decode_entities(input: &str) -> String {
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
pub(crate) fn collapse_lines(text: &str) -> String {
    text.lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}
