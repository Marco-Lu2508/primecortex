//! Wait-for-change: poll the page's visible text (main document
//! plus same-origin frames, minus any `ignore_selector` subtree)
//! until it differs from the baseline captured at call start and
//! then stays unchanged for the stability window. Returns the
//! bounded text delta so the late content arrives in the same
//! tool call. Pure delta computation is unit-tested without a
//! browser; the poll loop is exercised by fake-CDP scenarios.
use super::wait::{WAIT_POLL_MS, WaitCondition};
use super::*;

use std::time::Instant;

/// Default stability window for `change` waits (ms).
pub(crate) const CHANGE_DEFAULT_STABLE_MS: u64 = 300;
/// Hard cap on the stability window (ms).
pub(crate) const CHANGE_MAX_STABLE_MS: u64 = 5_000;
/// Max chars of visible text held for change detection (the JS
/// caps transfer; Rust re-caps after redaction).
pub(crate) const CHANGE_MAX_TEXT_CHARS: usize = 50_000;
/// Max chars in a returned text delta.
pub(crate) const CHANGE_MAX_DELTA_CHARS: usize = 4_000;

/// Hint for a `change` wait that timed out (W5 T36): the page text
/// never changed during the wait, so the current text in `digest`
/// is the useful signal — the content may already have been there
/// before the wait started (e.g. already in the `browser.open`
/// digest), and re-polling will not change that.
pub(crate) const WAIT_NO_CHANGE_HINT: &str = "The page text did not change during the wait; \
    the current text is included in `digest` — the content may already have been present \
    before the wait.";

/// Bounded current page digest for a wait result (same caps as the
/// `browser.open` digest), falling back to an empty capped digest
/// so every wait result carries the field.
pub(crate) async fn current_wait_digest(sess: &mut BrowserSession) -> serde_json::Value {
    build_page_digest(sess)
        .await
        .unwrap_or_else(|| cap_digest(serde_json::json!({})))
}

/// Keys recognised by `browser.wait` and by a `wait_for` action in
/// `browser.run` (`type`/`session` ride along on the action/tool
/// envelopes; `ms` is the legacy timeout alias).
pub(crate) const WAIT_ALLOWED_KEYS: &[&str] = &[
    "session",
    "text",
    "selector",
    "url_contains",
    "url_changed",
    "network_idle",
    "change",
    "stable_ms",
    "ignore_selector",
    "timeout_ms",
    "ms",
    "type",
];

/// Clamp a requested stability window (default 300 ms, max 5000).
/// An explicit `0` means "any first difference wins" and is kept.
#[must_use]
pub(crate) fn clamp_stable_ms(requested: Option<u64>) -> u64 {
    match requested {
        None => CHANGE_DEFAULT_STABLE_MS,
        Some(ms) => ms.min(CHANGE_MAX_STABLE_MS),
    }
}

const VISIBLE_TEXT_JS_TEMPLATE: &str = r#"(() => {
  const pcx_wait_text = true;
  const ignore = __IGNORE__;
  const collect = (doc) => {
    let out = '';
    const walk = (n) => {
      if (!n) return;
      if (n.nodeType === 1) {
        const tag = n.tagName || '';
        if (tag === 'SCRIPT' || tag === 'STYLE' || tag === 'NOSCRIPT') return;
        if (ignore) { try { if (n.matches && n.matches(ignore)) return; } catch (_) {} }
        try {
          const cs = getComputedStyle(n);
          if (cs && (cs.display === 'none' || cs.visibility === 'hidden')) return;
        } catch (_) {}
      }
      if (n.nodeType === 3) { out += n.nodeValue; return; }
      if (n.childNodes) for (const c of n.childNodes) walk(c);
      if (n.nodeType === 1) out += '\n';
    };
    walk(doc && doc.body ? doc.body : doc);
    return out;
  };
  let text = collect(document);
  for (const fr of Array.from(document.querySelectorAll('iframe')).slice(0, 6)) {
    try { if (fr.contentDocument) text += '\n' + collect(fr.contentDocument); } catch (_) {}
  }
  return text.replace(/[ \t]+/g, ' ').replace(/\n{3,}/g, '\n\n').trim().slice(0, 50000);
})()"#;

/// Fetch the visible text used for change detection (redacted,
/// capped at [`CHANGE_MAX_TEXT_CHARS`]).
pub(crate) async fn fetch_visible_text(
    sess: &mut BrowserSession,
    ignore_selector: Option<&str>,
) -> String {
    let ignore_json = serde_json::to_string(&ignore_selector.unwrap_or_default())
        .unwrap_or_else(|_| "\"\"".into());
    let expr = VISIBLE_TEXT_JS_TEMPLATE.replace("__IGNORE__", &ignore_json);
    let raw = eval_string(sess, &expr).await.unwrap_or_default();
    strip_control_chars(&raw)
        .chars()
        .take(CHANGE_MAX_TEXT_CHARS)
        .collect()
}

/// Line-based delta between `baseline` and `current`: the lines of
/// `current` between the first and last differing line (common
/// prefix/suffix lines trimmed), bounded and redacted. Pure.
#[must_use]
pub(crate) fn text_delta(baseline: &str, current: &str) -> String {
    if baseline == current {
        return String::new();
    }
    let before: Vec<&str> = baseline.lines().collect();
    let after: Vec<&str> = current.lines().collect();
    let mut first = 0usize;
    while first < before.len() && first < after.len() && before[first] == after[first] {
        first += 1;
    }
    let mut before_end = before.len();
    let mut after_end = after.len();
    while before_end > first && after_end > first && before[before_end - 1] == after[after_end - 1]
    {
        before_end -= 1;
        after_end -= 1;
    }
    let slice = if after_end > first {
        after[first..after_end].join("\n")
    } else {
        String::new()
    };
    strip_control_chars(&slice)
        .chars()
        .take(CHANGE_MAX_DELTA_CHARS)
        .collect()
}

/// Outcome of a wait-for-change poll. `delta` is the bounded new
/// text (empty when nothing changed); on timeout it still carries
/// whatever differed, honestly labelled by `satisfied == false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangeOutcome {
    pub(crate) satisfied: bool,
    pub(crate) changed: bool,
    pub(crate) waited_ms: u64,
    pub(crate) timeout_ms: u64,
    pub(crate) delta: String,
}

/// Poll visible text until it differs from baseline and stays
/// stable for `stable_ms`, or `timeout_ms` expires. Other
/// conditions in `cond` (already rendered to `other_exprs` by the
/// caller) must also hold at the stable moment.
pub(crate) async fn wait_for_change(
    sess: &mut BrowserSession,
    cond: &WaitCondition,
    other_exprs: &[String],
    timeout_ms: u64,
) -> ChangeOutcome {
    let baseline = fetch_visible_text(sess, cond.ignore_selector.as_deref()).await;
    let started = Instant::now();
    let mut candidate: Option<String> = None;
    let mut candidate_since = started;
    loop {
        let current = fetch_visible_text(sess, cond.ignore_selector.as_deref()).await;
        let now = Instant::now();
        let waited = now.duration_since(started).as_millis() as u64;
        if current != baseline {
            match &candidate {
                Some(c) if *c == current => {
                    if now.duration_since(candidate_since).as_millis() as u64 >= cond.stable_ms
                        && other_exprs_hold(sess, other_exprs).await
                    {
                        return ChangeOutcome {
                            satisfied: true,
                            changed: true,
                            waited_ms: waited,
                            timeout_ms,
                            delta: text_delta(&baseline, &current),
                        };
                    }
                }
                _ => {
                    candidate = Some(current.clone());
                    candidate_since = now;
                    if cond.stable_ms == 0 && other_exprs_hold(sess, other_exprs).await {
                        return ChangeOutcome {
                            satisfied: true,
                            changed: true,
                            waited_ms: waited,
                            timeout_ms,
                            delta: text_delta(&baseline, &current),
                        };
                    }
                }
            }
        } else {
            candidate = None;
        }
        if waited >= timeout_ms {
            let delta = text_delta(&baseline, &current);
            return ChangeOutcome {
                satisfied: false,
                changed: !delta.is_empty() || current != baseline,
                waited_ms: waited,
                timeout_ms,
                delta,
            };
        }
        let remaining = timeout_ms.saturating_sub(waited);
        tokio::time::sleep(Duration::from_millis(WAIT_POLL_MS.min(remaining.max(1)))).await;
    }
}

async fn other_exprs_hold(sess: &mut BrowserSession, exprs: &[String]) -> bool {
    for expr in exprs {
        if eval_string(sess, expr).await.as_deref() != Some("true") {
            return false;
        }
    }
    true
}
