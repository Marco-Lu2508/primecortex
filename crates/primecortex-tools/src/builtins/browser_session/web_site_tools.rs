//! Web-UI surface for WebMCP site tools (row B10) and history
//! recording from the shell (rows B1/B2): the address-bar
//! suggestions and the ⚙ button talk to these two endpoints.
use super::*;

/// JavaScript listing the page's WebMCP tools (spec: Draft
/// Community Group Report, 22 December 2026 — discovery via
/// `document.modelContext.getTools()`).
const LIST_JS: &str = "(() => { const mc = document.modelContext; if (!mc || typeof mc.getTools !== 'function') return Promise.resolve(JSON.stringify({tools: []})); return mc.getTools().then((tools) => JSON.stringify({tools: (tools || []).map((t) => ({name: t.name, title: t.title || '', description: t.description || '', inputSchema: t.inputSchema || null, outputSchema: t.outputSchema || null, origin: t.origin || location.origin, annotations: t.annotations || null}))})).catch((e) => JSON.stringify({tools: [], error: String(e && e.message || e)})); })()";

/// Run `expression` in the page the browser panel shows: the tab in front
/// in the desktop app, otherwise the tab of session `id`.
async fn eval_for_panel(id: &str, expression: &str) -> Result<String> {
    let value = if let Some(shell) = native_browser() {
        shell.eval_in_front(expression).await?
    } else {
        let arc = lookup_web_browser(id)?;
        let mut sess = arc.lock().await;
        let raw = sess
            .cdp(
                "Runtime.evaluate",
                serde_json::json!({ "expression": expression, "returnByValue": true, "awaitPromise": true }),
            )
            .await?;
        raw.pointer("/result/value").cloned().unwrap_or_default()
    };
    Ok(value.as_str().unwrap_or_default().to_owned())
}

/// `GET /api/browser/site-tools?id=<session>` — list site tools.
pub async fn web_browser_site_tools(id: &str) -> Result<serde_json::Value> {
    let val = eval_for_panel(id, LIST_JS).await?;
    let parsed: serde_json::Value =
        serde_json::from_str(&val).unwrap_or_else(|_| serde_json::json!({ "tools": [] }));
    Ok(serde_json::json!({
        "session": id,
        "tools": parsed["tools"],
        "untrusted_page_content": true,
    }))
}

/// Call one site tool by name with an arguments object.
pub async fn web_browser_site_tool_call(
    id: &str,
    name: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Value> {
    let expr = format!(
        "(() => {{ const mc = document.modelContext; const args = {args}; const name = {name_json}; return mc.getTools().then((tools) => {{ const tool = (tools || []).find((x) => x.name === name); if (!tool) return JSON.stringify({{error: 'tool not found'}}); return tool.execute(args).then((r) => JSON.stringify({{result: typeof r === 'string' ? r : String(r)}})).catch((e) => JSON.stringify({{error: String(e && e.message || e)}})); }}).catch((e) => JSON.stringify({{error: String(e && e.message || e)}})); }})()",
        args = serde_json::to_string(args).unwrap_or_else(|_| "{}".into()),
        name_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".into()),
    );
    let val = eval_for_panel(id, &expr).await?;
    let parsed: serde_json::Value =
        serde_json::from_str(&val).unwrap_or_else(|_| serde_json::json!({ "raw": val }));
    Ok(serde_json::json!({
        "session": id,
        "name": name,
        "untrusted_page_content": true,
        "result": parsed,
    }))
}

/// Annotation editor that runs in the page. A function expression that
/// takes `{ labels, nonce }`.
pub const ANNOTATE_IN_PAGE_JS: &str = include_str!("annotate_in_page.js");

async fn evaluate(sess: &mut BrowserSession, expression: &str) -> Result<serde_json::Value> {
    let raw = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({ "expression": expression, "returnByValue": true }),
        )
        .await?;
    Ok(raw.pointer("/result/value").cloned().unwrap_or_default())
}

/// Open the annotation editor in a session's tab, or close it.
pub async fn web_browser_annotate_toggle(
    id: &str,
    labels: &serde_json::Value,
) -> Result<serde_json::Value> {
    let arc = lookup_web_browser(id)?;
    let mut sess = arc.lock().await;
    let options = serde_json::json!({ "labels": labels });
    let script = format!("({})({options})", ANNOTATE_IN_PAGE_JS.trim());
    let state = evaluate(&mut sess, &script).await?;
    Ok(serde_json::json!({ "session": id, "state": state }))
}

/// What the open editor has: `open`, `closed`, or `saved` with the
/// annotation and a picture of the marked page.
pub async fn web_browser_annotate_result(id: &str) -> Result<serde_json::Value> {
    const LOOK: &str = "(() => { const r = window[Symbol.for('pc.annotate.result')]; \
        return r ? { state: 'saved', annotation: r } \
        : { state: window[Symbol.for('pc.annotate')] ? 'open' : 'closed' }; })()";
    const END: &str = "delete window[Symbol.for('pc.annotate.result')]; \
        window[Symbol.for('pc.annotate')]?.close()";
    let arc = lookup_web_browser(id)?;
    let mut sess = arc.lock().await;
    let mut result = evaluate(&mut sess, LOOK).await?;
    if result["state"] == "saved" {
        let shot = sess
            .cdp(
                "Page.captureScreenshot",
                serde_json::json!({ "format": "jpeg", "quality": 85 }),
            )
            .await?;
        result["jpeg"] = shot["data"].clone();
        evaluate(&mut sess, END).await?;
    }
    Ok(result)
}
