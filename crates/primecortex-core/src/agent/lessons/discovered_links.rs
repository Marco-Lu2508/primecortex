//! Link extraction for discovered navigation paths (T35 item
//! 1): digest `links` arrays and HTML anchors in string
//! payloads, plus the per-instance-collapsed path pattern a
//! browser chain lesson quotes.

use super::discovered_detect::content_text;

/// Links a result exposes: digest `links` arrays (`{text,
/// href}`) and HTML anchors in string payloads.
pub(super) fn links_of(content: &serde_json::Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push = |text: &str, href: &str, out: &mut Vec<(String, String)>| {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let text: String = text.chars().take(80).collect();
        if !text.is_empty() && !out.iter().any(|(t, h)| t == &text && h == href) {
            out.push((text, href.to_owned()));
        }
    };
    if let Some(items) = content.get("links").and_then(|v| v.as_array()) {
        for item in items {
            let text = ["text", "label", "name"]
                .iter()
                .find_map(|k| item.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("");
            let href = ["href", "url"]
                .iter()
                .find_map(|k| item.get(*k).and_then(|v| v.as_str()))
                .unwrap_or("");
            push(text, href, &mut out);
        }
    }
    let raw = content_text(content);
    let lower = raw.to_ascii_lowercase();
    let mut rest = 0usize;
    while let Some(rel) = lower[rest..].find("<a ") {
        let start = rest + rel;
        let Some(gt) = raw[start..].find('>') else {
            break;
        };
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
        let after = &raw[start + gt + 1..];
        let text_end = after.find('<').unwrap_or(after.len());
        push(&after[..text_end], &href, &mut out);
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
