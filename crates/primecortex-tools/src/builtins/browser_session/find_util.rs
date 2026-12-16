//! Pure helpers for `browser.find`: budgets, origin tests,
//! snippet extraction and the per-page extract used by the BFS
//! in `find`. Kept separate so both files stay in size budget.
use super::*;

use std::collections::HashMap;

/// Hard cap on pages visited per `browser.find` call.
pub(crate) const FIND_MAX_PAGES: usize = 25;
/// Hard cap on link depth per `browser.find` call.
pub(crate) const FIND_MAX_DEPTH: usize = 3;
/// Matches returned before the search stops early.
pub(crate) const FIND_MAX_MATCHES: usize = 5;
/// Page text taken for matching (chars).
pub(crate) const FIND_MAX_TEXT_CHARS: usize = 20_000;
/// Max links taken from one page (chars in JS first, Rust after).
pub(crate) const FIND_MAX_LINKS_PER_PAGE: usize = 100;
/// Snippet context chars around a match.
pub(crate) const FIND_SNIPPET_CONTEXT: usize = 120;
/// Settle time after each BFS navigation before consent+extract.
pub(crate) const FIND_SETTLE_MS: u64 = 250;

/// Clamp `max_pages` (absent/0 = cap, else 1..=25).
#[must_use]
pub(crate) fn clamp_max_pages(requested: Option<usize>) -> usize {
    match requested {
        None | Some(0) => FIND_MAX_PAGES,
        Some(n) => n.clamp(1, FIND_MAX_PAGES),
    }
}

/// Clamp `max_depth` (absent = cap, else 0..=3; 0 = start page only).
#[must_use]
pub(crate) fn clamp_max_depth(requested: Option<usize>) -> usize {
    requested.unwrap_or(FIND_MAX_DEPTH).min(FIND_MAX_DEPTH)
}

/// Origin key `scheme://host:effective-port` for same-origin tests.
#[must_use]
pub(crate) fn origin_key(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let port = url.port_or_known_default().unwrap_or(0);
    format!("{}://{}:{port}", url.scheme().to_ascii_lowercase(), host)
}

/// Whether `url` shares scheme+host+port with `origin`.
#[must_use]
pub(crate) fn same_origin(url: &reqwest::Url, origin: &str) -> bool {
    origin_key(url) == origin
}

/// Drop the fragment (fragments never change the fetched page).
#[must_use]
pub(crate) fn strip_fragment(url: &str) -> String {
    url.split('#').next().unwrap_or(url).to_owned()
}

/// Snippet of `text` around the first case-insensitive match of
/// `query` (±[`FIND_SNIPPET_CONTEXT`] chars, whitespace collapsed,
/// redacted). `None` when the query does not occur in `text`.
#[must_use]
pub(crate) fn make_snippet(text: &str, query: &str) -> Option<String> {
    let collapsed: String = strip_control_chars(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let hay = collapsed.to_ascii_lowercase();
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let pos = hay.find(&needle)?;
    // SAFETY-UTF8: `pos` is a boundary in `hay`, a byte-length-preserving
    // ASCII-lowercase copy of `collapsed`.
    #[allow(clippy::string_slice)]
    let start = collapsed[..pos]
        .chars()
        .count()
        .saturating_sub(FIND_SNIPPET_CONTEXT);
    let start_byte = collapsed.char_indices().nth(start).map_or(0, |(i, _)| i);
    let end_byte = primecortex_types::text::floor_char_boundary(
        &collapsed,
        (pos + needle.len() + FIND_SNIPPET_CONTEXT).min(collapsed.len()),
    );
    // SAFETY-UTF8: `start_byte` from `char_indices`;
    // `end_byte` floored to a boundary above.
    #[allow(clippy::string_slice)]
    let snippet_slice = &collapsed[start_byte..end_byte];
    let mut snippet = snippet_slice.trim().to_owned();
    if start_byte > 0 {
        snippet = format!("…{snippet}");
    }
    if end_byte < collapsed.len() {
        snippet = format!("{snippet}…");
    }
    Some(snippet)
}

const FIND_PAGE_JS_TEMPLATE: &str = r#"(() => {
  const pcx_find_page = true;
  __STRUCTURED_FN__
  const clean = (s, n) => ((s || '') + '').replace(/\s+/g, ' ').trim().slice(0, n);
  const links = [];
  const seen = new Set();
  for (const a of Array.from(document.querySelectorAll('a[href]')).slice(0, 200)) {
    const href = a.href || '';
    if (!href || href.startsWith('javascript:') || href.startsWith('mailto:') || href.startsWith('tel:')) continue;
    if (seen.has(href)) continue;
    seen.add(href);
    links.push(href.slice(0, 1000));
    if (links.length >= 100) break;
  }
  const bodyText = document.body ? pcx_structured_text(document.body, '') : '';
  return JSON.stringify({ title: document.title || '', url: location.href, text: bodyText.slice(0, 20000), links });
})()"#;

/// The `browser.find` page extraction expression with the
/// structured walker inlined (page text keeps its markdown-ish
/// structure, so match snippets carry heading/list markers).
#[must_use]
pub(crate) fn find_page_js() -> String {
    FIND_PAGE_JS_TEMPLATE.replace("__STRUCTURED_FN__", STRUCTURED_TEXT_FN_JS)
}

pub(crate) struct RawPage {
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) links: Vec<String>,
}

fn parse_raw_page(raw: &str) -> Option<RawPage> {
    let parsed: serde_json::Value = serde_json::from_str(raw).ok()?;
    let text: String = parsed
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .chars()
        .take(FIND_MAX_TEXT_CHARS)
        .collect();
    let mut links = Vec::new();
    if let Some(arr) = parsed.get("links").and_then(|v| v.as_array()) {
        for link in arr.iter().take(FIND_MAX_LINKS_PER_PAGE) {
            if let Some(href) = link.as_str() {
                let href = strip_fragment(href.trim());
                if !href.is_empty() {
                    links.push(href);
                }
            }
        }
    }
    Some(RawPage {
        title: strip_control_chars(
            parsed
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        )
        .chars()
        .take(300)
        .collect(),
        text,
        links,
    })
}

/// Navigate (GET only, caller already applied the URL guard),
/// settle briefly, run the consent policy (never auto-accept),
/// then extract the page for matching.
pub(crate) async fn visit_page(
    sess: &mut BrowserSession,
    url: &str,
    skip_navigate: bool,
) -> Option<(RawPage, Option<ConsentReport>)> {
    if !skip_navigate
        && sess
            .cdp("Page.navigate", serde_json::json!({ "url": url }))
            .await
            .is_err()
    {
        return None;
    }
    tokio::time::sleep(Duration::from_millis(FIND_SETTLE_MS)).await;
    let consent = handle_consent_banner(sess).await;
    let raw = eval_string(sess, &find_page_js()).await?;
    parse_raw_page(&raw).map(|page| (page, consent))
}

pub(crate) fn path_to(parents: &HashMap<String, Option<String>>, url: &str) -> Vec<String> {
    let mut path = Vec::new();
    let mut cur = Some(url.to_owned());
    while let Some(u) = cur {
        path.push(u.clone());
        cur = parents.get(&u).cloned().flatten();
    }
    path.reverse();
    path
}
