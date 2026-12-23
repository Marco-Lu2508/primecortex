//! PrimeCortex Computer/Browser Use Agent (`browser.cua`) — pure Rust over CDP.
//!
//! Features:
//! - Compact indented Accessibility Tree with stable numeric element IDs (`1`, `2`, `42`, ...)
//!   covering Main DOM, Shadow DOMs, and Out-Of-Process Cross-Origin `<iframe>` targets (OOPIFs).
//! - Token-efficient Accessibility Tree **diffing** (`+`, `~`, `Removed element IDs: ...`)
//!   plus focused element tracking (`The focused UI element is ...`), auto-resetting on URL changes.
//! - Batched human-like UI actions in a single tool call (`move`, `click`, `drag`, `type_text`,
//!   `paste`, `press_key`, `scroll`, `select_text`, `set_value`, `goto`, `back`, `forward`,
//!   `reload`, `new_tab`, `switch_tab`, `close_tab`, `list_tabs`, `dismiss_cookies`,
//!   `mark_handoff`, `wait`, `get_state`, `screenshot`), always gliding the visible Bezier mouse.

use super::browser_allowlist::resolve_browser_allowlist;
use super::browser_guard::{ActionGate, gate_click, not_executed_entries, strip_control_chars};
use super::path::{resolve_confined, resolve_confined_no_git};
use super::web_http::{guard_url_with_allowlist, parse_http_url};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::time::Duration;

use super::browser_session::{
    BrowserSession, attach_refs_by_name, build_page_digest, detect_captcha_challenge,
    eval_oopif_target_for, eval_string, find_iframe_viewport_offset, get_owned_session,
    guard_browse, handle_consent_banner, human_click_opts, human_drag, human_move_mouse,
    human_scroll_at, human_type, list_oopif_targets, lookup_web_browser, normalize_browser_args,
    normalize_object_keys, open_on_demand, resolve_browser_session_or_shared,
    web_browser_close_tab, web_browser_new_tab, web_browser_switch_tab, web_browser_tabs,
};

/// `yes` when the page shows a password field.
const HAS_PASSWORD_FIELD_JS: &str = "[...document.querySelectorAll('input[type=password]')]\
    .some((e) => e.offsetWidth > 0) ? 'yes' : 'no'";

/// Fast 64-bit FNV-1a hash used for visual screenshot change detection (<0.1ms per frame).
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// One interactive or semantic node in the compact Accessibility Tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxTreeNode {
    pub id: u32,
    pub depth: u8,
    pub role: String,
    pub name: String,
    pub value: String,
    pub focused: bool,
    pub settable: bool,
    /// Stable structural key used to preserve numeric IDs across diffs on the same page.
    pub stable_key: String,
    /// Backend DOM node ID (for main-frame / same-origin-frame nodes).
    pub backend_node_id: Option<i64>,
    /// For OOPIF cross-origin iframe nodes: CDP WS URL + iframe URL + cached viewport coords.
    pub oopif_ws_url: Option<String>,
    pub oopif_url: Option<String>,
    pub cached_xy: Option<(i32, i32)>,
}

/// Snapshot of a page's Accessibility Tree for diffing and numeric-ID targeting.
#[derive(Debug, Clone)]
pub struct AxTreeSnapshot {
    pub url: String,
    pub title: String,
    pub tab_label: String,
    pub next_id: u32,
    pub nodes: Vec<AxTreeNode>,
    pub by_id: HashMap<u32, AxTreeNode>,
    pub key_to_id: HashMap<String, u32>,
    pub focused_id: Option<u32>,
}

impl AxTreeSnapshot {
    /// Format one node as a compact indented AX line: `<tabs><id> <role> [(settable)] <name> [= value]`.
    #[must_use]
    pub fn format_node(n: &AxTreeNode) -> String {
        let indent = "\t".repeat(usize::from(n.depth.min(6)));
        let settable = if n.settable { " (settable)" } else { "" };
        let val = if n.value.is_empty() || n.value == n.name {
            String::new()
        } else {
            let trimmed: String = n.value.chars().take(80).collect();
            format!(" [value={trimmed:?}]")
        };
        if n.name.is_empty() {
            format!("{indent}{} {}{}{}", n.id, n.role, settable, val)
        } else {
            format!("{indent}{} {}{} {}{}", n.id, n.role, settable, n.name, val)
        }
    }

    /// Format the full Accessibility Tree (used on first observation, URL change, or `disable_diffing: true`).
    #[must_use]
    pub fn format_full(&self) -> String {
        let mut lines = Vec::with_capacity(self.nodes.len() + 3);
        lines.push(format!(
            "Browser tab: {}, Title: {:?}, URL: {:?}.",
            self.tab_label, self.title, self.url
        ));
        for n in &self.nodes {
            lines.push(Self::format_node(n));
        }
        if let Some(fid) = self.focused_id
            && let Some(fnod) = self.by_id.get(&fid)
        {
            lines.push(format!(
                "The focused UI element is {}",
                Self::format_node(fnod).trim_start_matches('\t')
            ));
        }
        lines.join("\n")
    }
}

/// Summarize sorted removed element IDs into compact ranges (e.g. `12-15, 22, 30-31`).
#[must_use]
pub fn format_removed_ranges(mut ids: Vec<u32>) -> String {
    if ids.is_empty() {
        return String::new();
    }
    ids.sort_unstable();
    ids.dedup();
    let mut parts = Vec::new();
    let mut start = ids[0];
    let mut prev = ids[0];
    for &id in &ids[1..] {
        if id == prev + 1 {
            prev = id;
        } else {
            if start == prev {
                parts.push(start.to_string());
            } else {
                parts.push(format!("{start}-{prev}"));
            }
            start = id;
            prev = id;
        }
    }
    if start == prev {
        parts.push(start.to_string());
    } else {
        parts.push(format!("{start}-{prev}"));
    }
    parts.join(", ")
}

/// Produce a compact diff between `prev` and `curr` AX snapshots.
/// Falls back to full tree when the URL changed or when `disable_diffing` is true.
#[must_use]
pub fn diff_ax_snapshots(
    prev: Option<&AxTreeSnapshot>,
    curr: &AxTreeSnapshot,
    disable_diffing: bool,
) -> String {
    let Some(prev) = prev else {
        return curr.format_full();
    };
    if disable_diffing || prev.url != curr.url {
        return curr.format_full();
    }

    let mut removed = Vec::new();
    for &old_id in prev.by_id.keys() {
        if !curr.by_id.contains_key(&old_id) {
            removed.push(old_id);
        }
    }

    let mut changed_lines = Vec::new();
    for n in &curr.nodes {
        match prev.by_id.get(&n.id) {
            None => changed_lines.push(format!("+\t{}", AxTreeSnapshot::format_node(n))),
            Some(old) => {
                if old.role != n.role || old.name != n.name || old.value != n.value {
                    changed_lines.push(format!("~\t{}", AxTreeSnapshot::format_node(n)));
                }
            }
        }
    }

    let mut out = Vec::new();
    out.push(format!(
        "Browser tab: {}, Title: {:?}, URL: {:?}.",
        curr.tab_label, curr.title, curr.url
    ));
    if removed.is_empty() && changed_lines.is_empty() {
        out.push("There has been no change in the accessibility tree.".to_owned());
    } else {
        out.push(
            "The following is a diff from the previous accessibility tree with ~ and + representing changed and added elements, respectively. Removed elements are summarized by ID range."
                .to_owned(),
        );
        if !removed.is_empty() {
            out.push(format!(
                "Removed element IDs: {}",
                format_removed_ranges(removed)
            ));
        }
        out.extend(changed_lines);
    }
    if let Some(fid) = curr.focused_id
        && let Some(fnod) = curr.by_id.get(&fid)
    {
        out.push(format!(
            "The focused UI element is {}",
            AxTreeSnapshot::format_node(fnod).trim_start_matches('\t')
        ));
    }
    out.join("\n")
}

/// Map Chromium Accessibility role names to concise, model-friendly roles.
fn normalize_ax_role(raw: &str) -> Option<(&'static str, bool)> {
    match raw.to_ascii_lowercase().as_str() {
        "button" => Some(("button", false)),
        "link" => Some(("link", false)),
        "textbox" | "textarea" => Some(("text entry area", true)),
        "searchbox" => Some(("search box", true)),
        "combobox" => Some(("combobox", true)),
        "checkbox" => Some(("checkbox", false)),
        "radio" => Some(("radio", false)),
        "switch" => Some(("switch", false)),
        "tab" => Some(("tab", false)),
        "menuitem" | "menuitemcheckbox" | "menuitemradio" => Some(("menuitem", false)),
        "option" => Some(("option", false)),
        "slider" => Some(("slider", true)),
        "spinbutton" => Some(("spinbutton", true)),
        "heading" => Some(("heading", false)),
        "dialog" | "alertdialog" => Some(("dialog", false)),
        "statictext" => Some(("text", false)),
        "img" | "image" => Some(("image", false)),
        _ => None,
    }
}

/// Build a fresh compact AX-Tree snapshot covering Main DOM, Shadow DOMs, Same-Origin frames,
/// AND Out-Of-Process Cross-Origin `<iframe>` targets (OOPIFs like Sourcepoint consent overlays).
pub async fn build_ax_snapshot(sess: &mut BrowserSession, max_nodes: usize) -> AxTreeSnapshot {
    let url = eval_string(sess, "location.href").await.unwrap_or_default();
    let title = eval_string(sess, "document.title")
        .await
        .unwrap_or_default();

    let prev = sess.last_ax_snapshot.as_ref().filter(|p| p.url == url);
    let mut next_id: u32 = prev.map_or(1, |p| p.next_id);
    let prev_keys: HashMap<String, u32> = prev.map(|p| p.key_to_id.clone()).unwrap_or_default();

    let mut nodes: Vec<AxTreeNode> = Vec::new();
    let mut by_id: HashMap<u32, AxTreeNode> = HashMap::new();
    let mut key_to_id: HashMap<String, u32> = HashMap::new();
    let mut used_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut focused_id: Option<u32> = None;
    let mut key_counts: HashMap<String, u32> = HashMap::new();

    let mut alloc_id = |base_key: String| -> (u32, String) {
        let occ = key_counts.entry(base_key.clone()).or_insert(0);
        *occ += 1;
        let full_key = format!("{base_key}#{occ}");
        let id = if let Some(&old) = prev_keys.get(&full_key)
            && !used_ids.contains(&old)
        {
            old
        } else {
            let id = next_id;
            next_id += 1;
            id
        };
        used_ids.insert(id);
        (id, full_key)
    };

    // 1. Main frame Accessibility Tree (includes Shadow DOMs automatically in Chromium!).
    if let Ok(ax) = sess
        .cdp("Accessibility.getFullAXTree", serde_json::json!({}))
        .await
        && let Some(raw_nodes) = ax.get("nodes").and_then(|v| v.as_array())
    {
        // Build parent->depth map for clean visual indentation.
        let mut parent_map: HashMap<String, String> = HashMap::new();
        for rn in raw_nodes {
            if let (Some(nid), Some(pid)) = (
                rn.get("nodeId").and_then(|v| v.as_str()),
                rn.get("parentId").and_then(|v| v.as_str()),
            ) {
                parent_map.insert(nid.to_owned(), pid.to_owned());
            }
        }
        let mut text_budget: usize = 60;
        for rn in raw_nodes {
            if nodes.len() >= max_nodes {
                break;
            }
            if rn.get("ignored").and_then(|v| v.as_bool()) == Some(true) {
                continue;
            }
            let raw_role = rn
                .pointer("/role/value")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let Some((role, settable)) = normalize_ax_role(raw_role) else {
                continue;
            };
            let name = rn
                .pointer("/name/value")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let value = rn
                .pointer("/value/value")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim()
                .to_owned();
            let backend_node_id = rn.get("backendDOMNodeId").and_then(|v| v.as_i64());

            // Keep all interactive controls; keep headings/dialogs and concise text lines within budget.
            if role == "text" {
                if name.len() < 2 || text_budget == 0 {
                    continue;
                }
                text_budget -= 1;
            } else if (role == "image" || backend_node_id.is_none()) && name.is_empty() {
                continue;
            }

            let focused = rn
                .get("properties")
                .and_then(|v| v.as_array())
                .is_some_and(|props| {
                    props.iter().any(|p| {
                        p.get("name").and_then(|v| v.as_str()) == Some("focused")
                            && p.pointer("/value/value").and_then(|v| v.as_bool()) == Some(true)
                    })
                });
            // Capture checked / expanded / disabled / required state markers in AX output.
            let mut state_suffix = String::new();
            if let Some(props) = rn.get("properties").and_then(|v| v.as_array()) {
                for p in props {
                    match p.get("name").and_then(|v| v.as_str()) {
                        Some("checked") => {
                            let val = p.pointer("/value/value");
                            if val.and_then(|v| v.as_str()) == Some("true")
                                || val.and_then(|v| v.as_bool()) == Some(true)
                            {
                                state_suffix.push_str(" (checked)");
                            } else if val.and_then(|v| v.as_str()) == Some("false")
                                || val.and_then(|v| v.as_bool()) == Some(false)
                            {
                                state_suffix.push_str(" (unchecked)");
                            }
                        }
                        Some("expanded")
                            if p.pointer("/value/value").and_then(|v| v.as_bool())
                                == Some(false) =>
                        {
                            state_suffix.push_str(" (collapsed)");
                        }
                        Some("disabled")
                            if p.pointer("/value/value").and_then(|v| v.as_bool())
                                == Some(true) =>
                        {
                            state_suffix.push_str(" (disabled)");
                        }
                        Some("required")
                            if p.pointer("/value/value").and_then(|v| v.as_bool())
                                == Some(true) =>
                        {
                            state_suffix.push_str(" (required)");
                        }
                        _ => {}
                    }
                }
            }

            // Compute compact depth (0..=4) by walking ancestor chain.
            let mut raw_depth = 0u8;
            if let Some(mut cur) = rn.get("nodeId").and_then(|v| v.as_str()).map(str::to_owned) {
                while let Some(p) = parent_map.get(&cur) {
                    raw_depth = raw_depth.saturating_add(1);
                    if raw_depth >= 12 {
                        break;
                    }
                    cur = p.clone();
                }
            }
            let depth = (raw_depth / 3).min(4);

            let name_short: String = format!(
                "{}{}",
                name.chars().take(120).collect::<String>(),
                state_suffix
            );
            let base_key = if let Some(bid) = backend_node_id {
                format!("m:{bid}:{role}")
            } else {
                format!("m:{role}:{name_short}")
            };
            let (id, stable_key) = alloc_id(base_key);
            if focused {
                focused_id = Some(id);
            }
            let node = AxTreeNode {
                id,
                depth,
                role: role.to_owned(),
                name: name_short,
                value,
                focused,
                settable,
                stable_key: stable_key.clone(),
                backend_node_id,
                oopif_ws_url: None,
                oopif_url: None,
                cached_xy: None,
            };
            key_to_id.insert(stable_key, id);
            by_id.insert(id, node.clone());
            nodes.push(node);
        }
    }

    // 1b. DOM visible-input sanity pass (generic across ALL websites — fixes formula/rich-text
    // pages that hide a 1x1px proxy <input> inside the AX tree while the real visible <input>
    // sits at a different coordinate or lacks an accessible name):
    // - Detect real visible inputs (`width >= 10 && height >= 10`) and ensure every one is present
    //   with its direct viewport `(x, y)` so the agent hits the real field on the first try.
    // - Prune tiny (`<= 3px`) hidden proxy `text entry area` AX nodes when real visible inputs exist.
    const DOM_INPUT_AUDIT_JS: &str = r#"(() => {
      const visible = [];
      let tinyProxyCount = 0;
      const sels = 'input:not([type=hidden]):not([type=button]):not([type=submit]):not([type=checkbox]):not([type=radio]), textarea, [contenteditable="true"]';
      for (const el of document.querySelectorAll(sels)) {
        const cs = getComputedStyle(el);
        if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) < 0.05) continue;
        const r = el.getBoundingClientRect();
        if (r.width <= 3 || r.height <= 3) {
          tinyProxyCount++;
          continue;
        }
        if (r.width < 10 || r.height < 10) continue;
        if (r.bottom < 0 || r.top > window.innerHeight || r.right < 0 || r.left > window.innerWidth) continue;
        const label = (el.getAttribute('aria-label') || el.placeholder || el.id || el.name || '').trim().slice(0, 80);
        visible.push({
          id: el.id || '',
          label,
          val: ((el.value !== undefined ? el.value : el.innerText) || '').toString().trim().slice(0, 80),
          focused: document.activeElement === el,
          x: Math.round(r.left + r.width / 2),
          y: Math.round(r.top + r.height / 2),
        });
      }
      return JSON.stringify({ visible: visible.slice(0, 20), tinyProxyCount });
    })()"#;
    if let Ok(eval_res) = sess
        .cdp(
            "Runtime.evaluate",
            serde_json::json!({ "expression": DOM_INPUT_AUDIT_JS, "returnByValue": true }),
        )
        .await
        && let Some(raw) = eval_res.pointer("/result/value").and_then(|v| v.as_str())
        && let Ok(audit) = serde_json::from_str::<serde_json::Value>(raw)
    {
        let visible_inputs = audit["visible"].as_array().cloned().unwrap_or_default();
        let tiny_proxies = audit["tinyProxyCount"].as_u64().unwrap_or(0);
        if tiny_proxies > 0 && !visible_inputs.is_empty() {
            // Check backendDOMNodeId box sizes of nameless text entry areas and drop <=3px proxies.
            let mut drop_ids = std::collections::HashSet::new();
            for n in &nodes {
                if n.role == "text entry area"
                    && n.name.is_empty()
                    && let Some(bid) = n.backend_node_id
                    && let Ok(bm) = sess
                        .cdp(
                            "DOM.getBoxModel",
                            serde_json::json!({ "backendNodeId": bid }),
                        )
                        .await
                    && let Some(content) = bm.pointer("/model/content").and_then(|v| v.as_array())
                    && content.len() >= 6
                {
                    let w = (content[2].as_f64().unwrap_or(0.0)
                        - content[0].as_f64().unwrap_or(0.0))
                    .abs();
                    let h = (content[5].as_f64().unwrap_or(0.0)
                        - content[1].as_f64().unwrap_or(0.0))
                    .abs();
                    if w <= 3.0 || h <= 3.0 {
                        drop_ids.insert(n.id);
                    }
                }
            }
            if !drop_ids.is_empty() {
                nodes.retain(|n| !drop_ids.contains(&n.id));
                for id in &drop_ids {
                    by_id.remove(id);
                }
            }
        }
        // Ensure every real visible input is represented in the AX tree (with direct cached_xy).
        for inp in visible_inputs {
            if nodes.len() >= max_nodes {
                break;
            }
            let x = inp["x"].as_i64().unwrap_or(0) as i32;
            let y = inp["y"].as_i64().unwrap_or(0) as i32;
            let dom_id = inp["id"].as_str().unwrap_or("");
            let label = inp["label"].as_str().unwrap_or("");
            let val = inp["val"].as_str().unwrap_or("").to_owned();
            let is_focused = inp["focused"].as_bool().unwrap_or(false);
            let already_present = nodes.iter().any(|n| {
                n.role == "text entry area"
                    && ((!label.is_empty() && n.name.contains(label))
                        || (!dom_id.is_empty() && n.name.contains(dom_id))
                        || n.cached_xy
                            .is_some_and(|(cx, cy)| (cx - x).abs() <= 14 && (cy - y).abs() <= 14))
            });
            if !already_present {
                let display_name = if !dom_id.is_empty() && dom_id != label {
                    if label.is_empty() {
                        format!("#{dom_id}")
                    } else {
                        format!("{label} (#{dom_id})")
                    }
                } else if !label.is_empty() {
                    label.to_owned()
                } else {
                    format!("input@{x},{y}")
                };
                let base_key = format!("dom-input:{dom_id}:{x}:{y}");
                let (id, stable_key) = alloc_id(base_key);
                if is_focused {
                    focused_id = Some(id);
                }
                let node = AxTreeNode {
                    id,
                    depth: 1,
                    role: "text entry area".to_owned(),
                    name: display_name,
                    value: val,
                    focused: is_focused,
                    settable: true,
                    stable_key: stable_key.clone(),
                    backend_node_id: None,
                    oopif_ws_url: None,
                    oopif_url: None,
                    cached_xy: Some((x, y)),
                };
                key_to_id.insert(stable_key, id);
                by_id.insert(id, node.clone());
                nodes.push(node);
            }
        }
    }

    // 2. Out-Of-Process Cross-Origin <iframe> targets (OOPIFs — e.g. Sourcepoint/Quantcast CMPs,
    // embedded login/support/checkout widgets) so the agent sees AND can click their controls by ID!
    let oopif_targets = list_oopif_targets(&sess.conn, sess.pipe_transport, sess.debug_port).await;
    if nodes.len() < max_nodes && !oopif_targets.is_empty() {
        const OOPIF_CONTROLS_JS: &str = r#"(() => {
          const out = [];
          const roots = [document];
          const seen = new Set();
          while (roots.length && out.length < 30) {
            const root = roots.shift();
            if (!root || seen.has(root)) continue;
            seen.add(root);
            for (const el of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {
              if (el.shadowRoot) roots.push(el.shadowRoot);
              const tag = (el.tagName || '').toUpperCase();
              const roleAttr = (el.getAttribute && el.getAttribute('role')) || '';
              let role = null;
              let settable = false;
              if (tag === 'BUTTON' || roleAttr === 'button') role = 'button';
              else if (tag === 'A' && el.href) role = 'link';
              else if (tag === 'TEXTAREA' || (tag === 'INPUT' && !['hidden','button','submit','checkbox','radio'].includes(el.type))) { role = 'text entry area'; settable = true; }
              else if (tag === 'H1' || tag === 'H2' || tag === 'H3') role = 'heading';
              if (!role) continue;
              const cs = getComputedStyle(el);
              if (cs.visibility === 'hidden' || cs.display === 'none' || parseFloat(cs.opacity) < 0.1) continue;
              const r = el.getBoundingClientRect();
              if (r.width < 12 || r.height < 12) continue;
              const txt = ((el.innerText || el.textContent || el.getAttribute?.('aria-label') || el.placeholder || '') + '').trim().replace(/\s+/g, ' ').slice(0, 100);
              if (!txt && !settable) continue;
              out.push({
                role,
                name: txt,
                value: (el.value || '').toString().slice(0, 80),
                settable,
                x: Math.round(r.left + r.width / 2),
                y: Math.round(r.top + r.height / 2)
              });
              if (out.length >= 30) break;
            }
          }
          return JSON.stringify(out);
        })()"#;

        for (target_id, iframe_url, ws_url) in oopif_targets.into_iter().take(4) {
            if iframe_url.is_empty() || iframe_url == "about:blank" {
                continue;
            }
            let Some(raw) = eval_oopif_target_for(
                sess,
                Some(&target_id),
                Some(&ws_url),
                &iframe_url,
                OOPIF_CONTROLS_JS,
            )
            .await
            else {
                continue;
            };
            let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
                continue;
            };
            if items.is_empty() {
                continue;
            }
            let (ox, oy) = find_iframe_viewport_offset(sess, &iframe_url).await;
            for item in items {
                if nodes.len() >= max_nodes {
                    break;
                }
                let role = item["role"].as_str().unwrap_or("button").to_owned();
                let name = item["name"].as_str().unwrap_or_default().to_owned();
                let value = item["value"].as_str().unwrap_or_default().to_owned();
                let settable = item["settable"].as_bool().unwrap_or(false);
                let lx = item["x"].as_f64().unwrap_or(0.0);
                let ly = item["y"].as_f64().unwrap_or(0.0);
                let abs_x = (ox + lx).clamp(4.0, f64::from(sess.width) - 4.0) as i32;
                let abs_y = (oy + ly).clamp(4.0, f64::from(sess.height) - 4.0) as i32;
                let base_key = format!(
                    "if:{}:{role}:{name}",
                    // FIXED (T50): was `&iframe_url[..len.min(48)]` — a
                    // 48-byte cut inside `♣`/`😀` panicked.
                    primecortex_types::text::truncate_bytes(&iframe_url, 48)
                );
                let (id, stable_key) = alloc_id(base_key);
                let node = AxTreeNode {
                    id,
                    depth: 1,
                    role,
                    name,
                    value,
                    focused: false,
                    settable,
                    stable_key: stable_key.clone(),
                    backend_node_id: None,
                    oopif_ws_url: Some(ws_url.to_owned()),
                    oopif_url: Some(iframe_url.to_owned()),
                    cached_xy: Some((abs_x, abs_y)),
                };
                key_to_id.insert(stable_key, id);
                by_id.insert(id, node.clone());
                nodes.push(node);
            }
        }
    }

    let tab_label = if sess.active_target_id.is_empty() {
        "1".to_owned()
    } else {
        sess.active_target_id.chars().take(8).collect::<String>()
    };

    AxTreeSnapshot {
        url,
        title,
        tab_label,
        next_id,
        nodes,
        by_id,
        key_to_id,
        focused_id,
    }
}

/// Resolve a target (`42` element ID, `[x, y]` viewport coords, CSS selector,
/// or visible element text) into `(x, y, label)`.
async fn resolve_cua_target(
    sess: &mut BrowserSession,
    target: &serde_json::Value,
) -> Result<(f64, f64, String)> {
    // 1. Numeric element index from AX tree (e.g. `42`)
    if let Some(id_u64) = target.as_u64() {
        let id = u32::try_from(id_u64).unwrap_or(0);
        let Some(node) = sess
            .last_ax_snapshot
            .as_ref()
            .and_then(|s| s.by_id.get(&id))
            .cloned()
        else {
            // AX element IDs are 1-based; if the caller passed a numeric keycap label like `0`
            // (e.g. an on-screen keypad button "0"), fall back to visible text resolution before failing.
            let text_fallback = id.to_string();
            if let Ok(found) = resolve_dom_string_target(sess, &text_fallback).await {
                return Ok(found);
            }
            return Err(PrimeCortexError::NotFound(format!(
                "unknown AX element index {id}; call get_state first"
            )));
        };
        let label = if node.name.is_empty() {
            node.role.clone()
        } else {
            node.name.clone()
        };
        if let Some(bid) = node.backend_node_id {
            let _ = sess
                .cdp(
                    "DOM.scrollIntoViewIfNeeded",
                    serde_json::json!({ "backendNodeId": bid }),
                )
                .await;
            if let Ok(bm) = sess
                .cdp(
                    "DOM.getBoxModel",
                    serde_json::json!({ "backendNodeId": bid }),
                )
                .await
                && let Some(c) = bm.pointer("/model/content").and_then(|v| v.as_array())
                && c.len() >= 8
            {
                let x = (c[0].as_f64().unwrap_or(0.0) + c[4].as_f64().unwrap_or(0.0)) / 2.0;
                let y = (c[1].as_f64().unwrap_or(0.0) + c[5].as_f64().unwrap_or(0.0)) / 2.0;
                return Ok((x, y, label));
            }
            // Stale backendNodeId (page re-rendered / auto-advanced): fall back to live DOM text lookup by AX name.
            if !node.name.trim().is_empty()
                && let Ok(found) = resolve_dom_string_target(sess, node.name.trim()).await
            {
                return Ok(found);
            }
            return Err(PrimeCortexError::NotFound(format!(
                "element {id} ({label}) is no longer in the DOM (the page likely updated or auto-advanced); inspect the fresh AX state before clicking again"
            )));
        }
        if let Some((cx, cy)) = node.cached_xy {
            // Re-scroll the OOPIF element into view if needed and return its viewport coords.
            if let Some(ref ws_url) = node.oopif_ws_url {
                let want = serde_json::to_string(&node.name).unwrap_or_else(|_| "\"\"".into());
                let recheck = format!(
                    r#"(() => {{
                      const want = {want}.trim().toLowerCase();
                      const roots = [document];
                      while (roots.length) {{
                        const r = roots.shift();
                        for (const el of (r.querySelectorAll ? r.querySelectorAll('*') : [])) {{
                          if (el.shadowRoot) roots.push(el.shadowRoot);
                          const t = ((el.innerText||el.textContent||el.getAttribute?.('aria-label')||'')+'').trim().replace(/\s+/g,' ').toLowerCase();
                          if (t === want) {{
                            el.scrollIntoView({{block:'center',behavior:'instant'}});
                            const b = el.getBoundingClientRect();
                            if (b.width > 8 && b.height > 8) return JSON.stringify({{x:b.left+b.width/2,y:b.top+b.height/2}});
                          }}
                        }}
                      }}
                      return '';
                    }})()"#
                );
                if let Some(raw) = eval_oopif_target_for(
                    sess,
                    None,
                    Some(ws_url.as_str()),
                    node.oopif_url.as_deref().unwrap_or_default(),
                    &recheck,
                )
                .await
                    && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
                    && let (Some(lx), Some(ly)) = (v["x"].as_f64(), v["y"].as_f64())
                {
                    let (ox, oy) = find_iframe_viewport_offset(
                        sess,
                        node.oopif_url.as_deref().unwrap_or_default(),
                    )
                    .await;
                    return Ok((
                        (ox + lx).clamp(4.0, f64::from(sess.width) - 4.0),
                        (oy + ly).clamp(4.0, f64::from(sess.height) - 4.0),
                        label,
                    ));
                }
            }
            return Ok((f64::from(cx), f64::from(cy), label));
        }
        return Err(PrimeCortexError::Tool(format!(
            "element {id} ({label}) has no clickable coordinates"
        )));
    }

    // 2. Coordinate tuple `[x, y]`: look up the element label at the
    // point first (TOOLS-5) — a bare "[x, y]" label never matches the
    // irreversible-action patterns, so gating on it alone let
    // coordinate clicks on Delete/Pay skip confirmation entirely.
    if let Some(arr) = target.as_array()
        && arr.len() == 2
        && let (Some(x), Some(y)) = (arr[0].as_f64(), arr[1].as_f64())
    {
        let cx = x.clamp(0.0, f64::from(sess.width));
        let cy = y.clamp(0.0, f64::from(sess.height));
        let label = label_at_point(sess, cx, cy).await;
        let label = if label.trim().is_empty() {
            format!("[{}, {}]", x.round() as i64, y.round() as i64)
        } else {
            label
        };
        return Ok((cx, cy, label));
    }

    // 3. String: numeric string ("42"), CSS selector, or visible clickable text (buttons, links, cards, labels, divs, spans)
    if let Some(s) = target.as_str() {
        if let Ok(num) = s.trim().parse::<u64>() {
            return Box::pin(resolve_cua_target(sess, &serde_json::json!(num))).await;
        }
        return resolve_dom_string_target(sess, s).await;
    }

    Err(PrimeCortexError::InvalidInput(
        "target must be an AX element index (integer), [x, y] coordinate pair, or CSS/text string"
            .into(),
    ))
}

/// Accessible label of the element at viewport point `(x, y)`
/// (its closest button/link/input/label ancestor's label, else the
/// element's own), for the irreversible-action gate (TOOLS-5).
/// Empty when nothing labelled sits at the point.
async fn label_at_point(sess: &mut BrowserSession, x: f64, y: f64) -> String {
    let expr = format!(
        r#"(() => {{
          const el = document.elementFromPoint({x}, {y});
          if (!el) return '';
          const t = el.closest('button,a,input,select,textarea,label,[role="button"],[role="link"],[role="checkbox"],[role="radio"],[role="switch"]') || el;
          return ((t.getAttribute?.('aria-label') || t.innerText || t.textContent || t.value || t.placeholder || t.title || '') + '').replace(/\s+/g, ' ').trim().slice(0, 260);
        }})()"#
    );
    eval_string(sess, &expr).await.unwrap_or_default()
}

/// Sensitive-click decision (row B6): gated labels ask the person
/// inline; a confirm proceeds this once, a decline halts like the
/// old gate. `confirmed` carries labels already confirmed in this
/// batch call so repeats do not re-prompt.
async fn sensitive_ok(
    confirmed: &std::collections::HashSet<String>,
    session_id: &str,
    label: &str,
) -> bool {
    if gate_click(label) != ActionGate::NeedsConfirmation {
        return true;
    }
    if confirmed.contains(label) {
        return true;
    }
    crate::builtins::browser_perm::confirm_sensitive(session_id, label).await
}

/// Click a resolved target to focus it, honouring the
/// irreversible-action gate (TOOLS-5): every click the executor
/// performs goes through [`gate_click`], not only `type: "click"`.
/// Returns `false` without clicking when the label needs
/// confirmation (the caller then halts the batch like `click`).
async fn gated_focus_click(
    sess: &mut BrowserSession,
    x: f64,
    y: f64,
    lbl: &str,
    dur_ms: u64,
    session_id: &str,
    confirmed: &std::collections::HashSet<String>,
) -> Result<bool> {
    if !sensitive_ok(confirmed, session_id, lbl).await {
        return Ok(false);
    }
    human_click_opts(sess, x, y, lbl, "left", 1, dur_ms, 0).await?;
    Ok(true)
}

/// Resolve a CSS selector or visible text string across Main DOM + Shadow DOMs
/// (matching buttons, links, labels, radio/checkbox cards, and leaf divs/spans).
async fn resolve_dom_string_target(
    sess: &mut BrowserSession,
    s: &str,
) -> Result<(f64, f64, String)> {
    let selector_json = serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into());
    let expr = format!(
        r#"(() => {{
          const q = {selector_json};
          const norm = (x) => ((x || '') + '').replace(/\s+/g, ' ').trim().toLowerCase();
          const vis = (n) => {{
            const r = n.getBoundingClientRect();
            if (r.width < 4 || r.height < 4) return false;
            const st = getComputedStyle(n);
            return st.visibility !== 'hidden' && st.display !== 'none' && parseFloat(st.opacity || '1') > 0.05;
          }};
          const roots = [document];
          const seen = new Set();
          let el = null;
          // 1. Try CSS selector only when q looks like a selector (contains #, ., [, >, :)
          if (/[#.\[\]>:=]/.test(q) && !/^text:/i.test(q)) {{
            while (roots.length && !el) {{
              const root = roots.shift();
              if (!root || seen.has(root)) continue;
              seen.add(root);
              try {{ const cand = root.querySelector(q); if (cand && vis(cand)) {{ el = cand; break; }} }} catch (_) {{}}
              for (const n of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {{
                if (n.shadowRoot) roots.push(n.shadowRoot);
              }}
            }}
          }}
          // 2. Deep visible text match across all clickable & leaf elements (buttons, links, labels, answer cards, divs, spans)
          if (!el) {{
            const want = norm(q.replace(/^text:/i, ''));
            const roots2 = [document];
            const seen2 = new Set();
            let best = null;
            let bestScore = -1;
            const interactiveTags = new Set(['BUTTON', 'A', 'LABEL', 'INPUT', 'SELECT', 'OPTION', 'SUMMARY']);
            const interactiveRoles = new Set(['button', 'link', 'option', 'radio', 'checkbox', 'menuitem', 'tab', 'switch']);
            while (roots2.length) {{
              const root = roots2.shift();
              if (!root || seen2.has(root)) continue;
              seen2.add(root);
              for (const n of (root.querySelectorAll ? root.querySelectorAll('*') : [])) {{
                if (n.shadowRoot) roots2.push(n.shadowRoot);
                const tag = (n.tagName || '').toUpperCase();
                if (tag === 'SCRIPT' || tag === 'STYLE' || tag === 'NOSCRIPT' || tag === 'HTML' || tag === 'BODY') continue;
                if (!vis(n)) continue;
                const txt = norm(n.innerText || n.textContent || n.getAttribute?.('aria-label') || n.getAttribute?.('title'));
                if (!txt || txt.length > 260) continue;
                const exact = txt === want;
                const sub = !exact && want.length >= 3 && txt.includes(want);
                if (!exact && !sub) continue;
                const role = (n.getAttribute?.('role') || '').toLowerCase();
                const isInteractive = interactiveTags.has(tag) || interactiveRoles.has(role) || getComputedStyle(n).cursor === 'pointer' || typeof n.onclick === 'function';
                const r = n.getBoundingClientRect();
                const area = Math.max(1, r.width * r.height);
                // Prefer exact match, interactive elements, and smaller/tighter leaf containers
                let score = (exact ? 1000 : 300) + (isInteractive ? 200 : 0) - Math.min(180, Math.log10(area) * 25) - Math.min(100, (txt.length - want.length));
                if (score > bestScore) {{
                  bestScore = score;
                  best = n;
                }}
              }}
            }}
            el = best;
          }}
          if (!el) return '';
          el.scrollIntoView({{block:'center',behavior:'instant'}});
          const r = el.getBoundingClientRect();
          return JSON.stringify({{x:r.left+r.width/2,y:r.top+r.height/2,label:(el.innerText||el.getAttribute('aria-label')||el.placeholder||q).replace(/\s+/g,' ').trim().slice(0,260)}});
        }})()"#
    );
    if let Some(raw) = eval_string(sess, &expr).await
        && !raw.is_empty()
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
        && let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64())
    {
        let lbl = v["label"].as_str().unwrap_or(s).to_owned();
        return Ok((x, y, lbl));
    }
    Err(PrimeCortexError::NotFound(format!(
        "target {s:?} did not match any visible element"
    )))
}

/// Parsed keyboard event descriptor supporting standard / xdotool syntax (`"Return"`, `"ctrl+a"`, `"super+c"`, `"Up"`, `"Tab"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeyCombo {
    pub key: String,
    pub code: String,
    pub vk: i64,
    pub modifiers: i64, // CDP bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8
    pub text: Option<String>,
}

/// Parse a key or modifier combo into CDP `Input.dispatchKeyEvent` parameters.
#[must_use]
pub fn parse_key_combo(spec: &str) -> ParsedKeyCombo {
    let mut modifiers = 0i64;
    let mut main_key = spec.trim();
    if spec.contains('+') && spec.len() > 1 {
        let parts: Vec<&str> = spec.split('+').map(str::trim).collect();
        for &m in &parts[..parts.len() - 1] {
            match m.to_ascii_lowercase().as_str() {
                "alt" | "option" => modifiers |= 1,
                "ctrl" | "control" => modifiers |= 2,
                "meta" | "super" | "cmd" | "command" => modifiers |= 4,
                "shift" => modifiers |= 8,
                _ => {}
            }
        }
        main_key = parts[parts.len() - 1];
    }

    let (key, code, vk, text) = match main_key.to_ascii_lowercase().as_str() {
        "return" | "enter" => (
            "Enter".to_owned(),
            "Enter".to_owned(),
            13,
            Some("\r".to_owned()),
        ),
        "tab" => ("Tab".to_owned(), "Tab".to_owned(), 9, None),
        "escape" | "esc" => ("Escape".to_owned(), "Escape".to_owned(), 27, None),
        "backspace" => ("Backspace".to_owned(), "Backspace".to_owned(), 8, None),
        "delete" | "del" => ("Delete".to_owned(), "Delete".to_owned(), 46, None),
        "space" | " " => (" ".to_owned(), "Space".to_owned(), 32, Some(" ".to_owned())),
        "up" | "arrowup" => ("ArrowUp".to_owned(), "ArrowUp".to_owned(), 38, None),
        "down" | "arrowdown" => ("ArrowDown".to_owned(), "ArrowDown".to_owned(), 40, None),
        "left" | "arrowleft" => ("ArrowLeft".to_owned(), "ArrowLeft".to_owned(), 37, None),
        "right" | "arrowright" => ("ArrowRight".to_owned(), "ArrowRight".to_owned(), 39, None),
        "home" => ("Home".to_owned(), "Home".to_owned(), 36, None),
        "end" => ("End".to_owned(), "End".to_owned(), 35, None),
        "pageup" | "prior" => ("PageUp".to_owned(), "PageUp".to_owned(), 33, None),
        "pagedown" | "next" => ("PageDown".to_owned(), "PageDown".to_owned(), 34, None),
        other => {
            if other.len() == 1 {
                let ch = main_key.chars().next().unwrap_or('a');
                let upper = ch.to_ascii_uppercase();
                let code = if ch.is_ascii_alphabetic() {
                    format!("Key{upper}")
                } else if ch.is_ascii_digit() {
                    format!("Digit{ch}")
                } else {
                    String::new()
                };
                let vk = i64::from(upper as u32);
                let txt = if modifiers == 0 || modifiers == 8 {
                    Some(ch.to_string())
                } else {
                    None
                };
                (ch.to_string(), code, vk, txt)
            } else {
                (main_key.to_owned(), main_key.to_owned(), 0, None)
            }
        }
    };

    ParsedKeyCombo {
        key,
        code,
        vk,
        modifiers,
        text,
    }
}

/// Dispatch a human-like key press (with optional modifier bitmask & hold duration).
async fn human_press_key(sess: &mut BrowserSession, key_spec: &str, duration_ms: u64) {
    let combo = parse_key_combo(key_spec);
    sess.emit_cursor(
        sess.cursor_x,
        sess.cursor_y,
        "type",
        &format!("Taste {key_spec}"),
    );
    let mut down = serde_json::json!({
        "type": "keyDown",
        "key": combo.key,
        "code": combo.code,
        "windowsVirtualKeyCode": combo.vk,
        "modifiers": combo.modifiers,
    });
    if let Some(ref t) = combo.text {
        down["text"] = serde_json::json!(t);
    }
    let _ = sess.cdp("Input.dispatchKeyEvent", down).await;
    tokio::time::sleep(Duration::from_millis(duration_ms.clamp(25, 1000))).await;
    let _ = sess
        .cdp(
            "Input.dispatchKeyEvent",
            serde_json::json!({
                "type": "keyUp",
                "key": combo.key,
                "code": combo.code,
                "windowsVirtualKeyCode": combo.vk,
                "modifiers": combo.modifiers,
            }),
        )
        .await;
}

/// Look up an action property by exact key first, then tolerate a single stray-suffix key
/// (e.g. `"target spect"` or `"ms relating"`) emitted by models under nested schemas.
fn action_field<'a>(act: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    if let Some(v) = act.get(key) {
        return Some(v);
    }
    let obj = act.as_object()?;
    let mut matched: Option<&serde_json::Value> = None;
    for (k, v) in obj {
        if let Some(rest) = k.strip_prefix(key)
            && (rest.starts_with(' ')
                || rest.starts_with('_')
                || rest.starts_with('-')
                || rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
        {
            if matched.is_some() {
                return None; // ambiguous (e.g. target21 + target22)
            }
            matched = Some(v);
        }
    }
    matched
}

/// `browser.cua` — unified human-like Browser Use tool over CDP.
pub struct BrowserCuaTool;

#[async_trait]
impl Tool for BrowserCuaTool {
    fn definition(&self) -> ToolDefinition {
        let action_props = serde_json::json!({
            "type": {
                "type": "string",
                "enum": [
                    "open", "goto", "back", "forward", "reload",
                    "new_tab", "switch_tab", "close_tab", "list_tabs",
                    "move", "click", "drag", "type_text", "paste",
                    "press_key", "scroll", "select_text", "set_value",
                    "select_option", "set_checked", "fill_form", "extract_table",
                    "upload_file", "set_viewport", "page_assets", "console_logs", "js_dialog",
                    "youtube_transcript", "dismiss_cookies", "mark_handoff",
                    "mark_deliverable", "cleanup_temp_tabs",
                    "wait", "get_state", "screenshot"
                ]
            },
            "url": {"type": "string", "description": "http(s) URL for open/goto/new_tab."},
            "clear": {"type": "boolean", "description": "For console_logs: clear buffered diagnostics after reading."},
            "fields": {
                "type": "array",
                "description": "For fill_form: ordered [{target, value}] items to fill in one batch.",
                "items": {
                    "type": "object",
                    "properties": {
                        "target": {},
                        "value": {}
                    },
                    "required": ["target", "value"]
                }
            },
            "submit": {"description": "For fill_form: optional target button to click after filling all fields."},
            "tab_id": {"type": "string", "description": "Target tab ID for switch_tab/close_tab."},
            "target": {
                "description": "AX element index (integer e.g. 42), viewport [x, y] pair, CSS selector, or visible text."
            },
            "from": {"description": "Drag start: AX element index (integer), visible text label, CSS selector, or [x, y] pair."},
            "to": {"description": "Drag end: AX element index (integer), visible text label, CSS selector, or [x, y] pair."},
            "text": {"type": "string", "description": "Text to type, paste, select, or prompt_text for js_dialog."},
            "value": {"type": "string", "description": "Value for set_value or select_option."},
            "paths": {"type": "array", "items": {"type": "string"}, "description": "Workspace file paths for upload_file (<input type=file>)."},
            "width": {"type": "integer", "description": "Viewport width in CSS px for set_viewport (320..2560). Only to test a certain screen size on request; the page already fits the user's panel, and in the desktop app it cannot get wider than that."},
            "height": {"type": "integer", "description": "Viewport height in CSS px for set_viewport (320..1600)."},
            "checked": {"type": "boolean", "description": "Desired checked state for set_checked (default true)."},
            "accept": {"type": "boolean", "description": "For js_dialog: true=accept, false=dismiss (default true)."},
            "key": {"type": "string", "description": "Key or combo for press_key / click modifier."},
            "button": {"type": "string", "enum": ["left", "right", "middle", "l", "r", "m"]},
            "click_count": {"type": "integer", "description": "1=single, 2=double, 3=triple click."},
            "duration_ms": {"type": "integer", "description": "Mouse/key hold duration in ms."},
            "direction": {"type": "string", "enum": ["up", "down", "left", "right", "u", "d", "l", "r"]},
            "pages": {"type": "number", "description": "Viewport pages to scroll (default 0.8)."},
            "pixels": {"type": "number", "description": "Exact scroll distance in pixels."},
            "reason": {"type": "string", "description": "User-facing reason for mark_handoff."},
            "sign_in": {"type": "boolean", "description": "For mark_handoff: the page wants a login. The person signs in, you see nothing of it, and the call returns when they are done."},
            "ms": {"type": "integer", "description": "Wait cap in ms (max 5000); resolves early when DOM settles unless exact=true."},
            "exact": {"type": "boolean", "description": "For wait: sleep the full ms instead of early DOM-settle return."},
            "full_page": {"type": "boolean", "description": "For screenshot: capture full scrollable page."},
            "clip": {
                "type": "object",
                "description": "For screenshot: optional crop {x, y, width, height}.",
                "properties": {
                    "x": {"type": "number"},
                    "y": {"type": "number"},
                    "width": {"type": "number"},
                    "height": {"type": "number"}
                }
            },
            "path": {"type": "string", "description": "Optional workspace path to also save screenshot."}
        });
        ToolDefinition {
            name: "browser.cua".to_owned(),
            description: "Primary human-like Browser Use tool. Always prefer \
                `browser.cua` over `browser.eval` or `shell.run` for web browsing, clicking, typing, \
                dragging, scrolling, uploading files, inspecting page assets, reading pages, AND viewing images/graphs!\n\
                - **EXAMPLE CALL:** `{\"actions\": [{\"type\": \"click\", \"target\": 22}, {\"type\": \"wait\", \"ms\": 500}]}` \
                (always pass ONE `\"target\"` per click action — batch multiple independent clicks/drags into ONE `actions` array!).\n\
                - **AUTOMATIC STATE & FAST DIFFS:** Every `browser.cua` call automatically returns the updated \
                Accessibility-Tree diff (`+`, `~`, `Removed element IDs`, focused element) covering Main DOM, Shadow DOMs, \
                and Cross-Origin iframes. Do NOT append redundant `{\"type\":\"get_state\"}` actions and do NOT set \
                `disable_diffing: true` unless you actually lost track of element IDs.\n\
                - **SMART DRAG & DROP:** `drag` accepts AX element indices, visible text labels, OR `[x, y]` coordinates \
                for both `from` and `to` (e.g. `{\"type\":\"drag\",\"from\":\"Label A\",\"to\":\"Slot B\"}` or `{\"from\":42,\"to\":18}`) — \
                no need for `browser.eval` to compute bounding boxes!\n\
                - **FAST SMART WAIT:** `wait` automatically resolves early as soon as the DOM settles after a click/navigation \
                (set `exact: true` only when you literally need an exact timer sleep). Keep `ms` concise (300–800ms).\n\
                - **VISUAL INSPECTION (IMAGES / GRAPHS / DIAGRAMS):** Set `include_screenshot: true` or add \
                `{\"type\":\"screenshot\"}` ONLY when the page has a graph, function plot, diagram, or image \
                you actually need to SEE (do NOT enable screenshots on pure-text/button pages — the AX tree already has all text and is 5x faster!). \
                NEVER use `shell.run` to inspect browser screenshots.\n\
                - **DECLARATIVE MULTI-STEP FLOWS:** for open→click-by-text→fill→submit→wait→extract \
                sequences, prefer ONE `browser.run` call (text/role/selector targets, `wait_for`, \
                bounded extraction) or `browser.wait` for delayed content, instead of \
                step-by-step open/snapshot/click polling. `browser.open` results carry a \
                bounded digest (text, links, forms, frames) to pick the next action from. \
                Prefer following a digest/`follow_link` URL, `browser.find` (bounded \
                same-origin site search) or one `browser.run` call over coordinate clicks; \
                use `browser.cua` only as the fallback for canvas or non-DOM UIs, AX-index \
                targets, drags, uploads, or screenshots.\\n\
                - **STAY IN THE UI:** Complete interactive tasks, forms, and workflows directly via `browser.cua` \
                without trying to reverse-engineer internal site APIs with `browser.eval`, and keep commentary minimal.\\n\
                - **CONFIRMATION POLICY:** Cookie/GDPR consent banners are never auto-accepted: \
                results may carry a `consent_banner` field ({detected, buttons:[{label, kind, ref}], action?}) \
                so you can click a button through the normal click flow. \
                `PRIMECORTEX_BROWSER_CONSENT` selects report (default, click nothing), reject \
                (click only a reject-labelled button), or off (no detection). \
                Clicks/submits whose target label matches submit/pay/delete/send/publish/grant return \
                `needs_confirmation` WITHOUT executing and halt the batch (later actions `not_executed`). \
                For passwords/2FA/logins call `mark_handoff` with `sign_in: true`; for payments/security warnings/CAPTCHAs call `mark_handoff`."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "actions": {
                        "type": "array",
                        "description": "Ordered list of human UI actions to execute sequentially.",
                        "items": {
                            "type": "object",
                            "properties": action_props,
                            "required": ["type"]
                        }
                    },
                    "disable_diffing": {
                        "type": "boolean",
                        "description": "Return a fresh full Accessibility Tree instead of a diff."
                    },
                    "include_screenshot": {
                        "type": "boolean",
                        "description": "Attach a live multimodal JPEG screenshot for visual inspection of graphs/images."
                    },
                    "screenshot_path": {
                        "type": "string",
                        "description": "Optional workspace path when include_screenshot is true."
                    },
                    "session": {
                        "type": "string",
                        "description": "Optional browser session id (default: the turn's last-used browser session, else the shared session from browser.open)."
                    }
                },
                "required": ["actions"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let arguments = normalize_browser_args(
            "browser.cua",
            &arguments,
            &[
                "actions",
                "disable_diffing",
                "include_screenshot",
                "screenshot_path",
                "session",
            ],
        )?;
        let actions_owned: Vec<serde_json::Value> = arguments
            .get("actions")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().map(normalize_object_keys).collect())
            .ok_or_else(|| {
                PrimeCortexError::InvalidInput("browser.cua: `actions` array required".into())
            })?;
        let actions = &actions_owned;
        let disable_diffing = arguments
            .get("disable_diffing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let include_screenshot = arguments
            .get("include_screenshot")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // T36 default-session rule: explicit, else last-used, else own,
        // else shared (created on demand below when missing).
        let key = resolve_browser_session_or_shared(ctx, &arguments);
        let private_allowlist = resolve_browser_allowlist(&[ctx.session_id.as_str()])?;
        let first_url = actions.first().and_then(|a| {
            let t = a.get("type").and_then(|v| v.as_str())?;
            if t == "open" || t == "goto" {
                a.get("url").and_then(|v| v.as_str())
            } else {
                None
            }
        });
        if let Some(u) = first_url {
            let parsed = parse_http_url(u)?;
            guard_browse(ctx, u).await?;
            guard_url_with_allowlist(&parsed, false, &private_allowlist)?;
        }
        let (key, just_opened) = open_on_demand(ctx, key, first_url, &private_allowlist).await?;

        let mut action_log: Vec<serde_json::Value> = Vec::with_capacity(actions.len());
        let mut handoff_reason: Option<String> = None;
        let mut saved_screenshot: Option<String> = None;
        let mut vision_data_url: Option<String> = None;
        let mut transcript_out: Option<String> = None;
        let mut page_assets_out: Option<serde_json::Value> = None;
        let mut console_logs_out: Option<serde_json::Value> = None;
        let mut table_out: Option<serde_json::Value> = None;
        let mut tabs_output: Option<serde_json::Value> = None;
        let mut needs_confirmation_label: Option<String> = None;
        let confirmed_labels: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut hard_error: Option<String> = None;
        let mut gate_halt = false;

        for (idx, act) in actions.iter().enumerate() {
            let kind_label = act
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_owned();
            // One action per step future: a hard error stops the batch
            // but keeps earlier results (handled after the await).
            let step: Result<()> = async {
            let kind = act.get("type").and_then(|v| v.as_str()).ok_or_else(|| {
                PrimeCortexError::InvalidInput(format!("action[{idx}] missing `type`"))
            })?;

            // Multi-tab operations lock the session internally, so handle them before taking the mutex.
            match kind {
                "list_tabs" => {
                    let tabs = web_browser_tabs(&key).await?;
                    tabs_output = Some(serde_json::to_value(&tabs).unwrap_or_default());
                    action_log.push(serde_json::json!({"type": "list_tabs", "count": tabs.len()}));
                    return Ok(());
                }
                "new_tab" => {
                    let url = action_field(act, "url").and_then(|v| v.as_str());
                    if let Some(u) = url {
                        let parsed = parse_http_url(u)?;
                        guard_browse(ctx, u).await?;
                        guard_url_with_allowlist(&parsed, false, &private_allowlist)?;
                    }
                    let tabs = web_browser_new_tab(&key, url).await?;
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    let arc = lookup_web_browser(&key)?;
                    let mut sess = arc.lock().await;
                    if !sess.active_target_id.is_empty() {
                        let active_id = sess.active_target_id.clone();
                        sess.agent_created_tabs.insert(active_id);
                    }
                    let consent = handle_consent_banner(&mut sess).await;
                    tabs_output = Some(serde_json::to_value(&tabs).unwrap_or_default());
                    action_log.push(serde_json::json!({"type": "new_tab", "url": url, "consent_banner": consent.as_ref().map(|r| r.to_json())}));
                    return Ok(());
                }
                "cleanup_temp_tabs" => {
                    let (to_close, kept_count) = if let Ok(arc_t) = lookup_web_browser(&key) {
                        let s = arc_t.lock().await;
                        let candidates: Vec<String> = s
                            .agent_created_tabs
                            .iter()
                            .filter(|id| !s.kept_tabs.contains(*id))
                            .cloned()
                            .collect();
                        (candidates, s.kept_tabs.len())
                    } else {
                        (Vec::new(), 0)
                    };
                    let mut closed = 0usize;
                    let all_tabs = web_browser_tabs(&key).await.unwrap_or_default();
                    let mut remaining = all_tabs.len();
                    for tid in to_close {
                        if remaining <= 1 {
                            break;
                        }
                        if web_browser_close_tab(&key, &tid).await.is_ok() {
                            closed += 1;
                            remaining = remaining.saturating_sub(1);
                            if let Ok(arc_t) = lookup_web_browser(&key) {
                                arc_t.lock().await.agent_created_tabs.remove(&tid);
                            }
                        }
                    }
                    action_log.push(serde_json::json!({
                        "type": "cleanup_temp_tabs",
                        "closed": closed,
                        "kept_marked": kept_count
                    }));
                    return Ok(());
                }
                "mark_handoff" => {
                    // A sign-in is waited for: the person signs in, nothing
                    // of it is shown here, and the batch goes on after it.
                    if crate::builtins::browser_perm::permission_asker_installed()
                        && let Some(store) = crate::builtins::browser_data::shared_browser_store()
                    {
                        let (host, wanted) = {
                            let arc = get_owned_session(ctx, &key).await?;
                            let mut sess = arc.lock().await;
                            let page = eval_string(&mut sess, "location.href")
                                .await
                                .unwrap_or_default();
                            let wanted = act["sign_in"] == true
                                || eval_string(&mut sess, HAS_PASSWORD_FIELD_JS).await.as_deref()
                                    == Some("yes");
                            let tab = sess.active_target_id.clone();
                            if wanted && !tab.is_empty() {
                                sess.kept_tabs.insert(tab);
                            }
                            (crate::builtins::browser_data::host_of(&page), wanted)
                        };
                        if wanted && !host.is_empty() {
                            let done = crate::builtins::browser_perm::sign_in(
                                &store,
                                &ctx.session_id,
                                &host,
                            )
                            .await;
                            action_log.push(serde_json::json!({
                                "type": "mark_handoff",
                                "sign_in": if done { "the person is done" } else { "declined" },
                            }));
                            return Ok(());
                        }
                    }
                }
                "switch_tab" => {
                    let tid = act.get("tab_id").and_then(|v| v.as_str()).ok_or_else(|| {
                        PrimeCortexError::InvalidInput("switch_tab requires `tab_id`".into())
                    })?;
                    let tabs = web_browser_switch_tab(&key, tid).await?;
                    tabs_output = Some(serde_json::to_value(&tabs).unwrap_or_default());
                    action_log.push(serde_json::json!({"type": "switch_tab", "tab_id": tid}));
                    return Ok(());
                }
                "close_tab" => {
                    let tid = act.get("tab_id").and_then(|v| v.as_str()).ok_or_else(|| {
                        PrimeCortexError::InvalidInput("close_tab requires `tab_id`".into())
                    })?;
                    let tabs = web_browser_close_tab(&key, tid).await?;
                    tabs_output = Some(serde_json::to_value(&tabs).unwrap_or_default());
                    action_log.push(serde_json::json!({"type": "close_tab", "tab_id": tid}));
                    return Ok(());
                }
                _ => {}
            }

            let arc = get_owned_session(ctx, &key).await?;
            let mut sess = arc.lock().await;
            sess.clear_digest_cache();

            match kind {
                "open" | "goto" => {
                    let url = action_field(act, "url").and_then(|v| v.as_str());
                    if let Some(u) = url {
                        let parsed = parse_http_url(u)?;
                        guard_browse(ctx, u).await?;
                        guard_url_with_allowlist(&parsed, false, &private_allowlist)?;
                        // Avoid losing in-progress form/quiz state if the tab is already on this exact URL.
                        let cur_url = eval_string(&mut sess, "location.href")
                            .await
                            .unwrap_or_default();
                        let same_url = !cur_url.is_empty()
                            && cur_url.trim_end_matches('/') == u.trim_end_matches('/');
                        if !(idx == 0 && just_opened) && !same_url {
                            sess.cdp("Page.navigate", serde_json::json!({ "url": u }))
                                .await?;
                        }
                        if !same_url {
                            tokio::time::sleep(Duration::from_millis(1350)).await;
                        }
                        let consent = handle_consent_banner(&mut sess).await;
                        action_log.push(serde_json::json!({
                            "type": kind,
                            "url": u,
                            "already_on_url": same_url,
                            "consent_banner": consent.as_ref().map(|r| r.to_json())
                        }));
                    } else {
                        action_log.push(serde_json::json!({"type": kind, "ok": true}));
                    }
                }
                "back" => {
                    let _ = eval_string(&mut sess, "history.back(); 'ok'").await;
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    action_log.push(serde_json::json!({"type": "back"}));
                }
                "forward" => {
                    let _ = eval_string(&mut sess, "history.forward(); 'ok'").await;
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    action_log.push(serde_json::json!({"type": "forward"}));
                }
                "reload" => {
                    let _ = sess.cdp("Page.reload", serde_json::json!({})).await;
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    action_log.push(serde_json::json!({"type": "reload"}));
                }
                "move" => {
                    let tgt = action_field(act, "target").ok_or_else(|| {
                        PrimeCortexError::InvalidInput("move requires `target`".into())
                    })?;
                    let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                    human_move_mouse(&mut sess, x, y, &lbl).await;
                    action_log.push(serde_json::json!({"type": "move", "x": x, "y": y}));
                }
                "click" => {
                    let tgt = action_field(act, "target").ok_or_else(|| {
                        PrimeCortexError::InvalidInput(
                            "click requires `target` — example: {\"type\":\"click\",\"target\":22} (for multiple clicks, use separate click items in `actions`)"
                                .into(),
                        )
                    })?;
                    let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                    if !sensitive_ok(&confirmed_labels, &ctx.session_id, &lbl).await {
                        action_log.push(serde_json::json!({
                            "type": "click",
                            "status": "needs_confirmation",
                            "label": lbl,
                        }));
                        needs_confirmation_label = Some(lbl);
                        gate_halt = true;
                    } else {
                        let btn = match act.get("button").and_then(|v| v.as_str()).unwrap_or("left")
                        {
                            "right" | "r" => "right",
                            "middle" | "m" => "middle",
                            _ => "left",
                        };
                        let count = act
                            .get("click_count")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(1)
                            .clamp(1, 3) as u32;
                        let dur = act
                            .get("duration_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(40)
                            .clamp(20, 2000);
                        let mod_mask = act
                            .get("key")
                            .and_then(|v| v.as_str())
                            .map_or(0, |k| parse_key_combo(&format!("{k}+a")).modifiers);
                        human_click_opts(&mut sess, x, y, &lbl, btn, count, dur, mod_mask).await?;
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        action_log.push(serde_json::json!({"type": "click", "x": x.round(), "y": y.round(), "label": lbl}));
                    }
                }
                "drag" => {
                    let from_val = action_field(act, "from").ok_or_else(|| {
                        PrimeCortexError::InvalidInput(
                            "drag requires `from` (AX index, visible text label, or [x, y])".into(),
                        )
                    })?;
                    let to_val = action_field(act, "to").ok_or_else(|| {
                        PrimeCortexError::InvalidInput(
                            "drag requires `to` (AX index, visible text label, or [x, y])".into(),
                        )
                    })?;
                    let (fx, fy, from_lbl) = resolve_cua_target(&mut sess, from_val).await?;
                    let (tx, ty, to_lbl) = resolve_cua_target(&mut sess, to_val).await?;
                    if !sensitive_ok(&confirmed_labels, &ctx.session_id, &from_lbl).await {
                        action_log.push(serde_json::json!({
                            "type": "drag",
                            "status": "needs_confirmation",
                            "label": from_lbl,
                        }));
                        needs_confirmation_label = Some(from_lbl);
                        gate_halt = true;
                        return Ok(());
                    }
                    human_drag(&mut sess, fx, fy, tx, ty).await?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    action_log.push(serde_json::json!({
                        "type": "drag",
                        "from": [fx.round(), fy.round()],
                        "to": [tx.round(), ty.round()],
                        "from_label": from_lbl,
                        "to_label": to_lbl,
                    }));
                }
                "type_text" => {
                    let text = action_field(act, "text")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            PrimeCortexError::InvalidInput("type_text requires `text`".into())
                        })?;
                    let mut lbl = "Eingabe".to_owned();
                    if let Some(tgt) = action_field(act, "target").filter(|v| !v.is_null()) {
                        let (x, y, l) = resolve_cua_target(&mut sess, tgt).await?;
                        lbl = l;
                        if !gated_focus_click(&mut sess, x, y, &lbl, 70, &ctx.session_id, &confirmed_labels).await? {
                            action_log.push(serde_json::json!({
                                "type": "type_text",
                                "status": "needs_confirmation",
                                "label": lbl,
                            }));
                            needs_confirmation_label = Some(lbl);
                            gate_halt = true;
                            return Ok(());
                        }
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                    human_type(&mut sess, text, &lbl).await?;
                    action_log.push(
                        serde_json::json!({"type": "type_text", "chars": text.chars().count()}),
                    );
                }
                "paste" => {
                    let text = act.get("text").and_then(|v| v.as_str()).ok_or_else(|| {
                        PrimeCortexError::InvalidInput("paste requires `text`".into())
                    })?;
                    if let Some(tgt) = act.get("target").filter(|v| !v.is_null()) {
                        let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                        if !gated_focus_click(&mut sess, x, y, &lbl, 70, &ctx.session_id, &confirmed_labels).await? {
                            action_log.push(serde_json::json!({
                                "type": "paste",
                                "status": "needs_confirmation",
                                "label": lbl,
                            }));
                            needs_confirmation_label = Some(lbl);
                            gate_halt = true;
                            return Ok(());
                        }
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                    sess.emit_cursor(sess.cursor_x, sess.cursor_y, "type", "fügt ein…");
                    sess.cdp("Input.insertText", serde_json::json!({ "text": text }))
                        .await?;
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    action_log
                        .push(serde_json::json!({"type": "paste", "chars": text.chars().count()}));
                }
                "press_key" => {
                    let key = act.get("key").and_then(|v| v.as_str()).ok_or_else(|| {
                        PrimeCortexError::InvalidInput("press_key requires `key`".into())
                    })?;
                    if let Some(tgt) = act.get("target").filter(|v| !v.is_null()) {
                        let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                        if !gated_focus_click(&mut sess, x, y, &lbl, 70, &ctx.session_id, &confirmed_labels).await? {
                            action_log.push(serde_json::json!({
                                "type": "press_key",
                                "status": "needs_confirmation",
                                "label": lbl,
                            }));
                            needs_confirmation_label = Some(lbl);
                            gate_halt = true;
                            return Ok(());
                        }
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                    let dur = act
                        .get("duration_ms")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(55);
                    human_press_key(&mut sess, key, dur).await;
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    action_log.push(serde_json::json!({"type": "press_key", "key": key}));
                }
                "scroll" => {
                    let dir = act
                        .get("direction")
                        .and_then(|v| v.as_str())
                        .unwrap_or("down");
                    let px = if let Some(p) = act.get("pixels").and_then(|v| v.as_f64()) {
                        p.abs().clamp(40.0, 4000.0)
                    } else {
                        let pages = act.get("pages").and_then(|v| v.as_f64()).unwrap_or(0.8);
                        (pages * f64::from(sess.height)).abs().clamp(120.0, 4000.0)
                    };
                    let (sx, sy) = if let Some(tgt) = act.get("target").filter(|v| !v.is_null()) {
                        let (x, y, _) = resolve_cua_target(&mut sess, tgt).await?;
                        (x, y)
                    } else {
                        (f64::from(sess.width) / 2.0, f64::from(sess.height) / 2.0)
                    };
                    let (dx, dy) = match dir {
                        "up" | "u" => (0.0, -px),
                        "left" | "l" => (-px, 0.0),
                        "right" | "r" => (px, 0.0),
                        _ => (0.0, px),
                    };
                    human_scroll_at(&mut sess, sx, sy, dx, dy).await;
                    tokio::time::sleep(Duration::from_millis(90)).await;
                    action_log.push(serde_json::json!({"type": "scroll", "direction": dir, "pixels": px.round()}));
                }
                "select_text" => {
                    let tgt = act.get("target").ok_or_else(|| {
                        PrimeCortexError::InvalidInput("select_text requires `target`".into())
                    })?;
                    let needle = act.get("text").and_then(|v| v.as_str()).unwrap_or_default();
                    let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                    if !gated_focus_click(&mut sess, x, y, &lbl, 65, &ctx.session_id, &confirmed_labels).await? {
                        action_log.push(serde_json::json!({
                            "type": "select_text",
                            "status": "needs_confirmation",
                            "label": lbl,
                        }));
                        needs_confirmation_label = Some(lbl);
                        gate_halt = true;
                        return Ok(());
                    }
                    let nj = serde_json::to_string(needle).unwrap_or_else(|_| "\"\"".into());
                    let expr = format!(
                        r#"(() => {{
                          const el = document.activeElement;
                          if (!el || typeof el.value !== 'string') return 'no-input';
                          const i = el.value.indexOf({nj});
                          if (i < 0) return 'not-found';
                          el.setSelectionRange?.(i, i + {nj}.length);
                          return 'selected';
                        }})()"#
                    );
                    let res = eval_string(&mut sess, &expr).await.unwrap_or_default();
                    action_log.push(serde_json::json!({"type": "select_text", "result": res}));
                }
                "set_value" => {
                    let tgt = act.get("target").ok_or_else(|| {
                        PrimeCortexError::InvalidInput("set_value requires `target`".into())
                    })?;
                    let val = act
                        .get("value")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                    if !gated_focus_click(&mut sess, x, y, &lbl, 65, &ctx.session_id, &confirmed_labels).await? {
                        action_log.push(serde_json::json!({
                            "type": "set_value",
                            "status": "needs_confirmation",
                            "label": lbl,
                        }));
                        needs_confirmation_label = Some(lbl);
                        gate_halt = true;
                        return Ok(());
                    }
                    // Select all + replace cleanly so React/Vue/Angular inputs pick up the change!
                    human_press_key(&mut sess, "ctrl+a", 40).await;
                    human_press_key(&mut sess, "Backspace", 40).await;
                    sess.cdp("Input.insertText", serde_json::json!({ "text": val }))
                        .await?;
                    action_log.push(
                        serde_json::json!({"type": "set_value", "chars": val.chars().count()}),
                    );
                }
                "select_option" => {
                    let tgt = action_field(act, "target").ok_or_else(|| {
                        PrimeCortexError::InvalidInput("select_option requires `target`".into())
                    })?;
                    let want = action_field(act, "value")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                    human_move_mouse(&mut sess, x, y, &lbl).await;
                    let wj = serde_json::to_string(want).unwrap_or_else(|_| "\"\"".into());
                    let expr = format!(
                        r#"(() => {{
                          const el = document.elementFromPoint({x}, {y})?.closest('select');
                          if (!el) return 'no-select';
                          const want = {wj}.trim().toLowerCase();
                          const opt = Array.from(el.options).find(o => o.value.toLowerCase() === want || o.text.trim().toLowerCase() === want);
                          if (!opt) return 'option-not-found';
                          el.value = opt.value;
                          el.dispatchEvent(new Event('input', {{bubbles:true}}));
                          el.dispatchEvent(new Event('change', {{bubbles:true}}));
                          return 'selected:' + opt.text.trim();
                        }})()"#
                    );
                    let res = eval_string(&mut sess, &expr).await.unwrap_or_default();
                    action_log.push(serde_json::json!({"type": "select_option", "result": res}));
                }
                "set_checked" => {
                    let tgt = action_field(act, "target").ok_or_else(|| {
                        PrimeCortexError::InvalidInput("set_checked requires `target`".into())
                    })?;
                    let desired = action_field(act, "checked")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                    let check_expr = format!(
                        "(() => {{ const el = document.elementFromPoint({x}, {y}); const cb = el?.closest('input[type=checkbox],input[type=radio],[role=checkbox],[role=switch],[role=radio]') || el; return cb && (cb.checked === true || cb.getAttribute?.('aria-checked') === 'true') ? 'true' : 'false'; }})()"
                    );
                    let currently =
                        eval_string(&mut sess, &check_expr).await.as_deref() == Some("true");
                    if currently != desired {
                        if !gated_focus_click(&mut sess, x, y, &lbl, 70, &ctx.session_id, &confirmed_labels).await? {
                            action_log.push(serde_json::json!({
                                "type": "set_checked",
                                "status": "needs_confirmation",
                                "label": lbl,
                            }));
                            needs_confirmation_label = Some(lbl);
                            gate_halt = true;
                            return Ok(());
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    action_log.push(serde_json::json!({"type": "set_checked", "checked": desired, "toggled": currently != desired}));
                }
                "fill_form" => {
                    let fields = action_field(act, "fields")
                        .and_then(|v| v.as_array())
                        .ok_or_else(|| {
                            PrimeCortexError::InvalidInput(
                                "fill_form requires `fields` array of {target, value}".into(),
                            )
                        })?;
                    let mut filled = 0usize;
                    for item in fields {
                        let Some(tgt) = item.get("target") else {
                            continue;
                        };
                        let Some(val) = item.get("value") else {
                            continue;
                        };
                        let (x, y, lbl) = resolve_cua_target(&mut sess, tgt).await?;
                        if let Some(b) = val.as_bool() {
                            let check_expr = format!(
                                "(() => {{ const el = document.elementFromPoint({x}, {y}); const cb = el?.closest('input[type=checkbox],input[type=radio],[role=checkbox],[role=switch]') || el; return cb && (cb.checked === true || cb.getAttribute?.('aria-checked') === 'true') ? 'true' : 'false'; }})()"
                            );
                            let cur = eval_string(&mut sess, &check_expr).await.as_deref()
                                == Some("true");
                            if cur != b
                                && !gated_focus_click(&mut sess, x, y, &lbl, 65, &ctx.session_id, &confirmed_labels).await?
                            {
                                action_log.push(serde_json::json!({
                                    "type": "fill_form",
                                    "status": "needs_confirmation",
                                    "label": lbl,
                                    "filled": filled,
                                }));
                                needs_confirmation_label = Some(lbl);
                                gate_halt = true;
                                return Ok(());
                            }
                        } else {
                            let val_str = val
                                .as_str()
                                .map(ToOwned::to_owned)
                                .unwrap_or_else(|| val.to_string());
                            let tag_expr = format!(
                                "(() => (document.elementFromPoint({x}, {y})?.closest('select') ? 'SELECT' : 'INPUT'))()"
                            );
                            if eval_string(&mut sess, &tag_expr).await.as_deref() == Some("SELECT")
                            {
                                human_move_mouse(&mut sess, x, y, &lbl).await;
                                let wj = serde_json::to_string(&val_str)
                                    .unwrap_or_else(|_| "\"\"".into());
                                let sel_js = format!(
                                    "(() => {{ const el = document.elementFromPoint({x},{y})?.closest('select'); if (!el) return ''; const w = {wj}.trim().toLowerCase(); const o = Array.from(el.options).find(x => x.value.toLowerCase()===w || x.text.trim().toLowerCase()===w); if (o) {{ el.value = o.value; el.dispatchEvent(new Event('input',{{bubbles:true}})); el.dispatchEvent(new Event('change',{{bubbles:true}})); }} return ''; }})()"
                                );
                                let _ = eval_string(&mut sess, &sel_js).await;
                            } else {
                                if !gated_focus_click(&mut sess, x, y, &lbl, 65, &ctx.session_id, &confirmed_labels).await? {
                                    action_log.push(serde_json::json!({
                                        "type": "fill_form",
                                        "status": "needs_confirmation",
                                        "label": lbl,
                                        "filled": filled,
                                    }));
                                    needs_confirmation_label = Some(lbl);
                                    gate_halt = true;
                                    return Ok(());
                                }
                                human_press_key(&mut sess, "ctrl+a", 35).await;
                                human_press_key(&mut sess, "BackSpace", 35).await;
                                human_type(&mut sess, &val_str, &lbl).await?;
                            }
                        }
                        filled += 1;
                        tokio::time::sleep(Duration::from_millis(90)).await;
                    }
                    if let Some(sub) = action_field(act, "submit").filter(|v| !v.is_null()) {
                        let (sx, sy, slbl) = resolve_cua_target(&mut sess, sub).await?;
                        if !sensitive_ok(&confirmed_labels, &ctx.session_id, &slbl).await {
                            action_log.push(serde_json::json!({
                                "type": "fill_form",
                                "status": "needs_confirmation",
                                "label": slbl,
                                "filled": filled,
                            }));
                            needs_confirmation_label = Some(slbl);
                            gate_halt = true;
                        } else {
                            human_click_opts(&mut sess, sx, sy, &slbl, "left", 1, 75, 0).await?;
                            tokio::time::sleep(Duration::from_millis(600)).await;
                        }
                    }
                    action_log.push(serde_json::json!({"type": "fill_form", "filled": filled}));
                }
                "extract_table" => {
                    let selector_js = if let Some(tgt) = action_field(act, "target")
                        && let Some(s) = tgt.as_str()
                    {
                        let qj = serde_json::to_string(s).unwrap_or_else(|_| "\"table\"".into());
                        format!(
                            "document.querySelector({qj})?.closest('table') || document.querySelector('table')"
                        )
                    } else {
                        "Array.from(document.querySelectorAll('table')).sort((a,b) => b.rows.length - a.rows.length)[0]".to_owned()
                    };
                    let expr = format!(
                        r#"(() => {{
                          const tbl = {selector_js};
                          if (!tbl) return JSON.stringify({{ headers: [], rows: [] }});
                          const clean = (el) => (el.innerText || el.textContent || '').replace(/\s+/g, ' ').trim().slice(0, 140);
                          const headRow = tbl.tHead?.rows?.[0] || tbl.rows?.[0];
                          const headers = headRow ? Array.from(headRow.cells).map(clean) : [];
                          const bodyRows = Array.from(tbl.tBodies?.length ? tbl.tBodies[0].rows : tbl.rows).slice(tbl.tHead?.rows?.length ? 0 : 1, 80);
                          const rows = bodyRows.map(r => Array.from(r.cells).map(clean)).filter(r => r.some(Boolean));
                          return JSON.stringify({{ headers, rows }});
                        }})()"#
                    );
                    if let Some(raw) = eval_string(&mut sess, &expr).await
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
                    {
                        let rcnt = v["rows"].as_array().map_or(0, Vec::len);
                        table_out = Some(v);
                        action_log.push(serde_json::json!({"type": "extract_table", "rows": rcnt}));
                    } else {
                        action_log.push(serde_json::json!({"type": "extract_table", "rows": 0}));
                    }
                }
                "upload_file" => {
                    let raw_paths = action_field(act, "paths")
                        .and_then(|v| v.as_array())
                        .ok_or_else(|| {
                            PrimeCortexError::InvalidInput(
                                "upload_file requires `paths` array of workspace file paths".into(),
                            )
                        })?;
                    let mut abs_files: Vec<String> = Vec::with_capacity(raw_paths.len());
                    for p in raw_paths {
                        let rel = p.as_str().ok_or_else(|| {
                            PrimeCortexError::InvalidInput(
                                "upload_file paths must be strings".into(),
                            )
                        })?;
                        let resolved = resolve_confined(&ctx.cwd, rel)?;
                        if !resolved.is_file() {
                            return Err(PrimeCortexError::NotFound(format!(
                                "upload_file: file not found: {rel}"
                            )));
                        }
                        abs_files.push(resolved.to_string_lossy().into_owned());
                    }
                    // Locate the target `<input type="file">` via explicit target or first file input on page.
                    let selector_js = if let Some(tgt) = action_field(act, "target")
                        && let Some(s) = tgt.as_str()
                    {
                        let qj = serde_json::to_string(s)
                            .unwrap_or_else(|_| "\"input[type=file]\"".into());
                        format!(
                            "document.querySelector({qj}) || document.querySelector('input[type=file]')"
                        )
                    } else {
                        "document.querySelector('input[type=file]')".to_owned()
                    };
                    let eval_res = sess
                        .cdp(
                            "Runtime.evaluate",
                            serde_json::json!({ "expression": selector_js }),
                        )
                        .await?;
                    let obj_id = eval_res
                        .pointer("/result/objectId")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            PrimeCortexError::NotFound(
                                "upload_file: no <input type=\"file\"> element found on page"
                                    .into(),
                            )
                        })?;
                    let desc = sess
                        .cdp(
                            "DOM.describeNode",
                            serde_json::json!({ "objectId": obj_id }),
                        )
                        .await?;
                    let backend_id = desc
                        .pointer("/node/backendNodeId")
                        .and_then(|v| v.as_i64())
                        .ok_or_else(|| {
                            PrimeCortexError::Tool(
                                "upload_file: could not resolve file input node".into(),
                            )
                        })?;
                    {
                        let cur = eval_string(&mut sess, "location.href").await.unwrap_or_default();
                        let host = crate::builtins::browser_data::host_of(&cur);
                        if let Some(store) = crate::builtins::browser_data::shared_browser_store()
                            && !crate::builtins::browser_perm::check_slot(
                                &store,
                                &ctx.session_id,
                                "upload",
                                &host,
                                &format!("Upload {host}"),
                                false,
                            )
                            .await
                        {
                            return Err(PrimeCortexError::PermissionDenied(format!(
                                "upload to {host} was declined (Settings > Browser > Agent permissions)"
                            )));
                        }
                    }
                    sess.cdp(
                        "DOM.setFileInputFiles",
                        serde_json::json!({ "backendNodeId": backend_id, "files": abs_files }),
                    )
                    .await?;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    action_log
                        .push(serde_json::json!({"type": "upload_file", "count": abs_files.len()}));
                }
                "set_viewport" => {
                    let w = action_field(act, "width")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(1280)
                        .clamp(320, 2560) as u32;
                    let h = action_field(act, "height")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(800)
                        .clamp(320, 1600) as u32;
                    // The visible browser: never wider or taller than its
                    // panel, or the person sees only a part of the page.
                    let (w, h) = if sess.native.is_some() {
                        sess.limit_viewport(&ctx.session_id, w, h).await
                    } else {
                        (w, h)
                    };
                    let mobile = w <= 500;
                    sess.cdp(
                        "Emulation.setDeviceMetricsOverride",
                        serde_json::json!({
                            "width": w,
                            "height": h,
                            "deviceScaleFactor": 1,
                            "mobile": mobile,
                        }),
                    )
                    .await?;
                    sess.width = w;
                    sess.height = h;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    action_log.push(serde_json::json!({"type": "set_viewport", "width": w, "height": h, "mobile": mobile}));
                }
                "page_assets" => {
                    const ASSETS_JS: &str = r#"(() => {
                      const links = Array.from(document.querySelectorAll('a[href]')).slice(0, 80).map(a => ({
                        text: (a.innerText || a.getAttribute('aria-label') || '').replace(/\s+/g, ' ').trim().slice(0, 80),
                        href: a.href
                      })).filter(x => x.href && !x.href.startsWith('javascript:'));
                      const images = Array.from(document.querySelectorAll('img[src]')).filter(i => {
                        const r = i.getBoundingClientRect();
                        return r.width >= 24 && r.height >= 24;
                      }).slice(0, 40).map(i => {
                        const r = i.getBoundingClientRect();
                        return { alt: (i.alt || '').slice(0, 80), src: i.currentSrc || i.src, width: Math.round(r.width), height: Math.round(r.height) };
                      });
                      return JSON.stringify({ links, images });
                    })()"#;
                    if let Some(raw) = eval_string(&mut sess, ASSETS_JS).await
                        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw)
                    {
                        let lcnt = v["links"].as_array().map_or(0, Vec::len);
                        let icnt = v["images"].as_array().map_or(0, Vec::len);
                        page_assets_out = Some(v);
                        action_log.push(serde_json::json!({"type": "page_assets", "links": lcnt, "images": icnt}));
                    } else {
                        action_log.push(
                            serde_json::json!({"type": "page_assets", "links": 0, "images": 0}),
                        );
                    }
                }
                "js_dialog" => {
                    let accept = act.get("accept").and_then(|v| v.as_bool()).unwrap_or(true);
                    let mut params = serde_json::json!({ "accept": accept });
                    if let Some(txt) = act.get("text").and_then(|v| v.as_str()) {
                        params["promptText"] = serde_json::json!(txt);
                    }
                    let _ = sess.cdp("Page.handleJavaScriptDialog", params).await;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    action_log.push(serde_json::json!({"type": "js_dialog", "accept": accept}));
                }
                "youtube_transcript" => {
                    const YT_TRANSCRIPT_JS: &str = r#"(async () => {
                      try {
                        const pr = window.ytInitialPlayerResponse;
                        const tracks = pr?.captions?.playerCaptionsTracklistRenderer?.captionTracks;
                        if (!tracks || !tracks.length) return 'NO_CAPTIONS';
                        const track = tracks.find(t => (t.languageCode || '').startsWith('de')) || tracks.find(t => (t.languageCode || '').startsWith('en')) || tracks[0];
                        const r = await fetch(track.baseUrl + '&fmt=json3');
                        const j = await r.json();
                        const lines = (j.events || []).map(e => (e.segs || []).map(s => s.utf8 || '').join('')).map(s => s.replace(/\s+/g, ' ').trim()).filter(Boolean);
                        return lines.join('\n').slice(0, 12000);
                      } catch (e) { return 'ERR:' + e; }
                    })()"#;
                    let res = sess
                        .cdp(
                            "Runtime.evaluate",
                            serde_json::json!({
                                "expression": YT_TRANSCRIPT_JS,
                                "returnByValue": true,
                                "awaitPromise": true,
                            }),
                        )
                        .await
                        .ok()
                        .and_then(|v| {
                            v.pointer("/result/value")
                                .and_then(|s| s.as_str())
                                .map(ToOwned::to_owned)
                        })
                        .unwrap_or_default();
                    let chars = res.chars().count();
                    transcript_out = Some(strip_control_chars(&res));
                    action_log
                        .push(serde_json::json!({"type": "youtube_transcript", "chars": chars}));
                }
                "dismiss_cookies" => {
                    // Explicit request, still policy-bound: Report
                    // clicks nothing, RejectOnly clicks one reject
                    // button, accept is never clicked.
                    let consent = handle_consent_banner(&mut sess).await;
                    let clicked = consent
                        .as_ref()
                        .and_then(|r| r.clicked_label.clone());
                    action_log.push(serde_json::json!({
                        "type": "dismiss_cookies",
                        "clicked": clicked,
                        "consent_banner": consent.as_ref().map(|r| r.to_json())
                    }));
                }
                "console_logs" => {
                    let clear = action_field(act, "clear")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let entries: Vec<serde_json::Value> = if let Ok(mut q) = sess.diagnostics.lock()
                    {
                        let v: Vec<serde_json::Value> = q
                            .iter()
                            .map(|e| {
                                serde_json::json!({
                                    "kind": e.kind,
                                    "level": e.level,
                                    "text": e.text,
                                })
                            })
                            .collect();
                        if clear {
                            q.clear();
                        }
                        v
                    } else {
                        Vec::new()
                    };
                    let cnt = entries.len();
                    console_logs_out = Some(serde_json::Value::Array(entries));
                    action_log.push(
                        serde_json::json!({"type": "console_logs", "count": cnt, "cleared": clear}),
                    );
                }
                "mark_deliverable" => {
                    let cur = sess.active_target_id.clone();
                    if !cur.is_empty() {
                        sess.kept_tabs.insert(cur.clone());
                    }
                    action_log.push(serde_json::json!({"type": "mark_deliverable", "tab_id": cur}));
                }
                "mark_handoff" => {
                    let cur = sess.active_target_id.clone();
                    if !cur.is_empty() {
                        sess.kept_tabs.insert(cur);
                    }
                    let reason = act
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Bitte im Live-Browser übernehmen")
                        .to_owned();
                    sess.emit_cursor(
                        f64::from(sess.width) / 2.0,
                        f64::from(sess.height) / 2.0,
                        "handoff",
                        &reason,
                    );
                    handoff_reason = Some(reason.clone());
                    action_log.push(serde_json::json!({"type": "mark_handoff", "reason": reason}));
                }
                "wait" => {
                    let ms = action_field(act, "ms")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(500)
                        .min(5000);
                    let exact = act.get("exact").and_then(|v| v.as_bool()).unwrap_or(false);
                    let waited_ms = if exact || ms <= 450 {
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        ms
                    } else {
                        // Smart DOM-settle wait: returns as soon as mutations settle (220ms quiet)
                        // instead of blindly sleeping 2-3 seconds after every UI click.
                        let settle_cap = ms.min(2500);
                        let no_mut_cap = ms.min(850);
                        let settle_js = format!(
                            r#"new Promise((resolve) => {{
                              const start = Date.now();
                              let mutated = false;
                              let done = false;
                              let quietTimer = null;
                              const finish = () => {{
                                if (done) return;
                                done = true;
                                try {{ obs.disconnect(); }} catch (_) {{}}
                                clearTimeout(maxTimer);
                                clearTimeout(noMutTimer);
                                clearTimeout(quietTimer);
                                resolve(Date.now() - start);
                              }};
                              const obs = new MutationObserver(() => {{
                                mutated = true;
                                clearTimeout(noMutTimer);
                                clearTimeout(quietTimer);
                                quietTimer = setTimeout(finish, 220);
                              }});
                              try {{
                                if (document.body) obs.observe(document.body, {{ childList: true, subtree: true, attributes: true, characterData: true }});
                              }} catch (_) {{}}
                              const noMutTimer = setTimeout(() => {{ if (!mutated) finish(); }}, {no_mut_cap});
                              const maxTimer = setTimeout(finish, {settle_cap});
                            }})"#
                        );
                        let started = std::time::Instant::now();
                        let res = tokio::time::timeout(
                            Duration::from_millis(settle_cap + 300),
                            sess.cdp(
                                "Runtime.evaluate",
                                serde_json::json!({
                                    "expression": settle_js,
                                    "returnByValue": true,
                                    "awaitPromise": true,
                                }),
                            ),
                        )
                        .await;
                        match res {
                            Ok(Ok(v)) => v
                                .pointer("/result/value")
                                .and_then(|n| n.as_u64())
                                .unwrap_or_else(|| started.elapsed().as_millis() as u64),
                            _ => {
                                let elapsed = started.elapsed().as_millis() as u64;
                                if elapsed < 250 {
                                    tokio::time::sleep(Duration::from_millis(250 - elapsed)).await;
                                    250
                                } else {
                                    elapsed
                                }
                            }
                        }
                    };
                    action_log.push(serde_json::json!({"type": "wait", "ms": waited_ms}));
                }
                "get_state" => {
                    action_log.push(serde_json::json!({"type": "get_state"}));
                }
                "screenshot" => {
                    let full_page = act
                        .get("full_page")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let mut params = serde_json::json!({
                        "format": "jpeg",
                        "quality": 65,
                    });
                    if full_page {
                        params["captureBeyondViewport"] = serde_json::json!(true);
                    }
                    if let Some(clip) = act.get("clip").and_then(|v| v.as_object())
                        && let (Some(x), Some(y), Some(w), Some(h)) = (
                            clip.get("x").and_then(|v| v.as_f64()),
                            clip.get("y").and_then(|v| v.as_f64()),
                            clip.get("width").and_then(|v| v.as_f64()),
                            clip.get("height").and_then(|v| v.as_f64()),
                        )
                    {
                        params["clip"] = serde_json::json!({
                            "x": x, "y": y, "width": w.max(16.0), "height": h.max(16.0), "scale": 1.0
                        });
                    }
                    let shot = sess.cdp("Page.captureScreenshot", params).await?;
                    if let Some(b64) = shot.get("data").and_then(|v| v.as_str()) {
                        vision_data_url = Some(format!("data:image/jpeg;base64,{b64}"));
                        if let Some(rel) = act.get("path").and_then(|v| v.as_str()) {
                            let out_path = resolve_confined_no_git(&ctx.cwd, rel)?;
                            let bytes = super::browser_session::decode_base64_std_pub(b64)?;
                            if let Some(p) = out_path.parent() {
                                let _ = std::fs::create_dir_all(p);
                            }
                            std::fs::write(&out_path, bytes).map_err(|e| {
                                PrimeCortexError::Tool(format!("write screenshot: {e}"))
                            })?;
                            saved_screenshot = Some(rel.to_owned());
                        }
                    }
                    action_log.push(serde_json::json!({"type": "screenshot", "vision_attached": vision_data_url.is_some()}));
                }
                other => {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "browser.cua: unknown action type {other:?}"
                    )));
                }
            }
            Ok(())
            }
            .await;
            if let Err(e) = step {
                let msg = e.to_string();
                action_log
                    .push(serde_json::json!({"type": kind_label, "status": "error", "error": msg}));
                hard_error = Some(msg);
                action_log.extend(not_executed_entries(&actions[idx + 1..]));
                break;
            }
            if gate_halt {
                action_log.extend(not_executed_entries(&actions[idx + 1..]));
                break;
            }
            gate_halt = false;
        }

        // Capture fresh Accessibility Tree + compact diff automatically after the batch!
        let arc = get_owned_session(ctx, &key).await?;
        let mut sess = arc.lock().await;
        // Consent observation (before the snapshot so refs attach to
        // the fresh tree). A banner rejected earlier in this batch is
        // gone by now; keep its stored report in that case.
        let mut consent_report = handle_consent_banner(&mut sess).await;
        if consent_report.is_none()
            && let Some(stored) = &sess.last_consent_banner
            && stored.action.as_deref() == Some("rejected")
        {
            consent_report = Some(stored.clone());
        }
        let snapshot = build_ax_snapshot(&mut sess, 180).await;
        let state_text = strip_control_chars(&diff_ax_snapshots(
            sess.last_ax_snapshot.as_ref(),
            &snapshot,
            disable_diffing,
        ));
        let body_text = eval_string(
            &mut sess,
            "document.body ? document.body.innerText.slice(0, 1200) : ''",
        )
        .await
        .unwrap_or_default();
        let captcha = detect_captcha_challenge(&snapshot.url, &snapshot.title, &body_text);
        if captcha && handoff_reason.is_none() {
            sess.emit_cursor(
                f64::from(sess.width) / 2.0,
                f64::from(sess.height) / 2.0,
                "captcha",
                "Captcha erkannt — bitte lösen",
            );
        }

        let mut page_visually_unchanged = false;
        if include_screenshot
            && vision_data_url.is_none()
            && let Ok(shot) = sess
                .cdp(
                    "Page.captureScreenshot",
                    serde_json::json!({ "format": "jpeg", "quality": 65 }),
                )
                .await
            && let Some(b64) = shot.get("data").and_then(|v| v.as_str())
        {
            let hash = fnv1a_64(b64.as_bytes());
            if sess.last_screenshot_hash == Some(hash) && !disable_diffing {
                // Frame is pixel-identical to the previous screenshot: skip resending redundant
                // base64/vision tokens and explicitly inform the model that nothing visually changed.
                page_visually_unchanged = true;
            } else {
                sess.last_screenshot_hash = Some(hash);
                vision_data_url = Some(format!("data:image/jpeg;base64,{b64}"));
            }
            if let Some(rel) = arguments.get("screenshot_path").and_then(|v| v.as_str())
                && let Ok(out_path) = resolve_confined_no_git(&ctx.cwd, rel)
                && let Ok(bytes) = super::browser_session::decode_base64_std_pub(b64)
            {
                if let Some(p) = out_path.parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                if std::fs::write(&out_path, bytes).is_ok() {
                    saved_screenshot = Some(rel.to_owned());
                }
            }
        }

        let url = snapshot.url.clone();
        let title = snapshot.title.clone();
        let node_count = snapshot.nodes.len();
        if let Some(report) = &mut consent_report {
            let cands: Vec<(String, String)> = snapshot
                .nodes
                .iter()
                .map(|n| (n.name.clone(), n.id.to_string()))
                .collect();
            attach_refs_by_name(report, &cands);
            sess.last_consent_banner = Some(report.clone());
        }
        sess.last_ax_snapshot = Some(snapshot);

        // Surface up to 5 new severe console/JS-exception/HTTP-5xx errors since the last step.
        let (recent_errors, next_seen_ts) = {
            let mut max_ts = sess.diagnostics_seen_ts;
            let mut errs = Vec::new();
            if let Ok(q) = sess.diagnostics.lock() {
                for e in q.iter() {
                    if e.ts_ms > sess.diagnostics_seen_ts && e.level == "error" {
                        errs.push(format!("[{}] {}", e.kind, e.text));
                    }
                    if e.ts_ms > max_ts {
                        max_ts = e.ts_ms;
                    }
                }
            }
            if errs.len() > 5 {
                errs.drain(0..(errs.len() - 5));
            }
            (errs, max_ts)
        };
        sess.diagnostics_seen_ts = next_seen_ts;

        let mut result = serde_json::json!({
            "session": &key,
            "url": url,
            "title": title,
            "node_count": node_count,
            "actions_executed": action_log,
            "state": state_text,
            "captcha_detected": captcha,
            "untrusted_page_content": true,
        });
        if let Some(ref lbl) = needs_confirmation_label {
            result["needs_confirmation"] = serde_json::json!(true);
            result["needs_confirmation_label"] = serde_json::json!(lbl);
        }
        if let Some(ref report) = consent_report {
            result["consent_banner"] = report.to_json();
        }
        if let Some(ref msg) = hard_error {
            result["error"] = serde_json::json!(msg);
        }
        // W6 T59: carry the bounded page digest on success (never on
        // handoff/hard-error) so a click result answers the next step
        // without an extra snapshot.
        if hard_error.is_none()
            && handoff_reason.is_none()
            && let Some(digest) = build_page_digest(&mut sess).await
        {
            result["digest"] = digest;
        }
        if !recent_errors.is_empty() {
            result["recent_errors"] = serde_json::json!(recent_errors);
        }
        if let Some(ref tabs) = tabs_output {
            result["tabs"] = tabs.clone();
        }
        if let Some(ref cl) = console_logs_out {
            result["console_logs"] = cl.clone();
        }
        if let Some(ref hr) = handoff_reason {
            result["handoff_required"] = serde_json::json!(true);
            result["handoff_reason"] = serde_json::json!(hr);
        }
        if let Some(ref sp) = saved_screenshot {
            result["screenshot"] = serde_json::json!(sp);
        }
        if let Some(ref tr) = transcript_out {
            result["youtube_transcript"] = serde_json::json!(tr);
        }
        if let Some(ref pa) = page_assets_out {
            result["page_assets"] = pa.clone();
        }
        if let Some(ref tbl) = table_out {
            result["table"] = tbl.clone();
        }
        if page_visually_unchanged {
            result["page_visually_unchanged"] = serde_json::json!(true);
        }
        if let Some(ref vurl) = vision_data_url {
            result["_vision_image_data_url"] = serde_json::json!(vurl);
        }
        if captcha {
            result["captcha_hint"] = serde_json::json!(
                "CAPTCHA detected. Ask the user to solve it in the Live Browser (or switch to https://duckduckgo.com for web search)."
            );
        }
        Ok(ToolOutput::ok(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_node(id: u32, role: &str, name: &str, value: &str) -> AxTreeNode {
        AxTreeNode {
            id,
            depth: 1,
            role: role.to_owned(),
            name: name.to_owned(),
            value: value.to_owned(),
            focused: false,
            settable: role == "text entry area",
            stable_key: format!("k:{id}"),
            backend_node_id: Some(i64::from(id)),
            oopif_ws_url: None,
            oopif_url: None,
            cached_xy: None,
        }
    }

    fn mk_snap(url: &str, nodes: Vec<AxTreeNode>, focused_id: Option<u32>) -> AxTreeSnapshot {
        let mut by_id = HashMap::new();
        let mut key_to_id = HashMap::new();
        for n in &nodes {
            by_id.insert(n.id, n.clone());
            key_to_id.insert(n.stable_key.clone(), n.id);
        }
        AxTreeSnapshot {
            url: url.to_owned(),
            title: "Test Page".to_owned(),
            tab_label: "1".to_owned(),
            next_id: 100,
            nodes,
            by_id,
            key_to_id,
            focused_id,
        }
    }

    #[test]
    fn removed_ranges_collapse_consecutive_ids() {
        assert_eq!(format_removed_ranges(vec![122]), "122");
        assert_eq!(
            format_removed_ranges(vec![14, 12, 13, 15, 22, 30, 31]),
            "12-15, 22, 30-31"
        );
    }

    #[test]
    fn browser_cua_definition_requires_approval() {
        let def = BrowserCuaTool.definition();
        assert_eq!(def.name, "browser.cua");
        assert!(
            def.requires_approval,
            "browser.cua types/clicks in a persistent logged-in profile and must be approval-gated like browser.eval"
        );
        assert!(def.mutates);
    }

    #[test]
    fn diff_emits_removed_added_changed_and_focused() {
        let prev = mk_snap(
            "https://example.test/chat",
            vec![
                mk_node(1, "text entry area", "chat-input", ""),
                mk_node(2, "button", "Senden", ""),
                mk_node(3, "text", "Loading...", ""),
            ],
            Some(1),
        );
        let curr = mk_snap(
            "https://example.test/chat",
            vec![
                mk_node(1, "text entry area", "chat-input", "Hallo Welt"),
                mk_node(2, "button", "Senden", ""),
                mk_node(4, "text", "Nachricht gesendet", ""),
            ],
            Some(1),
        );
        let diff = diff_ax_snapshots(Some(&prev), &curr, false);
        assert!(diff.contains("Removed element IDs: 3"), "diff={diff}");
        assert!(
            diff.contains("~\t\t1 text entry area (settable) chat-input"),
            "diff={diff}"
        );
        assert!(
            diff.contains("+\t\t4 text Nachricht gesendet"),
            "diff={diff}"
        );
        assert!(
            diff.contains("The focused UI element is 1 text entry area (settable)"),
            "diff={diff}"
        );
        assert!(
            !diff.contains("2 button Senden"),
            "unchanged node must be omitted: {diff}"
        );
    }

    #[test]
    fn diff_resets_to_full_tree_on_url_change() {
        let prev = mk_snap(
            "https://example.test/a",
            vec![mk_node(1, "link", "A", "")],
            None,
        );
        let curr = mk_snap(
            "https://example.test/b",
            vec![mk_node(1, "button", "B", "")],
            None,
        );
        let out = diff_ax_snapshots(Some(&prev), &curr, false);
        assert!(!out.contains("diff from the previous"));
        assert!(out.contains("1 button B"));
    }

    #[test]
    fn parse_key_combo_handles_xdotool_modifiers_and_special_keys() {
        let ret = parse_key_combo("Return");
        assert_eq!(ret.key, "Enter");
        assert_eq!(ret.vk, 13);
        assert_eq!(ret.modifiers, 0);

        let sel_all = parse_key_combo("ctrl+a");
        assert_eq!(sel_all.key, "a");
        assert_eq!(sel_all.code, "KeyA");
        assert_eq!(sel_all.modifiers, 2);

        let copy = parse_key_combo("super+c");
        assert_eq!(copy.modifiers, 4);
        assert_eq!(copy.code, "KeyC");

        let backtab = parse_key_combo("shift+Tab");
        assert_eq!(backtab.key, "Tab");
        assert_eq!(backtab.modifiers, 8);
    }

    #[tokio::test]
    async fn cua_hard_error_keeps_prior_results_and_marks_rest_not_executed() {
        use futures::{SinkExt, StreamExt};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::Message;

        let _guard = crate::builtins::browser_session::fake_shared_lock()
            .lock()
            .await;
        // Fake CDP server: answers every call (empty result, empty AX
        // tree, empty-string evaluates) so the batch can run headless.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake cdp");
        let addr = listener.local_addr().expect("fake cdp addr");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream)
                        .await
                        .expect("fake cdp ws accept");
                    while let Some(Ok(Message::Text(txt))) = ws.next().await {
                        let req: serde_json::Value = serde_json::from_str(&txt).expect("cdp json");
                        let Some(id) = req.get("id").and_then(|v| v.as_i64()) else {
                            continue;
                        };
                        let result = match req.get("method").and_then(|v| v.as_str()) {
                            Some("Runtime.evaluate") => serde_json::json!({
                                "result": {"type": "string", "value": ""}
                            }),
                            Some("Accessibility.getFullAXTree") => {
                                serde_json::json!({"nodes": []})
                            }
                            _ => serde_json::json!({}),
                        };
                        let _ = ws
                            .send(Message::Text(
                                serde_json::json!({"id": id, "result": result})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                });
            }
        });

        let ws_url = format!("ws://{addr}/devtools/page/fake");
        crate::builtins::browser_session::plant_fake_shared_session(&ws_url)
            .await
            .expect("plant fake shared session");
        let ctx = ToolContext {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            session_id: "cua-stub-test".into(),
        };
        let out = tokio::time::timeout(
            Duration::from_secs(30),
            BrowserCuaTool.run(
                &ctx,
                serde_json::json!({"actions": [
                    {"type": "get_state"},
                    {"type": "click", "target": 42},
                    {"type": "wait", "ms": 10},
                    {"type": "get_state"}
                ]}),
            ),
        )
        .await
        .expect("batch must not hang")
        .expect("hard error inside a batch returns output, not a tool error");
        let _ = crate::builtins::browser_session::web_browser_close("shared");

        let log = out.content["actions_executed"]
            .as_array()
            .expect("actions_executed array");
        assert_eq!(log.len(), 4, "log: {log:?}");
        assert_eq!(log[0]["type"], "get_state", "action 1 result kept: {log:?}");
        assert_eq!(log[1]["type"], "click");
        assert_eq!(log[1]["status"], "error", "action 2 error entry: {log:?}");
        assert!(
            log[1]["error"].as_str().is_some_and(|e| !e.is_empty()),
            "action 2 carries the error: {log:?}"
        );
        assert_eq!(log[2]["status"], "not_executed", "action 3 halted: {log:?}");
        assert_eq!(log[3]["status"], "not_executed", "action 4 halted: {log:?}");
        assert!(
            out.content["error"].as_str().is_some_and(|e| !e.is_empty()),
            "top-level error present: {}",
            out.content
        );
        assert_eq!(out.content["untrusted_page_content"], true);
    }

    /// Fake-CDP cua run (TOOLS-5): the point-label evaluate answers
    /// `point_label`, the DOM-string resolve answers a long delete
    /// label; mouse presses and evaluate expressions are recorded.
    async fn run_cua_gate_case(
        actions: serde_json::Value,
        point_label: &str,
    ) -> (serde_json::Value, usize, Vec<String>) {
        use futures::{SinkExt, StreamExt};
        use std::sync::{Arc as StdArc, Mutex as StdMutex};
        use tokio::net::TcpListener;
        use tokio_tungstenite::tungstenite::Message;

        let _guard = crate::builtins::browser_session::fake_shared_lock()
            .lock()
            .await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let pressed = StdArc::new(StdMutex::new(0usize));
        let exprs = StdArc::new(StdMutex::new(Vec::<String>::new()));
        let pressed_srv = StdArc::clone(&pressed);
        let exprs_srv = StdArc::clone(&exprs);
        let point_label = point_label.to_owned();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let pressed_c = StdArc::clone(&pressed_srv);
                let exprs_c = StdArc::clone(&exprs_srv);
                let pl = point_label.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(txt))) = ws.next().await {
                        let Ok(req) = serde_json::from_str::<serde_json::Value>(&txt) else {
                            continue;
                        };
                        let Some(id) = req.get("id").and_then(|v| v.as_i64()) else {
                            continue;
                        };
                        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                        if method == "Input.dispatchMouseEvent"
                            && req.pointer("/params/type").and_then(|v| v.as_str())
                                == Some("mousePressed")
                            && let Ok(mut g) = pressed_c.lock()
                        {
                            *g += 1;
                        }
                        let result = match method {
                            "Runtime.evaluate" => {
                                let expr = req
                                    .pointer("/params/expression")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_owned();
                                if let Ok(mut g) = exprs_c.lock() {
                                    g.push(expr.clone());
                                }
                                let value = if expr.contains("elementFromPoint") {
                                    pl.clone()
                                } else if expr.contains("querySelector") {
                                    serde_json::json!({
                                        "x": 100.0, "y": 100.0,
                                        "label": "Are you absolutely sure you want to delete this item?"
                                    })
                                    .to_string()
                                } else {
                                    String::new()
                                };
                                serde_json::json!({"result": {"type": "string", "value": value}})
                            }
                            "Accessibility.getFullAXTree" => {
                                serde_json::json!({"nodes": []})
                            }
                            _ => serde_json::json!({}),
                        };
                        let _ = ws
                            .send(Message::Text(
                                serde_json::json!({"id": id, "result": result})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                });
            }
        });
        let ws_url = format!("ws://{addr}/devtools/page/fake");
        crate::builtins::browser_session::plant_fake_shared_session(&ws_url)
            .await
            .expect("plant fake shared");
        let ctx = ToolContext {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            session_id: "cua-gate-test".into(),
        };
        let out = tokio::time::timeout(
            Duration::from_secs(30),
            BrowserCuaTool.run(&ctx, serde_json::json!({"actions": actions})),
        )
        .await
        .expect("batch must not hang")
        .expect("gate case must return output");
        let _ = crate::builtins::browser_session::web_browser_close("shared");
        let pressed_count = pressed.lock().map(|g| *g).unwrap_or(0);
        let expr_list = exprs.lock().map(|g| g.clone()).unwrap_or_default();
        // Hold the serializing guard until the session is closed.
        drop(_guard);
        (out.content, pressed_count, expr_list)
    }

    #[tokio::test]
    async fn cua_coordinate_click_is_gated_by_element_label() {
        let (content, pressed, _) = run_cua_gate_case(
            serde_json::json!([{"type": "click", "target": [100, 100]}]),
            "Delete everything",
        )
        .await;
        assert_eq!(
            content["needs_confirmation"],
            serde_json::json!(true),
            "coordinate click on a Delete element must gate: {content}"
        );
        assert_eq!(pressed, 0, "gated click must not press the mouse");
    }

    #[tokio::test]
    async fn cua_focus_click_in_type_text_is_gated() {
        let (content, pressed, _) = run_cua_gate_case(
            serde_json::json!([{
                "type": "type_text", "text": "hello", "target": [100, 100]
            }]),
            "Delete everything",
        )
        .await;
        assert_eq!(
            content["needs_confirmation"],
            serde_json::json!(true),
            "focus click on a Delete element must gate: {content}"
        );
        assert_eq!(pressed, 0, "gated focus click must not press the mouse");
    }

    #[tokio::test]
    async fn cua_dom_label_is_not_truncated_before_gating() {
        let (content, _pressed, exprs) = run_cua_gate_case(
            serde_json::json!([{"type": "click", "target": "Delete item"}]),
            "",
        )
        .await;
        assert_eq!(content["needs_confirmation"], serde_json::json!(true));
        assert!(
            exprs.iter().any(|e| e.contains("slice(0,260)")),
            "DOM resolve must keep a long label for gating: {exprs:?}"
        );
        assert!(
            !exprs.iter().any(|e| e.contains("slice(0,28)")),
            "the 28-char truncation must be gone: {exprs:?}"
        );
    }
}
