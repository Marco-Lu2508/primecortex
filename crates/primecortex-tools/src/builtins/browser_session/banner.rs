//! Consent-banner detection in the live page (never auto-accepts).
//!
//! Detection reuses the main-DOM / shadow-root walk, the
//! accessibility tree of child frames and OOPIF targets. What
//! happens with the hits is decided by [`ConsentPolicy`]: `Report`
//! clicks nothing, `RejectOnly` clicks at most one reject-labelled
//! button, `Off` never reaches this module.
use super::*;

/// Detect the banner under the env policy and act per policy.
/// The resulting report is stored on the session (so a just-rejected
/// banner still shows `action: "rejected"` after it disappears) and
/// returned for the observation payload.
pub(crate) async fn handle_consent_banner(sess: &mut BrowserSession) -> Option<ConsentReport> {
    handle_consent_banner_with_policy(sess, ConsentPolicy::from_env()).await
}

/// Detect the banner under an explicit `policy` (test seam; production
/// callers use [`handle_consent_banner`]).
pub(crate) async fn handle_consent_banner_with_policy(
    sess: &mut BrowserSession,
    policy: ConsentPolicy,
) -> Option<ConsentReport> {
    if policy == ConsentPolicy::Off {
        sess.last_consent_banner = None;
        return None;
    }
    let mut report = report_from_candidates(detect_consent_candidates(sess).await)?;
    if policy == ConsentPolicy::RejectOnly
        && let Some(idx) = select_reject_index(&report)
    {
        let (x, y, label) = {
            let b = &report.buttons[idx];
            (b.x, b.y, b.label.clone())
        };
        if human_click(sess, x, y, &label).await.is_ok() {
            report.action = Some("rejected".to_owned());
            report.clicked_label = Some(label);
            tokio::time::sleep(Duration::from_millis(450)).await;
        }
    }
    sess.last_consent_banner = Some(report.clone());
    Some(report)
}

/// Raw candidates from all detection stages (unclassified, deduped
/// and capped by `report_from_candidates`).
async fn detect_consent_candidates(sess: &mut BrowserSession) -> Vec<ConsentCandidate> {
    // Stage 1: main DOM + nested shadow roots. Only buttons inside a
    // consent-like context (CMP ancestor or fixed/dialog container)
    // are collected; classification happens in Rust.
    const SCAN_JS: &str = r#"(() => {
      const pcx_consent_scan = true;
      const CMP_RE = /cookie|consent|privacy|datenschutz|gdpr|cmp|onetrust|usercentrics|didomi|sp_message|qc-cmp|quantcast|truste|cookiebot|borlabs|klaro|tcf|dialog|modal|overlay/i;
      const roots = [document];
      const seen = new Set();
      const found = [];
      while (roots.length && found.length < 12) {
        const root = roots.shift();
        if (!root || seen.has(root)) continue;
        seen.add(root);
        const all = root.querySelectorAll ? root.querySelectorAll('*') : [];
        for (const el of all) {
          if (el.shadowRoot) roots.push(el.shadowRoot);
          const tag = (el.tagName || '').toUpperCase();
          const role = (el.getAttribute && el.getAttribute('role')) || '';
          if (tag !== 'BUTTON' && tag !== 'A' && role !== 'button' && !(tag === 'INPUT' && (el.type === 'button' || el.type === 'submit'))) continue;
          const label = ((el.innerText || el.textContent || el.value || el.getAttribute?.('aria-label') || '') + '').trim().replace(/\s+/g, ' ').slice(0, 80);
          if (!label) continue;
          const r = el.getBoundingClientRect();
          if (r.width < 24 || r.height < 16 || r.bottom < 0 || r.top > window.innerHeight || r.right < 0 || r.left > window.innerWidth) continue;
          const cs = getComputedStyle(el);
          if (cs.visibility === 'hidden' || cs.display === 'none' || parseFloat(cs.opacity) < 0.1) continue;
          let inCtx = false;
          let cur = el;
          for (let d = 0; d < 10 && cur; d++) {
            const idCls = ((cur.id || '') + ' ' + (typeof cur.className === 'string' ? cur.className : '') + ' ' + (cur.getAttribute?.('aria-label') || '')).toString();
            if (CMP_RE.test(idCls)) { inCtx = true; break; }
            if (cur.nodeType === 1) {
              const pcs = getComputedStyle(cur);
              if (pcs.position === 'fixed' || cur.getAttribute?.('role') === 'dialog' || cur.tagName === 'DIALOG') { inCtx = true; break; }
            }
            cur = cur.parentElement || (cur.getRootNode && cur.getRootNode().host) || null;
          }
          if (!inCtx) continue;
          found.push({ x: r.left + r.width / 2, y: r.top + r.height / 2, label });
          if (found.length >= 12) break;
        }
      }
      return JSON.stringify(found);
    })()"#;
    if let Some(raw) = eval_string(sess, SCAN_JS).await
        && !raw.is_empty()
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(arr) = v.as_array()
    {
        let out: Vec<ConsentCandidate> = arr
            .iter()
            .filter_map(|e| {
                Some(ConsentCandidate {
                    x: e["x"].as_f64()?,
                    y: e["y"].as_f64()?,
                    label: e["label"].as_str()?.to_owned(),
                })
            })
            .collect();
        if !out.is_empty() {
            return out;
        }
    }
    // Stage 2: child frames via the accessibility tree. Only labels
    // that classify as a consent button (accept/reject/settings) are
    // collected — acceptance there is reporting-only, never a click.
    let stage2 = ax_child_frame_candidates(sess).await;
    if !stage2.is_empty() {
        return stage2;
    }
    // Stage 3: out-of-process cross-origin iframe CDP targets.
    oopif_candidates(sess).await
}

/// Stage 2: collect classifiable buttons/links from child-frame AX trees.
async fn ax_child_frame_candidates(sess: &mut BrowserSession) -> Vec<ConsentCandidate> {
    let Ok(ft) = sess.cdp("Page.getFrameTree", serde_json::json!({})).await else {
        return Vec::new();
    };
    let mut child_frames = Vec::new();
    if let Some(tree) = ft.get("frameTree") {
        collect_child_frames(tree, true, &mut child_frames);
    }
    let mut out = Vec::new();
    for fid in child_frames.into_iter().take(12) {
        if out.len() >= 12 {
            break;
        }
        let Ok(ax) = sess
            .cdp(
                "Accessibility.getFullAXTree",
                serde_json::json!({ "frameId": fid }),
            )
            .await
        else {
            continue;
        };
        let Some(nodes) = ax.get("nodes").and_then(|v| v.as_array()) else {
            continue;
        };
        for node in nodes {
            let role = node
                .pointer("/role/value")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if role != "button" && role != "link" {
                continue;
            }
            let name = node
                .pointer("/name/value")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_owned();
            if name.is_empty() || classify_consent_label(&name) == ConsentButtonKind::Unknown {
                continue;
            }
            let Some(bid) = node.get("backendDOMNodeId").and_then(|v| v.as_i64()) else {
                continue;
            };
            let Ok(bm) = sess
                .cdp(
                    "DOM.getBoxModel",
                    serde_json::json!({ "backendNodeId": bid }),
                )
                .await
            else {
                continue;
            };
            let Some(c) = bm.pointer("/model/content").and_then(|v| v.as_array()) else {
                continue;
            };
            if c.len() < 8 {
                continue;
            }
            let mut x = (c[0].as_f64().unwrap_or(0.0) + c[4].as_f64().unwrap_or(0.0)) / 2.0;
            let mut y = (c[1].as_f64().unwrap_or(0.0) + c[5].as_f64().unwrap_or(0.0)) / 2.0;
            if let Ok(owner) = sess
                .cdp("DOM.getFrameOwner", serde_json::json!({ "frameId": fid }))
                .await
                && let Some(obid) = owner.get("backendNodeId").and_then(|v| v.as_i64())
                && let Ok(obm) = sess
                    .cdp(
                        "DOM.getBoxModel",
                        serde_json::json!({ "backendNodeId": obid }),
                    )
                    .await
                && let Some(oc) = obm.pointer("/model/content").and_then(|v| v.as_array())
                && oc.len() >= 8
            {
                let ox = oc[0].as_f64().unwrap_or(0.0);
                let oy = oc[1].as_f64().unwrap_or(0.0);
                let ow = oc[4].as_f64().unwrap_or(0.0) - ox;
                let oh = oc[5].as_f64().unwrap_or(0.0) - oy;
                if ox > 1.0 && x < ow && y < oh && x < ox {
                    x += ox;
                    y += oy;
                }
            }
            if x > 5.0 && y > 5.0 && x < f64::from(sess.width) && y < f64::from(sess.height) {
                out.push(ConsentCandidate { label: name, x, y });
                if out.len() >= 12 {
                    break;
                }
            }
        }
    }
    out
}

/// Stage 3: OOPIF targets (Sourcepoint/Quantcast style overlays).
/// Returns classifiable buttons only; coordinates are converted to
/// the main viewport but nothing is clicked here.
async fn oopif_candidates(sess: &mut BrowserSession) -> Vec<ConsentCandidate> {
    const OOPIF_SCAN_JS: &str = r#"(() => {
      const pcx_consent_scan = true;
      const roots = [document];
      const seen = new Set();
      const found = [];
      while (roots.length && found.length < 12) {
        const root = roots.shift();
        if (!root || seen.has(root)) continue;
        seen.add(root);
        for (const el of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {
          if (el.shadowRoot) roots.push(el.shadowRoot);
          const tag = (el.tagName || '').toUpperCase();
          const role = (el.getAttribute && el.getAttribute('role')) || '';
          if (tag !== 'BUTTON' && tag !== 'A' && role !== 'button') continue;
          const label = ((el.innerText || el.textContent || el.getAttribute?.('aria-label') || '') + '').trim().replace(/\s+/g, ' ').slice(0, 80);
          if (!label) continue;
          const cs = getComputedStyle(el);
          if (cs.visibility === 'hidden' || cs.display === 'none' || parseFloat(cs.opacity) < 0.1) continue;
          el.scrollIntoView({ block: 'center', behavior: 'instant' });
          const r = el.getBoundingClientRect();
          if (r.width < 24 || r.height < 16) continue;
          found.push({ x: r.left + r.width / 2, y: r.top + r.height / 2, label });
          if (found.length >= 12) break;
        }
      }
      return JSON.stringify(found);
    })()"#;
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return Vec::new();
    };
    let Ok(resp) = client
        .get(format!("http://127.0.0.1:{}/json/list", sess.debug_port))
        .send()
        .await
    else {
        return Vec::new();
    };
    let Ok(targets) = resp.json::<Vec<serde_json::Value>>().await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for t in targets
        .into_iter()
        .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("iframe"))
        .take(6)
    {
        let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        let iframe_url = t.get("url").and_then(|v| v.as_str()).unwrap_or_default();
        let Some(hit) = eval_in_oopif_target(ws_url, OOPIF_SCAN_JS).await else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&hit) else {
            continue;
        };
        let Some(arr) = v.as_array() else {
            continue;
        };
        let (ox, oy) = find_iframe_viewport_offset(sess, iframe_url).await;
        for e in arr {
            let (Some(lx), Some(ly), Some(label)) =
                (e["x"].as_f64(), e["y"].as_f64(), e["label"].as_str())
            else {
                continue;
            };
            if classify_consent_label(label) == ConsentButtonKind::Unknown {
                continue;
            }
            out.push(ConsentCandidate {
                x: (ox + lx).clamp(8.0, f64::from(sess.width) - 8.0),
                y: (oy + ly).clamp(8.0, f64::from(sess.height) - 8.0),
                label: label.to_owned(),
            });
            if out.len() >= 12 {
                break;
            }
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}
