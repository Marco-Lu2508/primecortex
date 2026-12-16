//! The `extract` action for `browser.run`: bounded text /
//! selector / table / frames / digest extraction from the live
//! page (moved out of `run_act2` to keep files in size budget).
use super::run_act::{Halt, StepOutcome, spec_string};
use super::*;

fn cap_text(text: &str, max: usize) -> String {
    strip_control_chars(text).chars().take(max).collect()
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

const FRAMES_JS_TEMPLATE: &str = r#"(() => {
  const pcx_run_frames = true;
  __STRUCTURED_FN__
  const clean = (s, n) => ((s || '') + '').trim().slice(0, n);
  const out = [];
  for (const fr of Array.from(document.querySelectorAll('iframe')).slice(0, 6)) {
    let text = '';
    let sameOrigin = false;
    try {
      const d = fr.contentDocument;
      if (d) {
        sameOrigin = true;
        text = clean(d.body ? pcx_structured_text(d.body, '') : '', 600);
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
            let text = eval_string(sess, &structured_text_eval("document.body"))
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
                "(() => {{ const pcx_run_extract_selector = true; {STRUCTURED_TEXT_FN_JS} \
                 try {{ const el = document.querySelector({sel_json}); if (!el) return ''; \
                 if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA') \
                 return (el.value || '').slice(0, 8000); \
                 return pcx_structured_text(el, '').slice(0, 8000); }} \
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
            let frames_expr =
                FRAMES_JS_TEMPLATE.replace("__STRUCTURED_FN__", STRUCTURED_TEXT_FN_JS);
            let raw = eval_string(sess, &frames_expr)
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
            let resolved = current_result_shape();
            let extraction = shaped_extraction(sess, &resolved).await;
            let entry_kind = if resolved.shape == ResultShape::Outline {
                "outline"
            } else {
                "digest"
            };
            (
                extraction,
                serde_json::json!({"type": "extract", "kind": entry_kind}),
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
