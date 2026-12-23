//! Action executors for `browser.run` (first half): shared step
//! outcome types, the URL guard, target resolution, and the
//! open/click/fill actions. Every guard here is the exact function
//! the single tools use: [`guard_url_with_allowlist`] for
//! navigations, [`gate_click`] for irreversible labels, and
//! `handle_consent_banner` (env policy, never auto-accept) after a
//! navigation. Second half (submit/follow/extract/wait) lives in
//! `run_act2`.
use super::*;
use super::{ActionGate, gate_click};

/// Why a `browser.run` batch halted (later actions: `not_executed`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Halt {
    /// A URL guard refused the navigation (private origin / not
    /// allowlisted / unparseable). Carries the guard's own message.
    Blocked(String),
    /// The irreversible-action gate refused a click/submit label.
    NeedsConfirmation(String),
    /// A target was not found, a wait timed out, or CDP failed.
    Failed(String),
}

/// One executed action's outcome for the batch loop in `run`.
#[derive(Debug)]
pub(crate) struct StepOutcome {
    pub(crate) entry: serde_json::Value,
    pub(crate) halt: Option<Halt>,
    pub(crate) consent: Option<ConsentReport>,
    pub(crate) extraction: Option<serde_json::Value>,
}

impl StepOutcome {
    pub(crate) fn done(entry: serde_json::Value) -> Self {
        Self {
            entry,
            halt: None,
            consent: None,
            extraction: None,
        }
    }

    pub(crate) fn halted(entry: serde_json::Value, halt: Halt) -> Self {
        Self {
            entry,
            halt: Some(halt),
            consent: None,
            extraction: None,
        }
    }
}

/// The navigation guard every `browser.run` URL goes through: the
/// same `parse_http_url` + `guard_url_with_allowlist(..., false, ...)`
/// sequence `browser.open` and `browser.cua` apply, so a private
/// origin is blocked here exactly as through the single tools.
pub(crate) fn guard_navigation_url(
    url: &str,
    allowlist: &PrivateOriginAllowlist,
) -> std::result::Result<(), String> {
    let parsed = parse_http_url(url).map_err(|e| e.to_string())?;
    guard_url_with_allowlist(&parsed, false, allowlist).map_err(|e| e.to_string())
}

async fn settle_after_navigation(sess: &mut BrowserSession) -> Option<ConsentReport> {
    tokio::time::sleep(Duration::from_millis(450)).await;
    handle_consent_banner(sess).await
}

/// A resolved click/fill target: viewport centre and its visible
/// label (the irreversible-gate input).
#[derive(Debug, Clone)]
pub(crate) struct ResolvedTarget {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) label: String,
}

pub(crate) fn spec_string(act: &serde_json::Value, key: &str) -> String {
    act.get(key)
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned()
}

/// Build the resolution spec `{text, role, name, selector, target}`
/// strings from an action object (empty string = absent).
#[must_use]
pub(crate) fn target_spec(act: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "text": spec_string(act, "text"),
        "label": spec_string(act, "label"),
        "role": spec_string(act, "role"),
        "name": spec_string(act, "name"),
        "selector": spec_string(act, "selector"),
        "target": act.get("target").and_then(|v| v.as_str()).unwrap_or_default(),
    })
}

const RESOLVE_JS_TEMPLATE: &str = r#"(() => {
  const pcx_run_resolve = true;
  const spec = __SPEC__;
  const norm = (x) => ((x || '') + '').replace(/\s+/g, ' ').trim().toLowerCase();
  const vis = (n) => {
    const r = n.getBoundingClientRect();
    if (r.width < 4 || r.height < 4) return false;
    const cs = getComputedStyle(n);
    return cs.visibility !== 'hidden' && cs.display !== 'none' && parseFloat(cs.opacity || '1') > 0.05;
  };
  const nameOf = (n) => norm(n.getAttribute?.('aria-label') || n.innerText || n.textContent || n.value || n.placeholder || n.title);
  let el = null;
  const scan = (fn) => {
    const roots = [document];
    const seen = new Set();
    while (roots.length && !el) {
      const root = roots.shift();
      if (!root || seen.has(root)) continue;
      seen.add(root);
      for (const n of Array.from(root.querySelectorAll ? root.querySelectorAll('*') : [])) {
        if (n.shadowRoot) roots.push(n.shadowRoot);
        if (vis(n) && fn(n)) { el = n; break; }
      }
    }
  };
  if (spec.selector) { try { scan((n) => n.matches(spec.selector)); } catch (_) {} }
  if (!el && spec.role && spec.name) {
    const wantRole = spec.role.toLowerCase();
    const wantName = norm(spec.name);
    const tags = { button: 'BUTTON', link: 'A', textbox: 'INPUT', searchbox: 'INPUT', checkbox: 'INPUT', radio: 'INPUT', combobox: 'SELECT', option: 'OPTION' };
    const tag = tags[wantRole] || '';
    const roleOk = (n) => {
      const role = (n.getAttribute?.('role') || '').toLowerCase();
      if (role === wantRole) return true;
      if (!tag || (n.tagName || '').toUpperCase() !== tag) return false;
      if (wantRole === 'textbox' || wantRole === 'searchbox') {
        return n.tagName === 'TEXTAREA' || !n.type || ['text','search','email','password','tel','url'].includes(n.type);
      }
      return true;
    };
    scan((n) => roleOk(n) && nameOf(n) === wantName);
    if (!el) scan((n) => roleOk(n) && wantName.length >= 1 && nameOf(n).includes(wantName));
  }
  if (!el && (spec.text || spec.target)) {
    const q = spec.text || spec.target;
    if (!spec.selector && /[#.[\]>:=]/.test(q) && !q.includes(' ')) {
      try { scan((n) => n.matches(q)); } catch (_) {}
    }
    if (!el) {
      const want = norm(q.replace(/^text:/i, ''));
      let best = null;
      let bestScore = -1;
      const roots = [document];
      const seenRoots = new Set();
      while (roots.length) {
        const root = roots.shift();
        if (!root || seenRoots.has(root)) continue;
        seenRoots.add(root);
        for (const n of Array.from(root.querySelectorAll ? root.querySelectorAll('*') : [])) {
          if (n.shadowRoot) roots.push(n.shadowRoot);
          if (!vis(n)) continue;
          const txt = nameOf(n);
          if (!txt || txt.length > 260) continue;
          const exact = txt === want;
          if (!exact && !(want.length >= 3 && txt.includes(want))) continue;
          const tagName = (n.tagName || '').toUpperCase();
          const role = (n.getAttribute?.('role') || '').toLowerCase();
          const inter = ['BUTTON','A','LABEL','INPUT','SELECT','OPTION','SUMMARY'].includes(tagName)
            || ['button','link','option','radio','checkbox','menuitem','tab','switch'].includes(role)
            || getComputedStyle(n).cursor === 'pointer';
          const r = n.getBoundingClientRect();
          const area = Math.max(1, r.width * r.height);
          const score = (exact ? 1000 : 300) + (inter ? 200 : 0)
            - Math.min(180, Math.log10(area) * 25) - Math.min(100, txt.length - want.length);
          if (score > bestScore) { bestScore = score; best = n; }
        }
      }
      el = best;
    }
  }
  if (!el) return '';
  el.scrollIntoView({ block: 'center', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  const label = ((el.innerText || el.getAttribute('aria-label') || el.value || el.placeholder || '') + '')
    .replace(/\s+/g, ' ').trim().slice(0, 260);
  const anchor = el.closest ? el.closest('a[href]') : null;
  return JSON.stringify({
    x: r.left + r.width / 2, y: r.top + r.height / 2,
    label: label || spec.text || spec.target || '',
    href: anchor ? anchor.href : '',
  });
})()"#;

/// Resolve an action's click target via one marked evaluate.
/// `Err(message)` is a step failure (target not found).
pub(crate) async fn resolve_target(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
) -> std::result::Result<ResolvedTarget, String> {
    let spec_json = serde_json::to_string(&target_spec(act)).unwrap_or_else(|_| "{}".into());
    let expr = RESOLVE_JS_TEMPLATE.replace("__SPEC__", &spec_json);
    let raw = eval_string(sess, &expr)
        .await
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "target did not match any visible element".to_owned())?;
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("target resolve reply: {e}"))?;
    let x = parsed
        .get("x")
        .and_then(|v| v.as_f64())
        .ok_or("target has no x")?;
    let y = parsed
        .get("y")
        .and_then(|v| v.as_f64())
        .ok_or("target has no y")?;
    Ok(ResolvedTarget {
        x,
        y,
        label: strip_control_chars(
            parsed
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or_default(),
        ),
    })
}

/// `{"type":"open","url":...}` — guard, navigate, settle, consent
/// policy. A guard refusal is a `Blocked` halt carrying the guard's
/// own message (the single-tool `browser.open` path refuses the
/// same URL with the same error before any navigation).
pub(crate) async fn exec_open(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
    allowlist: &PrivateOriginAllowlist,
) -> StepOutcome {
    let url = spec_string(act, "url");
    if url.is_empty() {
        return StepOutcome::halted(
            serde_json::json!({"type": "open", "status": "failed", "error": "open requires `url`"}),
            Halt::Failed("open requires `url`".into()),
        );
    }
    if let Err(reason) = guard_navigation_url(&url, allowlist) {
        return StepOutcome::halted(
            serde_json::json!({"type": "open", "status": "blocked", "url": url, "error": reason.clone()}),
            Halt::Blocked(reason),
        );
    }
    // Repeated-open guard: still on this URL, text unchanged ->
    // cached digest, no reload/navigation.
    if let Some(digest) = sess.cached_digest_for(&url).await {
        let mut out =
            StepOutcome::done(serde_json::json!({"type": "open", "url": url, "cached": true}));
        let resolved = current_result_shape();
        out.extraction = Some(if resolved.shape == ResultShape::Outline {
            shaped_extraction(sess, &resolved).await
        } else {
            serde_json::json!({"kind": "digest", "digest": digest})
        });
        return out;
    }
    if let Err(e) = sess
        .cdp("Page.navigate", serde_json::json!({ "url": url }))
        .await
    {
        let reason = e.to_string();
        return StepOutcome::halted(
            serde_json::json!({"type": "open", "status": "failed", "url": url, "error": reason.clone()}),
            Halt::Failed(reason),
        );
    }
    let consent = settle_after_navigation(sess).await;
    // Populate the repeated-open cache for this URL.
    if let Some(digest) = build_page_digest(sess).await {
        sess.store_digest_cache(&url, digest).await;
    }
    let mut out = StepOutcome::done(serde_json::json!({"type": "open", "url": url}));
    out.consent = consent;
    out
}

/// `{"type":"click", ...target}` — resolve, gate the resolved
/// label through [`gate_click`] exactly like `browser.cua` clicks
/// (irreversible labels halt with `needs_confirmation` and the
/// mouse is never pressed), then human-click the centre.
pub(crate) async fn exec_click(sess: &mut BrowserSession, act: &serde_json::Value) -> StepOutcome {
    exec_click_inner(sess, act, false).await
}

/// Confirmed click (row B6): the person already confirmed this
/// sensitive label, so the gate is skipped this once.
pub(crate) async fn exec_click_confirmed(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
) -> Option<StepOutcome> {
    Some(exec_click_inner(sess, act, true).await)
}

async fn exec_click_inner(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
    confirmed: bool,
) -> StepOutcome {
    let resolved = match resolve_target(sess, act).await {
        Ok(r) => r,
        Err(reason) => {
            return StepOutcome::halted(
                serde_json::json!({"type": "click", "status": "failed", "error": reason.clone()}),
                Halt::Failed(reason),
            );
        }
    };
    if !confirmed && gate_click(&resolved.label) == ActionGate::NeedsConfirmation {
        return StepOutcome::halted(
            serde_json::json!({"type": "click", "status": "needs_confirmation", "label": resolved.label.clone()}),
            Halt::NeedsConfirmation(resolved.label.clone()),
        );
    }
    // Mutating side effect: cached digests may now be stale.
    sess.clear_digest_cache();
    if let Err(e) = human_click(sess, resolved.x, resolved.y, &resolved.label).await {
        let reason = e.to_string();
        return StepOutcome::halted(
            serde_json::json!({"type": "click", "status": "failed", "label": resolved.label, "error": reason.clone()}),
            Halt::Failed(reason),
        );
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    StepOutcome::done(serde_json::json!({
        "type": "click", "label": resolved.label, "x": resolved.x.round(), "y": resolved.y.round()
    }))
}
