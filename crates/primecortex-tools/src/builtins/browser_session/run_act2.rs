//! Action executors for `browser.run` (second half): submit,
//! follow-link, extract and wait_for. Same guard set as the first
//! half (`run_act`): navigation URLs through
//! [`guard_navigation_url`], click/submit labels through
//! [`gate_click`], consent policy after navigations, redaction on
//! every extracted string.
use super::run_act::{Halt, StepOutcome, guard_navigation_url, spec_string};
use super::wait::{WaitCondition, clamp_wait_timeout_ms, wait_for_condition};
use super::*;
use super::{ActionGate, gate_click};

fn cap_text(text: &str, max: usize) -> String {
    strip_control_chars(text).chars().take(max).collect()
}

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
    if gate_click(&label) == ActionGate::NeedsConfirmation {
        return StepOutcome::halted(
            serde_json::json!({"type": "submit", "status": "needs_confirmation", "label": label.clone()}),
            Halt::NeedsConfirmation(label),
        );
    }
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
    if gate_click(&label) == ActionGate::NeedsConfirmation {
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
        if let Err(reason) = guard_navigation_url(&href, allowlist) {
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
    match human_click(sess, x, y, &label).await {
        Ok(()) => {
            tokio::time::sleep(Duration::from_millis(450)).await;
            StepOutcome::done(serde_json::json!({"type": "follow_link", "label": label}))
        }
        Err(e) => failed("follow_link", e.to_string()),
    }
}

const TABLE_JS_TEMPLATE: &str = r#"(() => {
  const pcx_run_table = true;
  const sel = __SEL__;
  const tbl = sel ? document.querySelector(sel) : Array.from(document.querySelectorAll('table')).sort((a, b) => b.rows.length - a.rows.length)[0];
  if (!tbl) return JSON.stringify({ headers: [], rows: [] });
  const clean = (el) => (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 140);
  const headRow = tbl.tHead?.rows?.[0] || tbl.rows?.[0];
  const headers = headRow ? Array.from(headRow.cells).map(clean) : [];
  const body = tbl.tBodies?.length ? tbl.tBodies[0].rows : tbl.rows;
  const skip = tbl.tHead?.rows?.length ? 0 : 1;
  const rows = Array.from(body).slice(skip, skip + 80)
    .map((r) => Array.from(r.cells).map(clean)).filter((r) => r.some(Boolean));
  return JSON.stringify({ headers, rows });
})()"#;

const FRAMES_JS: &str = r#"(() => {
  const pcx_run_frames = true;
  const clean = (s, n) => ((s || '') + '').trim().slice(0, n);
  const out = [];
  for (const fr of Array.from(document.querySelectorAll('iframe')).slice(0, 6)) {
    let text = '';
    let sameOrigin = false;
    try {
      const d = fr.contentDocument;
      if (d) {
        sameOrigin = true;
        text = clean(d.body ? d.body.innerText : '', 600);
      }
    } catch (_) {}
    out.push({ src: clean(fr.src || fr.getAttribute('src'), 300), same_origin: sameOrigin, text });
    if (out.length >= 4) break;
  }
  return JSON.stringify(out);
})()"#;

/// Extract a table as `{headers, rows}` JSON (bounded: ≤ 80 rows,
/// ≤ 20 cells/row, ≤ 140 chars/cell, redacted in Rust).
async fn extract_table(sess: &mut BrowserSession, selector: &str) -> Option<serde_json::Value> {
    let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "null".into());
    let expr = TABLE_JS_TEMPLATE.replace("__SEL__", &sel_json);
    let raw = eval_string(sess, &expr).await?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let clean_cells = |cells: &[serde_json::Value]| -> Vec<serde_json::Value> {
        cells
            .iter()
            .take(20)
            .map(|c| serde_json::json!(cap_text(c.as_str().unwrap_or_default(), 140)))
            .collect()
    };
    let headers = parsed
        .get("headers")
        .and_then(|v| v.as_array())
        .map_or_else(Vec::new, |a| clean_cells(a));
    let rows: Vec<_> =
        parsed
            .get("rows")
            .and_then(|v| v.as_array())
            .map_or_else(Vec::new, |rows| {
                rows.iter()
                    .take(80)
                    .map(|r| {
                        serde_json::Value::Array(
                            r.as_array()
                                .map_or_else(Vec::new, |cells| clean_cells(cells)),
                        )
                    })
                    .collect()
            });
    Some(serde_json::json!({ "headers": headers, "rows": rows }))
}

/// `{"type":"extract", "kind": "text"|"selector"|"table"|"frames"|"digest", ...}`
/// — bounded extraction; `digest` (the default) is the
/// [`build_page_digest`] payload. The returned extraction is also
/// surfaced at the top level of the `browser.run` result.
pub(crate) async fn exec_extract(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
) -> StepOutcome {
    let kind = spec_string(act, "kind");
    let kind = if kind.is_empty() {
        "digest"
    } else {
        kind.as_str()
    };
    let (extraction, entry) = match kind {
        "text" => {
            let text = eval_string(sess, "document.body ? document.body.innerText : ''")
                .await
                .unwrap_or_default();
            let text = cap_text(&text, 8_000);
            (
                serde_json::json!({ "kind": "text", "text": text }),
                serde_json::json!({"type": "extract", "kind": "text"}),
            )
        }
        "selector" => {
            let selector = spec_string(act, "selector");
            if selector.is_empty() {
                let reason = "extract kind=selector requires `selector`".to_owned();
                return StepOutcome::halted(
                    serde_json::json!({"type": "extract", "status": "failed", "error": reason.clone()}),
                    Halt::Failed(reason),
                );
            }
            let sel_json = serde_json::to_string(&selector).unwrap_or_else(|_| "\"\"".into());
            let expr = format!(
                "(() => {{ const pcx_run_extract_selector = true; \
                 try {{ const el = document.querySelector({sel_json}); if (!el) return ''; \
                 return (el.innerText || el.value || el.textContent || '').slice(0, 8000); }} \
                 catch (_) {{ return ''; }} }})()"
            );
            match eval_string(sess, &expr).await.filter(|s| !s.is_empty()) {
                Some(text) => {
                    let text = cap_text(&text, 8_000);
                    (
                        serde_json::json!({ "kind": "selector", "selector": selector, "text": text }),
                        serde_json::json!({"type": "extract", "kind": "selector", "selector": selector}),
                    )
                }
                None => {
                    let reason = format!("selector {selector:?} matched nothing");
                    return StepOutcome::halted(
                        serde_json::json!({"type": "extract", "status": "failed", "error": reason.clone()}),
                        Halt::Failed(reason),
                    );
                }
            }
        }
        "table" => {
            let selector = spec_string(act, "selector");
            match extract_table(sess, &selector).await {
                Some(table) => {
                    let row_count = table["rows"].as_array().map_or(0, Vec::len);
                    (
                        serde_json::json!({ "kind": "table", "table": table }),
                        serde_json::json!({"type": "extract", "kind": "table", "rows": row_count}),
                    )
                }
                None => (
                    failed_extract("table"),
                    serde_json::json!({"type": "extract", "kind": "table"}),
                ),
            }
        }
        "frames" => {
            let raw = eval_string(sess, FRAMES_JS)
                .await
                .unwrap_or_else(|| "[]".into());
            let frames: serde_json::Value =
                serde_json::from_str(&raw).unwrap_or(serde_json::json!([]));
            let count = frames.as_array().map_or(0, Vec::len);
            (
                serde_json::json!({ "kind": "frames", "frames": frames }),
                serde_json::json!({"type": "extract", "kind": "frames", "count": count}),
            )
        }
        _ => {
            let digest = build_page_digest(sess)
                .await
                .unwrap_or_else(|| cap_digest(serde_json::json!({})));
            (
                serde_json::json!({ "kind": "digest", "digest": digest }),
                serde_json::json!({"type": "extract", "kind": "digest"}),
            )
        }
    };
    let mut out = StepOutcome::done(entry);
    out.extraction = Some(extraction);
    out
}

fn failed_extract(kind: &str) -> serde_json::Value {
    serde_json::json!({ "kind": kind, "error": "extraction returned no data" })
}

/// `{"type":"wait_for", ...condition, "timeout_ms":...}` — the
/// bounded [`wait_for_condition`] poll; a timeout halts the batch
/// with honest `timeout` status (later actions `not_executed`).
pub(crate) async fn exec_wait_for(
    sess: &mut BrowserSession,
    act: &serde_json::Value,
) -> StepOutcome {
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
        StepOutcome::done(serde_json::json!({
            "type": "wait_for", "status": "satisfied",
            "waited_ms": outcome.waited_ms, "condition": cond.describe()
        }))
    } else {
        StepOutcome::halted(
            serde_json::json!({
                "type": "wait_for", "status": "timeout",
                "waited_ms": outcome.waited_ms, "timeout_ms": outcome.timeout_ms,
                "condition": cond.describe()
            }),
            Halt::Failed(format!(
                "wait_for timed out after {} ms: {}",
                outcome.timeout_ms,
                cond.describe()
            )),
        )
    }
}
