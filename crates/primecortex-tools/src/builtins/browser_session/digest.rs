//! Bounded page digest for `browser.open` / `browser.run` extraction:
//! structured visible text (light markdown: headings, lists,
//! blockquotes, table rows, buttons — W5 T38), deduplicated links,
//! form fields and same-origin
//! iframe text in one capped payload, so the model can pick the next
//! link or field without a separate snapshot step.
//!
//! Budgets (default open result): text ≤ [`DIGEST_MAX_TEXT_CHARS`]
//! chars, ≤ [`DIGEST_MAX_LINKS`] links (text ≤ 80, href ≤ 300 chars),
//! ≤ [`DIGEST_MAX_FORMS`] forms with ≤ [`DIGEST_MAX_FIELDS_PER_FORM`]
//! fields each, ≤ [`DIGEST_MAX_FRAMES`] same-origin frames with
//! ≤ [`DIGEST_MAX_FRAME_TEXT_CHARS`] chars each. The caps are
//! enforced twice: in the page JS (cheap transfer) and again in Rust
//! after parsing (a hostile page cannot inflate the result). All
//! page-controlled strings pass [`strip_control_chars`] (redaction)
//! and the payload is marked `untrusted_page_content`.
use super::*;

/// Max visible-text chars in a digest (default open budget).
pub(crate) const DIGEST_MAX_TEXT_CHARS: usize = 2_000;
/// Max deduplicated links in a digest.
pub(crate) const DIGEST_MAX_LINKS: usize = 24;
/// Max link text chars per link.
pub(crate) const DIGEST_MAX_LINK_TEXT_CHARS: usize = 80;
/// Max href chars per link.
pub(crate) const DIGEST_MAX_LINK_HREF_CHARS: usize = 300;
/// Max forms in a digest.
pub(crate) const DIGEST_MAX_FORMS: usize = 6;
/// Max fields per form in a digest.
pub(crate) const DIGEST_MAX_FIELDS_PER_FORM: usize = 20;
/// Max same-origin frames in a digest.
pub(crate) const DIGEST_MAX_FRAMES: usize = 4;
/// Max text chars per same-origin frame.
pub(crate) const DIGEST_MAX_FRAME_TEXT_CHARS: usize = 600;

/// Page-side structured-text walker (W5 T38): renders a DOM
/// subtree as light markdown-ish lines — `#`…`######` for
/// h1–h6, `- ` for list items, `> ` for blockquotes,
/// `| a | b |` for table rows, `[button: Label]` for buttons
/// that are not links — instead of flat `innerText`, so a
/// heading is distinguishable from a still-loading paragraph.
/// `ignoreSel` (may be empty) excludes matching subtrees.
pub(crate) const STRUCTURED_TEXT_FN_JS: &str = r#"const pcx_structured_text = (root, ignoreSel, inlineFrames) => {
  const out = [];
  let buf = '';
  const cleanWs = (s) => ((s || '') + '').replace(/\s+/g, ' ').trim();
  const flush = () => { const t = cleanWs(buf); if (t) out.push(t); buf = ''; };
  const inlineText = (el) => cleanWs(el.innerText || el.textContent || '');
  const isHidden = (el) => {
    try {
      const cs = getComputedStyle(el);
      return cs.display === 'none' || cs.visibility === 'hidden';
    } catch (_) { return false; }
  };
  const isButtonLike = (node, tag) => {
    if (node.closest && node.closest('a[href]')) return false;
    if (tag === 'BUTTON') return true;
    if (tag === 'INPUT') {
      const t = ((node.type || '') + '').toLowerCase();
      if (t === 'button' || t === 'submit') return true;
    }
    const role = node.getAttribute ? ((node.getAttribute('role') || '') + '').toLowerCase() : '';
    return role === 'button';
  };
  const blockTags = new Set(['P', 'DIV', 'SECTION', 'ARTICLE', 'MAIN', 'HEADER', 'FOOTER',
    'UL', 'OL', 'DL', 'DT', 'DD', 'PRE', 'FIGURE', 'FIGCAPTION', 'ADDRESS', 'ASIDE',
    'NAV', 'FORM', 'FIELDSET', 'TR']);
  const walk = (node) => {
    if (!node) return;
    if (node.nodeType === 3) { buf += node.nodeValue || ''; return; }
    if (node.nodeType !== 1) {
      for (const c of Array.from(node.childNodes || [])) walk(c);
      return;
    }
    const tag = ((node.tagName || '') + '').toUpperCase();
    if (tag === 'SCRIPT' || tag === 'STYLE' || tag === 'NOSCRIPT') return;
    if (ignoreSel) {
      try { if (node.matches && node.matches(ignoreSel)) return; } catch (_) {}
    }
    if (isHidden(node)) return;
    if (tag === 'IFRAME' && inlineFrames) {
      try {
        const d = node.contentDocument;
        if (d && d.body) {
          flush();
          let fp = node.src || node.getAttribute('src') || '';
          try { fp = new URL(fp, location.href).pathname || fp; } catch (_) {}
          out.push('[frame ' + fp + ']');
          const ft = pcx_structured_text(d.body, '', false);
          if (ft) for (const line of ft.split('\n')) if (line) out.push(line);
          out.push('[/frame]');
        }
      } catch (_) {}
      return;
    }
    const heading = /^H([1-6])$/.exec(tag);
    if (heading) {
      flush();
      const t = inlineText(node);
      if (t) out.push('#'.repeat(Number(heading[1])) + ' ' + t);
      return;
    }
    if (tag === 'TABLE') {
      flush();
      for (const row of Array.from(node.rows || [])) {
        const cells = Array.from(row.cells || [])
          .map((c) => cleanWs(c.innerText || c.textContent || '').replace(/\|/g, '\\|'));
        if (cells.length && cells.some((c) => c)) out.push('| ' + cells.join(' | ') + ' |');
      }
      return;
    }
    if (tag === 'LI') {
      flush();
      const t = inlineText(node);
      if (t) out.push('- ' + t);
      return;
    }
    if (tag === 'BLOCKQUOTE') {
      flush();
      const t = inlineText(node);
      if (t) {
        for (const line of t.split('\n')) {
          const c = cleanWs(line);
          if (c) out.push('> ' + c);
        }
      }
      return;
    }
    if (isButtonLike(node, tag)) {
      flush();
      const label = cleanWs(
        (node.getAttribute ? node.getAttribute('aria-label') : '') ||
        node.innerText || node.textContent || node.value || '');
      if (label) out.push('[button: ' + label + ']');
      return;
    }
    if (tag === 'BR') { buf += ' '; return; }
    if (blockTags.has(tag)) {
      flush();
      for (const c of Array.from(node.childNodes || [])) walk(c);
      flush();
      return;
    }
    for (const c of Array.from(node.childNodes || [])) walk(c);
  };
  walk(root);
  flush();
  return out.join('\n');
};"#;

const DIGEST_JS_TEMPLATE: &str = r#"(() => {
  const pcx_digest = true;
  __STRUCTURED_FN__
  const cpSlice = (s, n) => Array.from(s || '').slice(0, n).join('');
  const clean = (s, n) => ((s || '') + '').replace(/\s+/g, ' ').trim().slice(0, n);
  const links = [];
  const seenLinks = new Set();
  for (const a of Array.from(document.querySelectorAll('a[href]')).slice(0, 200)) {
    const href = a.href || '';
    if (!href || href.startsWith('javascript:') || href.startsWith('mailto:') || href.startsWith('tel:')) continue;
    const text = clean(a.innerText || a.textContent || a.getAttribute('aria-label'), 80);
    const key = href + '\n' + text.toLowerCase();
    if (seenLinks.has(key)) continue;
    seenLinks.add(key);
    links.push({ text, href: href.slice(0, 300) });
    if (links.length >= 24) break;
  }
  const forms = [];
  for (const f of Array.from(document.querySelectorAll('form')).slice(0, 6)) {
    const fields = [];
    const els = Array.from(f.querySelectorAll('input, textarea, select')).slice(0, 20);
    for (const el of els) {
      const lab = el.getAttribute('aria-label') || el.placeholder
        || (el.labels && el.labels[0] ? el.labels[0].innerText : '') || el.name || el.id || '';
      fields.push({
        name: clean(el.name || el.id, 60),
        label: clean(lab, 60),
        type: clean(el.type || el.tagName.toLowerCase(), 20),
      });
    }
    forms.push({ action: clean(f.action, 300), method: clean(f.method || 'get', 10), fields });
  }
  const frames = [];
  for (const fr of Array.from(document.querySelectorAll('iframe')).slice(0, 6)) {
    let text = '';
    let sameOrigin = false;
    try {
      const d = fr.contentDocument;
      if (d) {
        sameOrigin = true;
        text = cpSlice(d.body ? pcx_structured_text(d.body, '') : '', 600);
      }
    } catch (_) {}
    frames.push({ src: clean(fr.src || fr.getAttribute('src'), 300), same_origin: sameOrigin, text });
    if (frames.length >= 4) break;
  }
  const bodyText = document.body ? pcx_structured_text(document.body, '', true) : '';
  return JSON.stringify({
    title: document.title || '',
    url: location.href,
    text: cpSlice(bodyText, 2000),
    links, forms, frames,
  });
})()"#;

/// The page digest extraction expression with the structured
/// walker inlined.
#[must_use]
pub(crate) fn digest_js() -> String {
    DIGEST_JS_TEMPLATE.replace("__STRUCTURED_FN__", STRUCTURED_TEXT_FN_JS)
}

/// One structured-text evaluation expression over the element
/// expression `root_expr` (empty string when it matches nothing).
#[must_use]
pub(crate) fn structured_text_eval(root_expr: &str) -> String {
    format!(
        "(() => {{ {STRUCTURED_TEXT_FN_JS} \
         const pcx_el = {root_expr}; \
         return pcx_el ? pcx_structured_text(pcx_el, '') : ''; }})()"
    )
}

fn take_chars(text: &str, max: usize) -> String {
    strip_control_chars(text).chars().take(max).collect()
}

/// Build the bounded digest for the session's current page.
/// `None` when the page produced no parseable digest (callers omit
/// the field instead of failing the open/extraction).
pub(crate) async fn build_page_digest(sess: &mut BrowserSession) -> Option<serde_json::Value> {
    let raw = eval_string(sess, &digest_js()).await?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    Some(cap_digest(parsed))
}

/// Re-apply every budget in Rust (defence in depth against a page
/// that returns oversized fields) and redact control characters.
/// Pure: unit-tested without a browser.
pub(crate) fn cap_digest(parsed: serde_json::Value) -> serde_json::Value {
    let str_field = |key: &str, max: usize| -> String {
        parsed
            .get(key)
            .and_then(|v| v.as_str())
            .map_or_else(String::new, |s| take_chars(s, max))
    };
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut links = Vec::new();
    if let Some(arr) = parsed.get("links").and_then(|v| v.as_array()) {
        for link in arr {
            if links.len() >= DIGEST_MAX_LINKS {
                break;
            }
            let text = link
                .get("text")
                .and_then(|v| v.as_str())
                .map_or_else(String::new, |s| take_chars(s, DIGEST_MAX_LINK_TEXT_CHARS));
            let href = link
                .get("href")
                .and_then(|v| v.as_str())
                .map_or_else(String::new, |s| take_chars(s, DIGEST_MAX_LINK_HREF_CHARS));
            if href.is_empty() || !seen.insert(format!("{href}\n{}", text.to_ascii_lowercase())) {
                continue;
            }
            links.push(serde_json::json!({ "text": text, "href": href }));
        }
    }
    let mut forms = Vec::new();
    if let Some(arr) = parsed.get("forms").and_then(|v| v.as_array()) {
        for form in arr.iter().take(DIGEST_MAX_FORMS) {
            let mut fields = Vec::new();
            if let Some(fels) = form.get("fields").and_then(|v| v.as_array()) {
                for el in fels.iter().take(DIGEST_MAX_FIELDS_PER_FORM) {
                    let get = |k: &str, max: usize| {
                        el.get(k)
                            .and_then(|v| v.as_str())
                            .map_or_else(String::new, |s| take_chars(s, max))
                    };
                    fields.push(serde_json::json!({
                        "name": get("name", 60),
                        "label": get("label", 60),
                        "type": get("type", 20),
                    }));
                }
            }
            forms.push(serde_json::json!({
                "action": take_chars(form.get("action").and_then(|v| v.as_str()).unwrap_or_default(), 300),
                "method": take_chars(form.get("method").and_then(|v| v.as_str()).unwrap_or("get"), 10),
                "fields": fields,
            }));
        }
    }
    let mut frames = Vec::new();
    if let Some(arr) = parsed.get("frames").and_then(|v| v.as_array()) {
        for frame in arr.iter().take(DIGEST_MAX_FRAMES) {
            frames.push(serde_json::json!({
                "src": take_chars(frame.get("src").and_then(|v| v.as_str()).unwrap_or_default(), 300),
                "same_origin": frame.get("same_origin").and_then(|v| v.as_bool()).unwrap_or(false),
                "text": take_chars(frame.get("text").and_then(|v| v.as_str()).unwrap_or_default(), DIGEST_MAX_FRAME_TEXT_CHARS),
            }));
        }
    }
    let text = text_with_inline_frames(&str_field("text", DIGEST_MAX_TEXT_CHARS), &frames);
    serde_json::json!({
        "title": str_field("title", 300),
        "url": str_field("url", 1_000),
        "text": text,
        "links": links,
        "forms": forms,
        "frames": frames,
        "untrusted_page_content": true,
    })
}
