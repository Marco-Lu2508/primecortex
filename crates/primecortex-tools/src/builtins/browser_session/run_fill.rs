//! The `fill` action for `browser.run`: resolve a form field by
//! selector/name/label/text, gate its label like the `browser.cua`
//! focus click, then set the value with the native setter so
//! framework inputs fire input/change events.
use super::run_act::{Halt, StepOutcome, spec_string};
use super::*;
use super::{ActionGate, gate_click};

const FILL_PRE_JS_TEMPLATE: &str = r#"(() => {
  const pcx_run_fill_pre = true;
  const spec = __SPEC__;
  const norm = (x) => ((x || '') + '').replace(/\s+/g, ' ').trim().toLowerCase();
  const FIELD = 'input, textarea, select, [contenteditable="true"]';
  const labelOf = (el) => {
    const byLabel = el.labels && el.labels[0] ? el.labels[0].innerText : '';
    return ((el.getAttribute?.('aria-label') || el.placeholder || byLabel || el.name || el.id || '') + '')
      .replace(/\s+/g, ' ').trim().slice(0, 260);
  };
  let el = null;
  if (spec.selector) { try { el = document.querySelector(spec.selector); } catch (_) {} }
  if (!el) {
    const all = Array.from(document.querySelectorAll(FIELD));
    const wantName = spec.name || spec.label || spec.text || spec.target || '';
    const want = norm(wantName);
    el = all.find((n) => n.name === wantName || n.id === wantName) || null;
    if (!el && want) {
      el = all.find((n) => norm(labelOf(n)) === want)
        || all.find((n) => norm(labelOf(n)).includes(want)) || null;
    }
  }
  if (!el) return '';
  el.scrollIntoView({ block: 'center', behavior: 'instant' });
  const r = el.getBoundingClientRect();
  return JSON.stringify({
    x: r.left + r.width / 2, y: r.top + r.height / 2,
    label: labelOf(el), tag: el.tagName.toLowerCase(),
  });
})()"#;

const FILL_SET_JS_TEMPLATE: &str = r#"(() => {
  const pcx_run_fill_set = true;
  const x = __X__;
  const y = __Y__;
  const value = __VALUE__;
  const el0 = document.elementFromPoint(x, y);
  const el = el0 ? (el0.closest('input, textarea, select, [contenteditable="true"]') || el0) : null;
  if (!el) return '';
  el.focus();
  if (el.tagName === 'SELECT') {
    const want = ('' + value).trim().toLowerCase();
    const opt = Array.from(el.options).find((o) => o.value.toLowerCase() === want || o.text.trim().toLowerCase() === want);
    if (!opt) return '';
    el.value = opt.value;
  } else if (el.isContentEditable) {
    el.textContent = value;
  } else {
    const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
    if (setter) setter.call(el, value); else el.value = value;
  }
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return 'ok';
})()"#;

/// `{"type":"fill", ...field, "value":...}` — resolve the field,
/// gate its label like the `browser.cua` focus click
/// (`fill_form`/`set_value` gate the same way), then set the value
/// with the native setter so framework inputs fire input/change.
pub(crate) async fn exec_fill(sess: &mut BrowserSession, act: &serde_json::Value) -> StepOutcome {
    exec_fill_inner(sess, act, false).await
}

/// Confirmed fill (row B6): the person already confirmed.
pub(crate) async fn exec_fill_confirmed(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
) -> Option<StepOutcome> {
    Some(exec_fill_inner(sess, act, true).await)
}

async fn exec_fill_inner(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
    confirmed: bool,
) -> StepOutcome {
    let value = match act.get("value") {
        Some(v) => v
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| v.to_string()),
        None => {
            return StepOutcome::halted(
                serde_json::json!({"type": "fill", "status": "failed", "error": "fill requires `value`"}),
                Halt::Failed("fill requires `value`".into()),
            );
        }
    };
    let spec = serde_json::json!({
        "selector": spec_string(act, "selector"),
        "name": spec_string(act, "name"),
        "label": spec_string(act, "label"),
        "text": spec_string(act, "text"),
        "target": act.get("target").and_then(|v| v.as_str()).unwrap_or_default(),
    });
    let spec_json = serde_json::to_string(&spec).unwrap_or_else(|_| "{}".into());
    let pre_expr = FILL_PRE_JS_TEMPLATE.replace("__SPEC__", &spec_json);
    let raw = eval_string(sess, &pre_expr).await.filter(|s| !s.is_empty());
    let Some(raw) = raw else {
        let reason = "field did not match any form control".to_owned();
        return StepOutcome::halted(
            serde_json::json!({"type": "fill", "status": "failed", "error": reason.clone()}),
            Halt::Failed(reason),
        );
    };
    let parsed: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            let reason = format!("fill resolve reply: {e}");
            return StepOutcome::halted(
                serde_json::json!({"type": "fill", "status": "failed", "error": reason.clone()}),
                Halt::Failed(reason),
            );
        }
    };
    let label = strip_control_chars(
        parsed
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
    );
    if !confirmed && gate_click(&label) == ActionGate::NeedsConfirmation {
        return StepOutcome::halted(
            serde_json::json!({"type": "fill", "status": "needs_confirmation", "label": label.clone()}),
            Halt::NeedsConfirmation(label),
        );
    }
    let (Some(x), Some(y)) = (
        parsed.get("x").and_then(|v| v.as_f64()),
        parsed.get("y").and_then(|v| v.as_f64()),
    ) else {
        let reason = "field has no coordinates".to_owned();
        return StepOutcome::halted(
            serde_json::json!({"type": "fill", "status": "failed", "error": reason.clone()}),
            Halt::Failed(reason),
        );
    };
    // Mutating side effect: cached digests may now be stale.
    sess.clear_digest_cache();
    let value_json = serde_json::to_string(&value).unwrap_or_else(|_| "\"\"".into());
    let set_expr = FILL_SET_JS_TEMPLATE
        .replace("__X__", &x.to_string())
        .replace("__Y__", &y.to_string())
        .replace("__VALUE__", &value_json);
    match eval_string(sess, &set_expr).await.as_deref() {
        Some("ok") => StepOutcome::done(serde_json::json!({
            "type": "fill", "label": label, "chars": value.chars().count()
        })),
        _ => {
            let reason = "field value could not be set".to_owned();
            StepOutcome::halted(
                serde_json::json!({"type": "fill", "status": "failed", "label": label, "error": reason.clone()}),
                Halt::Failed(reason),
            )
        }
    }
}
