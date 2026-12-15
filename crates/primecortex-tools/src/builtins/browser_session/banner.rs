//! Consent-banner dismissal in the live page.
use super::*;

/// Automatically detect and human-click Cookie/GDPR consent dialogs ("Zustimmen", "Alle akzeptieren",
/// "Accept all", etc.) across Main DOM, nested Shadow DOMs (Consentmanager/Usercentrics/OneTrust/Cookiebot),
/// Same-Origin `<iframe>`s, AND Out-Of-Process Cross-Origin `<iframe>` Targets (OOPIFs such as
/// Sourcepoint `privacy-mgmt.com`, Google Funding Choices, Quantcast).
pub(crate) async fn try_dismiss_consent_banner(sess: &mut BrowserSession) -> Option<String> {
    const SHADOW_CONSENT_JS: &str = r#"(() => {
      const LABELS = new Set([
        'zustimmen','alle akzeptieren','akzeptieren','alles akzeptieren','akzeptieren und weiter',
        'akzeptieren & weiter','alle cookies akzeptieren','einverstanden','alle zulassen',
        'accept all','accept','accept cookies','accept all cookies','agree','i agree',
        'allow all','allow all cookies','ok, verstanden'
      ]);
      const CMP_RE = /cookie|consent|privacy|datenschutz|gdpr|cmp|onetrust|usercentrics|didomi|sp_message|qc-cmp|quantcast|truste|cookiebot|borlabs|klaro|tcf|dialog|modal|overlay/i;
      const roots = [document];
      const seen = new Set();
      let best = null;
      while (roots.length) {
        const root = roots.shift();
        if (!root || seen.has(root)) continue;
        seen.add(root);
        const all = root.querySelectorAll ? root.querySelectorAll('*') : [];
        for (const el of all) {
          if (el.shadowRoot) roots.push(el.shadowRoot);
          const tag = (el.tagName || '').toUpperCase();
          const role = (el.getAttribute && el.getAttribute('role')) || '';
          if (tag !== 'BUTTON' && tag !== 'A' && role !== 'button' && !(tag === 'INPUT' && (el.type === 'button' || el.type === 'submit'))) continue;
          const txt = ((el.innerText || el.textContent || el.value || el.getAttribute?.('aria-label') || '') + '').trim().toLowerCase().replace(/\s+/g, ' ');
          if (!LABELS.has(txt)) continue;
          const r = el.getBoundingClientRect();
          if (r.width < 32 || r.height < 18 || r.bottom < 0 || r.top > window.innerHeight || r.right < 0 || r.left > window.innerWidth) continue;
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
          const label = ((el.innerText || el.textContent || el.value || 'Zustimmen') + '').trim().slice(0, 28);
          best = { x: r.left + r.width / 2, y: r.top + r.height / 2, label };
          break;
        }
        if (best) break;
      }
      return best ? JSON.stringify(best) : '';
    })()"#;

    if let Some(raw) = eval_string(sess, SHADOW_CONSENT_JS).await
        && !raw.is_empty()
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64())
    {
        let label = v["label"].as_str().unwrap_or("Zustimmen").to_owned();
        if human_click(sess, x, y, &label).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(450)).await;
            return Some(label);
        }
    }

    let Ok(ft) = sess.cdp("Page.getFrameTree", serde_json::json!({})).await else {
        return None;
    };
    let mut child_frames = Vec::new();
    if let Some(tree) = ft.get("frameTree") {
        collect_child_frames(tree, true, &mut child_frames);
    }
    for fid in child_frames.into_iter().take(12) {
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
                .unwrap_or_default();
            if !is_consent_accept_label(name) {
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
                let label = name.trim().to_owned();
                if human_click(sess, x, y, &label).await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(450)).await;
                    return Some(label);
                }
            }
        }
    }

    // Stage 3: Out-Of-Process Cross-Origin <iframe> CDP targets (OOPIFs — e.g. Sourcepoint
    // `cdn.privacy-mgmt.com`, Quantcast, Google Funding Choices). Under Chrome Site Isolation
    // these iframes have their own CDP target in `/json/list` with `type == "iframe"`.
    if let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        && let Ok(resp) = client
            .get(format!("http://127.0.0.1:{}/json/list", sess.debug_port))
            .send()
            .await
        && let Ok(targets) = resp.json::<Vec<serde_json::Value>>().await
    {
        const OOPIF_CONSENT_JS: &str = r#"(() => {
          const LABELS = new Set([
            'zustimmen','alle akzeptieren','akzeptieren','alles akzeptieren','akzeptieren und weiter',
            'akzeptieren & weiter','alle cookies akzeptieren','einverstanden','alle zulassen',
            'accept all','accept','accept cookies','accept all cookies','agree','i agree',
            'allow all','allow all cookies','ok, verstanden'
          ]);
          const roots = [document];
          const seen = new Set();
          while (roots.length) {
            const root = roots.shift();
            if (!root || seen.has(root)) continue;
            seen.add(root);
            for (const el of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {
              if (el.shadowRoot) roots.push(el.shadowRoot);
              const tag = (el.tagName || '').toUpperCase();
              const role = (el.getAttribute && el.getAttribute('role')) || '';
              if (tag !== 'BUTTON' && tag !== 'A' && role !== 'button') continue;
              const txt = ((el.innerText || el.textContent || el.getAttribute?.('aria-label') || '') + '').trim().toLowerCase().replace(/\s+/g, ' ');
              if (!LABELS.has(txt)) continue;
              const cs = getComputedStyle(el);
              if (cs.visibility === 'hidden' || cs.display === 'none' || parseFloat(cs.opacity) < 0.1) continue;
              el.scrollIntoView({ block: 'center', behavior: 'instant' });
              const r = el.getBoundingClientRect();
              if (r.width < 24 || r.height < 16) continue;
              const label = ((el.innerText || el.textContent || 'Zustimmen') + '').trim().slice(0, 28);
              return JSON.stringify({ x: r.left + r.width / 2, y: r.top + r.height / 2, label });
            }
          }
          return '';
        })()"#;

        for t in targets
            .into_iter()
            .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("iframe"))
            .take(6)
        {
            let Some(ws_url) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
                continue;
            };
            let iframe_url = t.get("url").and_then(|v| v.as_str()).unwrap_or_default();
            if let Some(hit) = eval_in_oopif_target(ws_url, OOPIF_CONSENT_JS).await
                && !hit.is_empty()
                && let Ok(v) = serde_json::from_str::<serde_json::Value>(&hit)
                && let (Some(lx), Some(ly)) = (v["x"].as_f64(), v["y"].as_f64())
            {
                let label = v["label"].as_str().unwrap_or("Zustimmen").to_owned();
                let (ox, oy) = find_iframe_viewport_offset(sess, iframe_url).await;
                let abs_x = (ox + lx).clamp(8.0, f64::from(sess.width) - 8.0);
                let abs_y = (oy + ly).clamp(8.0, f64::from(sess.height) - 8.0);
                // Glide the visible human Bezier mouse directly onto the consent button & click!
                let _ = human_click(sess, abs_x, abs_y, &label).await;
                tokio::time::sleep(Duration::from_millis(550)).await;
                return Some(label);
            }
        }
    }
    None
}
