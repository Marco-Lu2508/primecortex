//! Link extraction for discovered navigation paths (T35 item
//! 1, T42): `links` arrays at any nesting depth (real payloads
//! nest the digest under `digest.links` for `browser.open` and
//! under `extraction.digest.links` for `browser.run`), HTML
//! anchors in string payloads, markdown links and structured
//! digest text lines (T38: `#` headings, `- ` list items,
//! `> ` quotes, `[button: ..]` markers, table cells) with the
//! markers stripped, plus the per-instance-collapsed path
//! pattern a browser chain lesson quotes.

use super::discovered_detect::content_text;

/// Cap on links collected from one tool result.
const MAX_LINKS: usize = 64;

fn push_link(out: &mut Vec<(String, String)>, text: &str, href: &str) {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().take(80).collect();
    if text.is_empty() {
        return;
    }
    if href.is_empty() {
        // A text-only candidate is redundant when an href-bearing
        // entry with the same text already exists.
        if out
            .iter()
            .any(|(t, h)| t == &text && (h == href || !h.is_empty()))
        {
            return;
        }
    } else {
        // The href-bearing entry supersedes text-only duplicates.
        out.retain(|(t, h)| !(h.is_empty() && t.eq_ignore_ascii_case(&text)));
        if out.iter().any(|(t, h)| t == &text && h == href) {
            return;
        }
    }
    if out.len() < MAX_LINKS {
        out.push((text, href.to_owned()));
    }
}

/// `[label](href)` markdown links in one text line.
fn markdown_links(line: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        // SAFETY-UTF8: `open + 1` crosses the ASCII `[` found by `find`.
        #[allow(clippy::string_slice)]
        let after = &rest[open + 1..];
        let Some(close) = after.find("](") else { break };
        // SAFETY-UTF8: `close` is the byte index of `](` in `after` per
        // `find` on the same string.
        #[allow(clippy::string_slice)]
        let label = &after[..close];
        // SAFETY-UTF8: `close + 2` crosses the ASCII `](`.
        #[allow(clippy::string_slice)]
        let href_part = &after[close + 2..];
        let Some(end) = href_part.find(')') else {
            break;
        };
        // SAFETY-UTF8: `end` is the byte index of `)` in `href_part`.
        #[allow(clippy::string_slice)]
        let href = href_part[..end].trim();
        if !label.trim().is_empty() && !href.is_empty() {
            out.push((label.trim().to_owned(), href.to_owned()));
        }
        // SAFETY-UTF8: `end + 1` crosses the ASCII `)`.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &href_part[end + 1..]
            }
        };
    }
    out
}

/// Structured digest text lines (T38 `pcx_structured_text`):
/// markdown links keep their href; `[button: X]` yields `X`;
/// heading/list/quote lines yield their stripped text; table
/// cells yield per-cell candidates. Plain paragraph lines are
/// not link candidates and are skipped.
fn parse_structured_text(text: &str, out: &mut Vec<(String, String)>) {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || out.len() >= MAX_LINKS {
            continue;
        }
        let md = markdown_links(line);
        if !md.is_empty() {
            for (label, href) in md {
                push_link(out, &label, &href);
            }
            continue;
        }
        if line.starts_with('|') {
            for cell in line.split('|') {
                push_link(out, cell.trim(), "");
            }
            continue;
        }
        if let Some(inner) = line
            .strip_prefix("[button:")
            .and_then(|s| s.strip_suffix(']'))
        {
            push_link(out, inner.trim(), "");
            continue;
        }
        let candidate = line
            .strip_prefix("- ")
            .or_else(|| line.strip_prefix("* "))
            .or_else(|| line.strip_prefix("> "))
            .map(str::trim)
            .or_else(|| {
                line.starts_with('#')
                    .then(|| line.trim_start_matches('#').trim())
            });
        if let Some(candidate) = candidate {
            push_link(out, candidate, "");
        }
    }
}

fn walk_links(value: &serde_json::Value, out: &mut Vec<(String, String)>, depth: usize) {
    if depth > 6 {
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            for (key, item_value) in map {
                match key.as_str() {
                    // Plain arms + inner `if let`: `if let` match guards need a newer
                    // compiler than the MSRV (1.89).
                    "links" => {
                        for item in item_value.as_array().into_iter().flatten() {
                            let text = ["text", "label", "name"]
                                .iter()
                                .find_map(|k| item.get(*k).and_then(|v| v.as_str()))
                                .unwrap_or("");
                            let href = ["href", "url"]
                                .iter()
                                .find_map(|k| item.get(*k).and_then(|v| v.as_str()))
                                .unwrap_or("");
                            push_link(out, text, href);
                        }
                    }
                    "refs" => {
                        for item in item_value.as_array().into_iter().flatten() {
                            if item.get("role").and_then(|v| v.as_str()) == Some("link") {
                                let text = ["name", "text", "label"]
                                    .iter()
                                    .find_map(|k| item.get(*k).and_then(|v| v.as_str()))
                                    .unwrap_or("");
                                push_link(out, text, "");
                            }
                        }
                    }
                    "text" => {
                        if let Some(s) = item_value.as_str() {
                            parse_structured_text(s, out);
                        }
                    }
                    _ => {}
                }
                walk_links(item_value, out, depth + 1);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                walk_links(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Links a result exposes: `links`/`refs` arrays at any depth,
/// structured-text candidates from any `text` field, and HTML
/// anchors in string payloads.
pub(super) fn links_of(content: &serde_json::Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    walk_links(content, &mut out, 0);
    let raw = content_text(content);
    let lower = raw.to_ascii_lowercase();
    let mut rest = 0usize;
    while let Some(rel) = {
        // SAFETY-UTF8: `rest` only ever lands just past an ASCII `>`
        // in `lower` (offset-identical to `raw`).
        #[allow(clippy::string_slice)]
        lower[rest..]
            .find("<a ")
    } {
        let start = rest + rel;
        // SAFETY-UTF8: `start` is a boundary in `raw` (matches found on
        // the offset-identical ASCII-lowercase copy).
        #[allow(clippy::string_slice)]
        let from_start = &raw[start..];
        let Some(gt) = from_start.find('>') else {
            break;
        };
        // SAFETY-UTF8: `start + gt` lands on the ASCII `>` in `raw`.
        #[allow(clippy::string_slice)]
        let tag = &raw[start..start + gt];
        let href = tag
            .split("href=")
            .nth(1)
            .map(|v| {
                v.trim_start_matches(['"', '\''])
                    .split(['"', '\'', ' '])
                    .next()
                    .unwrap_or("")
                    .to_owned()
            })
            .unwrap_or_default();
        // SAFETY-UTF8: `start + gt + 1` crosses the ASCII `>`.
        #[allow(clippy::string_slice)]
        let after = &raw[start + gt + 1..];
        let text_end = after.find('<').unwrap_or(after.len());
        // SAFETY-UTF8: `text_end` is a boundary in `after` per `find`.
        #[allow(clippy::string_slice)]
        let link_text = &after[..text_end];
        push_link(&mut out, link_text, &href);
        rest = start + gt + 1;
        if rest >= raw.len() {
            break;
        }
    }
    out
}

/// Path pattern with per-instance segments collapsed, including
/// numeric file stems (`2024.html` -> `{n}.html`) that the
/// shared `url_path_pattern` keeps verbatim.
pub(super) fn local_path_pattern(url: &str) -> String {
    primecortex_memory::url_path_pattern(url)
        .split('/')
        .map(|seg| match seg.split_once('.') {
            Some((stem, ext))
                if !stem.is_empty()
                    && stem.bytes().all(|b| b.is_ascii_digit())
                    && !ext.is_empty() =>
            {
                format!("{{n}}.{ext}")
            }
            _ => seg.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Link text as quoted in a chain lesson: purely numeric texts
/// are per-instance values, rendered `<n>`.
pub(super) fn render_link_text(text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        "<n>".to_owned()
    } else {
        trimmed.to_owned()
    }
}
