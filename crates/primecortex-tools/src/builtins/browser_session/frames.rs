//! OOPIF evaluation and AX-ref extraction.
use super::*;

/// Collect child frame IDs from `Page.getFrameTree` (excluding main frame).
pub(crate) fn collect_child_frames(node: &serde_json::Value, is_root: bool, out: &mut Vec<String>) {
    if !is_root
        && let Some(fid) = node
            .pointer("/frame/id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    {
        out.push(fid.to_owned());
    }
    if let Some(children) = node.get("childFrames").and_then(|v| v.as_array()) {
        for ch in children {
            collect_child_frames(ch, false, out);
        }
    }
}

/// Connect briefly to an Out-Of-Process Cross-Origin `<iframe>` (OOPIF) CDP target and run
/// a `Runtime.evaluate` expression returning a string (used for Sourcepoint/Quantcast/CMP iframes).
pub(crate) async fn eval_in_oopif_target(ws_url: &str, expression: &str) -> Option<String> {
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(3),
        tokio_tungstenite::connect_async(ws_url),
    )
    .await
    .ok()?
    .ok()?;
    let req = serde_json::json!({
        "id": 1,
        "method": "Runtime.evaluate",
        "params": {
            "expression": expression,
            "returnByValue": true,
        }
    });
    ws.send(Message::Text(req.to_string().into())).await.ok()?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_millis(500), ws.next()).await
        else {
            break;
        };
        if let Message::Text(txt) = msg
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt)
            && v.get("id").and_then(|x| x.as_u64()) == Some(1)
        {
            return v
                .pointer("/result/result/value")
                .and_then(|x| x.as_str())
                .map(ToOwned::to_owned);
        }
    }
    None
}

/// Pipe-transport OOPIF eval: flatten-attach to the iframe target,
/// evaluate in that session, then detach. Mirrors
/// [`eval_in_oopif_target`] (the per-target-WebSocket form).
pub(crate) async fn eval_in_oopif_target_pipe(
    conn: &CdpConn,
    target_id: &str,
    expression: &str,
) -> Option<String> {
    let attach = tokio::time::timeout(
        Duration::from_secs(3),
        conn.call_browser(
            "Target.attachToTarget",
            serde_json::json!({ "targetId": target_id, "flatten": true }),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let sid = attach.get("sessionId")?.as_str()?;
    let res = tokio::time::timeout(
        Duration::from_secs(3),
        conn.call_in_session(
            sid,
            "Runtime.evaluate",
            serde_json::json!({ "expression": expression, "returnByValue": true }),
        ),
    )
    .await
    .ok()?;
    let _ = conn
        .call_browser(
            "Target.detachFromTarget",
            serde_json::json!({ "sessionId": sid }),
        )
        .await;
    let res = res.ok()?;
    res.pointer("/result/value")?
        .as_str()
        .map(ToOwned::to_owned)
}

/// Evaluate in an OOPIF target on whichever transport the session
/// uses: pipe attaches by target id (resolved from `target_id`, or
/// matched by `iframe_url` when only the URL is known), TCP
/// connects to the target's ws URL.
pub(crate) async fn eval_oopif_target_for(
    sess: &BrowserSession,
    target_id: Option<&str>,
    ws_url: Option<&str>,
    iframe_url: &str,
    expression: &str,
) -> Option<String> {
    if sess.pipe_transport {
        let tid = match target_id {
            Some(tid) => tid.to_owned(),
            None => {
                let targets = list_oopif_targets(&sess.conn, true, 0).await;
                targets
                    .iter()
                    .find(|(_, url, _)| {
                        url == iframe_url
                            || (!iframe_url.is_empty()
                                // FIXED (T50): was `&iframe_url[..len.min(40)]`
                                // — a 40-byte cut inside `♣`/`😀` panicked.
                                && url.starts_with(primecortex_types::text::truncate_bytes(
                                    iframe_url,
                                    40,
                                )))
                    })?
                    .0
                    .clone()
            }
        };
        eval_in_oopif_target_pipe(&sess.conn, &tid, expression).await
    } else {
        eval_in_oopif_target(ws_url?, expression).await
    }
}

/// Find the bounding rect `(left, top, width, height)` of an `<iframe>` in the main page
/// matching the OOPIF target URL so we can convert iframe-local coords to page viewport coords.
pub(crate) async fn find_iframe_viewport_offset(
    sess: &mut BrowserSession,
    iframe_url: &str,
) -> (f64, f64) {
    let url_json = serde_json::to_string(iframe_url).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        r#"(() => {{
          const target = {url_json};
          const frames = Array.from(document.querySelectorAll('iframe'));
          for (const f of frames) {{
            const src = f.src || f.getAttribute('src') || '';
            if (src && (src === target || target.startsWith(src.slice(0, 40)) || src.startsWith(target.slice(0, 40)))) {{
              const r = f.getBoundingClientRect();
              if (r.width > 10 && r.height > 10) return JSON.stringify({{x: r.left, y: r.top}});
            }}
          }}
          for (const f of frames) {{
            const r = f.getBoundingClientRect();
            const cs = getComputedStyle(f);
            if (r.width > 200 && r.height > 150 && (cs.position === 'fixed' || parseInt(cs.zIndex || '0', 10) > 100)) {{
              return JSON.stringify({{x: r.left, y: r.top}});
            }}
          }}
          return '';
        }})()"#
    );
    if let Some(raw) = eval_string(sess, &expr).await
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64())
    {
        return (x, y);
    }
    (0.0, 0.0)
}

/// Filter Chrome `Accessibility.getFullAXTree` nodes down to clickable/typable interactive refs.
#[must_use]
pub fn extract_interactive_ax_refs(nodes: &[serde_json::Value], max_refs: usize) -> Vec<AxRef> {
    const INTERACTIVE_ROLES: &[&str] = &[
        "button",
        "link",
        "textbox",
        "searchbox",
        "combobox",
        "checkbox",
        "radio",
        "switch",
        "tab",
        "menuitem",
        "option",
    ];
    let mut out = Vec::new();
    for node in nodes {
        if out.len() >= max_refs {
            break;
        }
        if node.get("ignored").and_then(|v| v.as_bool()) == Some(true) {
            continue;
        }
        let role = node
            .pointer("/role/value")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !INTERACTIVE_ROLES.contains(&role) {
            continue;
        }
        let Some(backend_node_id) = node.get("backendDOMNodeId").and_then(|v| v.as_i64()) else {
            continue;
        };
        let name = node
            .pointer("/name/value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect::<String>();
        let ref_id = format!("@e{}", out.len() + 1);
        out.push(AxRef {
            ref_id,
            role: role.to_owned(),
            name,
            backend_node_id,
        });
    }
    out
}
