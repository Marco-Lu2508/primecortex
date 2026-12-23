//! Action executors for `browser.run` (second half): submit,
//! follow-link, extract and wait_for. Same guard set as the first
//! half (`run_act`): navigation URLs through
//! [`guard_navigation_url`], click/submit labels through
//! [`gate_click`], consent policy after navigations, redaction on
//! every extracted string.
use super::run_act::{Halt, StepOutcome, guard_navigation_url, spec_string};
use super::wait::{WaitCondition, clamp_wait_timeout_ms, wait_for_condition};
use super::wait_change::WAIT_NO_CHANGE_HINT;
use super::*;
use super::{ActionGate, gate_click};

fn failed(ty: &str, reason: String) -> StepOutcome {
    StepOutcome::halted(
        serde_json::json!({"type": ty, "status": "failed", "error": reason.clone()}),
        Halt::Failed(reason),
    )
}

const SUBMIT_PRE_JS_TEMPLATE: &str = r#"(() => {
  const pcx_run_submit_pre = true;
  const spec = __SPEC__;
  const norm = (x) => ((x || '') + '').replace(/\s+/g, ' ').trim().toLowerCase();
  const labelOf = (el) => ((el.innerText || el.getAttribute?.('aria-label') || el.value || el.title || '') + '')
    .replace(/\s+/g, ' ').trim().slice(0, 260);
  let el = null;
  if (spec.selector) { try { el = document.querySelector(spec.selector); } catch (_) {} }
  const want = norm(spec.text || spec.target || '');
  const candidates = Array.from(document.querySelectorAll('button, input[type="submit"], input[type="button"], [role="button"]'));
  if (!el && want) {
    el = candidates.find((n) => norm(labelOf(n)) === want)
      || candidates.find((n) => norm(labelOf(n)).includes(want)) || null;
  }
  if (!el) el = candidates.find((n) => (n.type || '').toLowerCase() === 'submit') || null;
  if (!el) {
    const form = document.querySelector('form');
    if (form) {
      el = form.querySelector('button, input[type="submit"], input[type="button"]');
    }
  }
  if (!el) {
    if (document.querySelector('form')) return JSON.stringify({ x: 0, y: 0, label: '(form submit)', via: 'form' });
    return '';
  }
  el.scrollIntoView({ block: 'center', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  return JSON.stringify({ x: r.left + r.width / 2, y: r.top + r.height / 2, label: labelOf(el) || want, via: 'click' });
})()"#;

const SUBMIT_FORM_JS: &str = r#"(() => {
  const pcx_run_submit_form = true;
  const f = document.querySelector('form');
  if (!f) return '';
  if (f.requestSubmit) f.requestSubmit(); else f.submit();
  return 'ok';
})()"#;

/// `{"type":"submit", ...}` — resolve the submit control (or the
/// form itself), gate its label through [`gate_click`] exactly
/// like the `browser.cua` `fill_form` submit click, then click it
/// (or `requestSubmit()` when the form has no button).
pub(crate) async fn exec_submit(sess: &mut BrowserSession, act: &serde_json::Value) -> StepOutcome {
    exec_submit_inner(sess, act, false).await
}

/// Confirmed submit (row B6): the person already confirmed.
pub(crate) async fn exec_submit_confirmed(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
) -> Option<StepOutcome> {
    Some(exec_submit_inner(sess, act, true).await)
}

async fn exec_submit_inner(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
    confirmed: bool,
) -> StepOutcome {
    let spec = serde_json::json!({
        "selector": spec_string(act, "selector"),
        "text": spec_string(act, "text"),
        "target": act.get("target").and_then(|v| v.as_str()).unwrap_or_default(),
    });
    let spec_json = serde_json::to_string(&spec).unwrap_or_else(|_| "{}".into());
    let expr = SUBMIT_PRE_JS_TEMPLATE.replace("__SPEC__", &spec_json);
    let Some(raw) = eval_string(sess, &expr).await.filter(|s| !s.is_empty()) else {
        return failed("submit", "no submit control or form found".into());
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return failed("submit", format!("submit resolve reply: {e}")),
    };
    let label = strip_control_chars(
        parsed
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
    );
    if !confirmed && gate_click(&label) == ActionGate::NeedsConfirmation {
        return StepOutcome::halted(
            serde_json::json!({"type": "submit", "status": "needs_confirmation", "label": label.clone()}),
            Halt::NeedsConfirmation(label),
        );
    }
    // Mutating side effect: cached digests may now be stale.
    sess.clear_digest_cache();
    let via_form = parsed.get("via").and_then(|v| v.as_str()) == Some("form");
    if via_form {
        return match eval_string(sess, SUBMIT_FORM_JS).await.as_deref() {
            Some("ok") => {
                tokio::time::sleep(Duration::from_millis(450)).await;
                StepOutcome::done(
                    serde_json::json!({"type": "submit", "label": label, "via": "form"}),
                )
            }
            _ => failed("submit", "form submit could not be triggered".into()),
        };
    }
    let (Some(x), Some(y)) = (
        parsed.get("x").and_then(|v| v.as_f64()),
        parsed.get("y").and_then(|v| v.as_f64()),
    ) else {
        return failed("submit", "submit control has no coordinates".into());
    };
    if let Err(e) = human_click(sess, x, y, &label).await {
        return failed("submit", e.to_string());
    }
    tokio::time::sleep(Duration::from_millis(450)).await;
    StepOutcome::done(serde_json::json!({"type": "submit", "label": label}))
}

const LINK_JS_TEMPLATE: &str = r#"(() => {
  const pcx_run_link = true;
  const spec = __SPEC__;
  const norm = (x) => ((x || '') + '').replace(/\s+/g, ' ').trim().toLowerCase();
  const want = norm(spec.text || spec.target || '');
  let el = null;
  if (spec.selector) { try { el = document.querySelector(spec.selector); } catch (_) {} }
  const anchors = Array.from(document.querySelectorAll('a[href]'));
  const textOf = (a) => norm(a.innerText || a.textContent || a.getAttribute?.('aria-label'));
  if (!el && want) {
    el = anchors.find((a) => textOf(a) === want)
      || anchors.find((a) => textOf(a).includes(want)) || null;
  }
  if (!el) return '';
  el.scrollIntoView({ block: 'center', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  return JSON.stringify({
    x: r.left + r.width / 2, y: r.top + r.height / 2,
    label: (el.innerText || '').replace(/\s+/g, ' ').trim().slice(0, 260),
    href: el.href || '',
  });
})()"#;

/// `{"type":"follow_link","text":...}` — resolve the anchor, gate
/// its label like a `browser.cua` link click, guard the resolved
/// href through the navigation guard (a page linking to a private
/// origin is blocked here exactly as a direct open is), then
/// navigate. Falls back to a human click when no href resolves.
pub(crate) async fn exec_follow_link(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
    allowlist: &PrivateOriginAllowlist,
) -> StepOutcome {
    exec_follow_link_inner(sess, act, allowlist, false).await
}

/// Confirmed follow-link (row B6): the person already confirmed.
pub(crate) async fn exec_follow_link_confirmed(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
    allowlist: &PrivateOriginAllowlist,
) -> Option<StepOutcome> {
    Some(exec_follow_link_inner(sess, act, allowlist, true).await)
}

async fn exec_follow_link_inner(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
    allowlist: &PrivateOriginAllowlist,
    confirmed: bool,
) -> StepOutcome {
    let spec = serde_json::json!({
        "selector": spec_string(act, "selector"),
        "text": spec_string(act, "text"),
        "target": act.get("target").and_then(|v| v.as_str()).unwrap_or_default(),
    });
    let spec_json = serde_json::to_string(&spec).unwrap_or_else(|_| "{}".into());
    let expr = LINK_JS_TEMPLATE.replace("__SPEC__", &spec_json);
    let Some(raw) = eval_string(sess, &expr).await.filter(|s| !s.is_empty()) else {
        return failed("follow_link", "link did not match any anchor".into());
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return failed("follow_link", format!("link resolve reply: {e}")),
    };
    let label = strip_control_chars(
        parsed
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
    );
    if !confirmed && gate_click(&label) == ActionGate::NeedsConfirmation {
        return StepOutcome::halted(
            serde_json::json!({"type": "follow_link", "status": "needs_confirmation", "label": label.clone()}),
            Halt::NeedsConfirmation(label),
        );
    }
    let href = parsed
        .get("href")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    if !href.is_empty() && (href.starts_with("http://") || href.starts_with("https://")) {
        if let Err(reason) = guard_navigation_url(&href, allowlist)
            && !allowlist.ask_private(&href).await
        {
            return StepOutcome::halted(
                serde_json::json!({"type": "follow_link", "status": "blocked", "label": label, "url": href, "error": reason.clone()}),
                Halt::Blocked(reason),
            );
        }
        if let Err(e) = sess
            .cdp("Page.navigate", serde_json::json!({ "url": href }))
            .await
        {
            return failed("follow_link", e.to_string());
        }
        tokio::time::sleep(Duration::from_millis(450)).await;
        let consent = handle_consent_banner(sess).await;
        let mut out = StepOutcome::done(
            serde_json::json!({"type": "follow_link", "label": label, "url": href}),
        );
        out.consent = consent;
        return out;
    }
    let (Some(x), Some(y)) = (
        parsed.get("x").and_then(|v| v.as_f64()),
        parsed.get("y").and_then(|v| v.as_f64()),
    ) else {
        return failed("follow_link", "link has no coordinates".into());
    };
    // Click fallback mutates the page: cached digests may be stale.
    sess.clear_digest_cache();
    match human_click(sess, x, y, &label).await {
        Ok(()) => {
            tokio::time::sleep(Duration::from_millis(450)).await;
            StepOutcome::done(serde_json::json!({"type": "follow_link", "label": label}))
        }
        Err(e) => failed("follow_link", e.to_string()),
    }
}

/// `{"type":"wait_for", ...condition, "timeout_ms":...}` — the
/// bounded [`wait_for_condition`] poll; a timeout halts the batch
/// with honest `timeout` status (later actions `not_executed`).
/// Every entry carries the bounded current page `digest` (W5
/// T36); a `change` timeout also carries the no-change `hint`.
pub(crate) async fn exec_wait_for(
    sess: &mut BrowserSession,
    act_in: &serde_json::Value,
) -> StepOutcome {
    let act_owned = normalize_object_keys(act_in);
    let act = &act_owned;
    let cond = match WaitCondition::from_value(act) {
        Ok(c) => c,
        Err(e) => return failed("wait_for", e.to_string()),
    };
    let timeout_ms = clamp_wait_timeout_ms(
        act.get("timeout_ms")
            .and_then(|v| v.as_u64())
            .or_else(|| act.get("ms").and_then(|v| v.as_u64())),
    );
    let outcome = wait_for_condition(sess, &cond, timeout_ms).await;
    if outcome.satisfied {
        let mut entry = serde_json::json!({
            "type": "wait_for", "status": "satisfied",
            "waited_ms": outcome.waited_ms, "condition": cond.describe()
        });
        apply_wait_shape(&mut entry, sess, &current_result_shape(), false).await;
        if let Some(via) = outcome.idle_via_events {
            entry["idle_via_events"] = serde_json::json!(via);
        }
        let mut out = StepOutcome::done(entry.clone());
        if let Some(delta) = &outcome.delta {
            entry["delta"] = serde_json::json!(delta);
            entry["changed"] = serde_json::json!(true);
            out.entry = entry;
            // Surface the late content for the same step when no
            // later `extract` action overwrites it.
            out.extraction = Some(serde_json::json!({ "kind": "text_delta", "text": delta }));
        }
        out
    } else {
        let mut entry = serde_json::json!({
            "type": "wait_for", "status": "timeout",
            "waited_ms": outcome.waited_ms, "timeout_ms": outcome.timeout_ms,
            "condition": cond.describe()
        });
        apply_wait_shape(&mut entry, sess, &current_result_shape(), cond.change).await;
        let mut reason = format!(
            "wait_for timed out after {} ms: {}",
            outcome.timeout_ms,
            cond.describe()
        );
        if entry.get("hint").and_then(|v| v.as_str()) == Some(WAIT_NO_CHANGE_HINT) {
            reason.push_str("; ");
            reason.push_str(WAIT_NO_CHANGE_HINT);
        }
        StepOutcome::halted(entry, Halt::Failed(reason))
    }
}
