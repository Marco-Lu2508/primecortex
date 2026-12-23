//! Web-UI surface for WebMCP site tools (row B10) and history
//! recording from the shell (rows B1/B2): the address-bar
//! suggestions and the ⚙ button talk to these two endpoints.
use super::*;

/// JavaScript listing the page's WebMCP tools (spec: Draft
/// Community Group Report, 22 December 2026 — discovery via
/// `document.modelContext.getTools()`).
const LIST_JS: &str = "(() => { const mc = document.modelContext; if (!mc || typeof mc.getTools !== 'function') return Promise.resolve(JSON.stringify({tools: []})); return mc.getTools().then((tools) => JSON.stringify({tools: (tools || []).map((t) => ({name: t.name, title: t.title || '', description: t.description || '', inputSchema: t.inputSchema || null, outputSchema: t.outputSchema || null, origin: t.origin || location.origin, annotations: t.annotations || null}))})).catch((e) => JSON.stringify({tools: [], error: String(e && e.message || e)})); })()";

/// `GET /api/browser/site-tools?id=<session>` — list site tools.
pub async fn web_browser_site_tools(id: &str) -> Result<serde_json::Value> {
    let arc = lookup_web_browser(id)?;
    let mut sess = arc.lock().await;
    let raw = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({ "expression": LIST_JS, "returnByValue": true, "awaitPromise": true }),
        )
        .await?;
    let val = raw
        .pointer("/result/value")
        .and_then(|v| v.as_str())
        .unwrap_or("{\"tools\":[]}")
        .to_owned();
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
    let arc = lookup_web_browser(id)?;
    let mut sess = arc.lock().await;
    let expr = format!(
        "(() => {{ const mc = document.modelContext; const args = {args}; const name = {name_json}; return mc.getTools().then((tools) => {{ const tool = (tools || []).find((x) => x.name === name); if (!tool) return JSON.stringify({{error: 'tool not found'}}); return tool.execute(args).then((r) => JSON.stringify({{result: typeof r === 'string' ? r : String(r)}})).catch((e) => JSON.stringify({{error: String(e && e.message || e)}})); }}).catch((e) => JSON.stringify({{error: String(e && e.message || e)}})); }})()",
        args = serde_json::to_string(args).unwrap_or_else(|_| "{}".into()),
        name_json = serde_json::to_string(name).unwrap_or_else(|_| "\"\"".into()),
    );
    let raw = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
        )
        .await?;
    let val = raw
        .pointer("/result/value")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    let parsed: serde_json::Value =
        serde_json::from_str(&val).unwrap_or_else(|_| serde_json::json!({ "raw": val }));
    Ok(serde_json::json!({
        "session": id,
        "name": name,
        "untrusted_page_content": true,
        "result": parsed,
    }))
}

/// In-page annotation editor script (rows B7/B8), evaluated in the
/// tab through CDP so it paints ABOVE the native WebView2 stage.
/// DOM-construction only (no innerHTML with page data): Trusted
/// Types safe. Mirrors `web/ui/js/annotate.js`.
pub const ANNOTATE_IN_PAGE_JS: &str = include_str!("annotate_in_page.js");

/// Toggle annotation mode on a session's tab (row B7).
pub async fn web_browser_annotate_toggle(id: &str) -> Result<serde_json::Value> {
    let arc = lookup_web_browser(id)?;
    let mut sess = arc.lock().await;
    let raw = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({ "expression": ANNOTATE_IN_PAGE_JS, "returnByValue": true }),
        )
        .await?;
    let val = raw
        .pointer("/result/value")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    Ok(serde_json::json!({ "session": id, "state": val }))
}
