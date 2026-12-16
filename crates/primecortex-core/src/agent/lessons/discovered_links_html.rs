//! HTML-anchor link extraction extracted from discovered_links (T50 size cap).

use super::discovered_detect::content_text;
use super::discovered_links::{push_link, walk_links};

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
        // SAFETY-UTF8: `rest` only ever lands just past an ASCII `>` in `lower` (offset-identical to `raw`).
        #[allow(clippy::string_slice)]
        lower[rest..].find("<a ")
    } {
        let start = rest + rel;
        // SAFETY-UTF8: `start` is a boundary in `raw` (matches found on the offset-identical ASCII-lowercase copy).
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
