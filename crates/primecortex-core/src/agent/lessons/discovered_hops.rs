//! Navigation-hop extraction for discovered browser chains
//! (T42): per-call destination/clicked hops from executed
//! action logs or requested specs, heading fallback from
//! structured text, and href/slug matching of collected link
//! texts against a hop destination. Browser page visits and
//! link follows are navigation inputs: a hop names its link
//! from the click itself, from an href collected on an earlier
//! page, or (text-only sources) by destination slug.

/// First `# heading` line of any `text` field in `content`,
/// markers stripped; empty when none. Head fallback for pages
/// whose title fields are absent.
pub(super) fn heading_of(content: &serde_json::Value) -> String {
    fn search(value: &serde_json::Value, depth: usize) -> String {
        if depth > 6 {
            return String::new();
        }
        match value {
            serde_json::Value::Object(map) => {
                for (key, item_value) in map {
                    if key == "text"
                        && let Some(s) = item_value.as_str()
                    {
                        for line in s.lines() {
                            let trimmed = line.trim();
                            if trimmed.starts_with('#') {
                                let heading = trimmed.trim_start_matches('#').trim();
                                if !heading.is_empty() {
                                    return heading.chars().take(200).collect();
                                }
                            }
                        }
                    }
                    let found = search(item_value, depth + 1);
                    if !found.is_empty() {
                        return found;
                    }
                }
                String::new()
            }
            serde_json::Value::Array(items) => items
                .iter()
                .map(|v| search(v, depth + 1))
                .find(|s| !s.is_empty())
                .unwrap_or_default(),
            _ => String::new(),
        }
    }
    search(content, 0)
}

/// Path portion of a URL (or a relative reference), without
/// query/fragment. Non-URL inputs pass through trimmed.
fn path_of(url: &str) -> &str {
    let after_host = url.split("://").nth(1).map_or(url, |rest| {
        rest.split_once('/').map_or("", |(_, path)| path)
    });
    let end = after_host.find(['?', '#']).unwrap_or(after_host.len());
    // SAFETY-UTF8: `end` is a boundary in `after_host` per `find`
    // (or its length).
    #[allow(clippy::string_slice)]
    &after_host[..end]
}

/// Whether a collected link href points at `dest`: exact match,
/// or path equality (relative hrefs against absolute dests).
pub(super) fn href_matches(href: &str, dest: &str) -> bool {
    if href.is_empty() {
        return false;
    }
    if href == dest {
        return true;
    }
    let href_path = path_of(href)
        .trim_start_matches("./")
        .trim_start_matches('/');
    let dest_path = path_of(dest).trim_start_matches('/');
    !href_path.is_empty()
        && (href_path == dest_path || dest_path.ends_with(&format!("/{href_path}")))
}

fn slug_matches(text: &str, dest_path_norm: &str) -> bool {
    let full: String = text
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    if (4..=40).contains(&full.len()) && dest_path_norm.contains(&full) {
        return true;
    }
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| word.len() >= 4)
        .any(|word| dest_path_norm.contains(&word.to_ascii_lowercase()))
}

/// Link text of `links` (from the immediately preceding page)
/// whose slug matches the destination path — the fallback for
/// text-only candidates (snapshot structured text, AX link
/// refs) that carry no href to match exactly.
pub(super) fn slug_link_text(links: &[(String, String)], dest: &str) -> Option<String> {
    let dest_norm: String = path_of(dest)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase();
    links
        .iter()
        .map(|(text, _)| text)
        .find(|text| slug_matches(text, &dest_norm))
        .cloned()
}

fn find_url_str(value: &serde_json::Value, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match value {
        serde_json::Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            (lower.starts_with("http://") || lower.starts_with("https://")).then(|| s.clone())
        }
        serde_json::Value::Array(items) => items.iter().find_map(|v| find_url_str(v, depth + 1)),
        serde_json::Value::Object(map) => map.values().find_map(|v| find_url_str(v, depth + 1)),
        _ => None,
    }
}

/// Destination URL of one browser call (arguments first, then
/// the result's top-level URL fields).
pub(super) fn url_of(arguments: &serde_json::Value, content: &serde_json::Value) -> Option<String> {
    for key in ["url", "input", "href", "target"] {
        if let Some(url) = arguments
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| s.contains("://"))
        {
            return Some(url.to_owned());
        }
    }
    find_url_str(arguments, 0)
        .or_else(|| {
            content
                .get("url")
                .or_else(|| content.get("final_url"))
                .and_then(|v| v.as_str())
                .filter(|s| s.contains("://"))
                .map(str::to_owned)
        })
        .or_else(|| find_url_str(content, 0))
}

/// Click/follow link text named by a call (browser.run action
/// lists) or by its result (`follow_link`/`click` label).
pub(super) fn click_text_of(
    arguments: &serde_json::Value,
    content: &serde_json::Value,
) -> Option<String> {
    fn scan(value: &serde_json::Value, depth: usize) -> Option<String> {
        if depth > 5 {
            return None;
        }
        match value {
            serde_json::Value::Object(map) => {
                let is_link_action = map
                    .get("type")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| t == "follow_link" || t == "click");
                if is_link_action {
                    for key in ["text", "label", "name", "target"] {
                        if let Some(s) = map.get(key).and_then(|v| v.as_str())
                            && !s.trim().is_empty()
                        {
                            return Some(s.trim().to_owned());
                        }
                    }
                }
                map.values().find_map(|v| scan(v, depth + 1))
            }
            serde_json::Value::Array(items) => items.iter().find_map(|v| scan(v, depth + 1)),
            _ => None,
        }
    }
    scan(arguments, 0).or_else(|| scan(content, 0))
}

fn action_hops(actions: &[serde_json::Value]) -> Vec<(Option<String>, Option<String>)> {
    let mut hops = Vec::new();
    for act in actions {
        let ty = act.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let url = act
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let click = ["label", "text", "name", "target"].iter().find_map(|k| {
            act.get(*k)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_owned())
        });
        match ty {
            "open" => hops.push((url, None)),
            "follow_link" | "click" => hops.push((url, click)),
            _ => {}
        }
    }
    hops
}

/// Navigation hops of one browser call, in execution order:
/// `(destination URL, clicked link text)`. A `browser.run`
/// batch may hop several pages in one call — its executed
/// `actions` log is authoritative, falling back to the
/// requested action specs, then to the single-call shape.
pub(super) fn hops_of(
    arguments: &serde_json::Value,
    content: &serde_json::Value,
) -> Vec<(Option<String>, Option<String>)> {
    if let Some(actions) = content.get("actions").and_then(|v| v.as_array()) {
        let hops = action_hops(actions);
        if !hops.is_empty() {
            return hops;
        }
    }
    if let Some(actions) = arguments.get("actions").and_then(|v| v.as_array()) {
        let hops = action_hops(actions);
        if !hops.is_empty() {
            return hops;
        }
    }
    vec![(
        url_of(arguments, content),
        click_text_of(arguments, content),
    )]
}
