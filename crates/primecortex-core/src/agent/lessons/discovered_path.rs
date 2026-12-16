//! Pattern-(c) navigation structure (T35 item 1): a long
//! exploration teaches only when the route can be named —
//! browser link texts + answer-page path pattern, or workspace
//! files/commands of the final successful calls. Tool names
//! alone are never structure: no links/targets, no lesson.
//! Shape encodings: browser `"{head} → '{link}' @ {pattern}"`
//! (numeric link texts render `<n>`), workspace `file|cmd:…`.

use primecortex_types::Message;

use super::super::*;
use super::discovered_detect::content_text;
use super::discovered_links::{links_of, local_path_pattern, render_link_text};
use super::discovered_shape::title_from_text;
use super::subtraj::{arg_command, subtraj_check_signal};

/// Tool-result map of the turn slice (call id → verdict+content).
fn results_map(
    history: &[Message],
    start: usize,
) -> std::collections::HashMap<String, (bool, &serde_json::Value)> {
    let mut results = std::collections::HashMap::new();
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolResult {
                tool_call_id,
                content,
                is_error,
                ..
            } = part
            {
                results
                    .entry(tool_call_id.clone())
                    .or_insert((*is_error, content));
            }
        }
    }
    results
}

fn find_url_str(value: &serde_json::Value, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match value {
        serde_json::Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            (lower.starts_with("http://") || lower.starts_with("https://")).then(|| s.clone())
        }
        serde_json::Value::Array(items) => items.iter().find_map(|v| find_url_str(v, depth + 1)),
        serde_json::Value::Object(map) => map.values().find_map(|v| find_url_str(v, depth + 1)),
        _ => None,
    }
}

fn url_of(arguments: &serde_json::Value, content: &serde_json::Value) -> Option<String> {
    for key in ["url", "input", "href", "target"] {
        if let Some(url) = arguments
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| s.contains("://"))
        {
            return Some(url.to_owned());
        }
    }
    find_url_str(arguments, 0)
        .or_else(|| {
            content
                .get("url")
                .or_else(|| content.get("final_url"))
                .and_then(|v| v.as_str())
                .filter(|s| s.contains("://"))
                .map(str::to_owned)
        })
        .or_else(|| find_url_str(content, 0))
}

/// Click/follow link text named by a call (browser.run action
/// lists) or by its result (`follow_link` label).
fn click_text_of(arguments: &serde_json::Value, content: &serde_json::Value) -> Option<String> {
    fn scan(value: &serde_json::Value, depth: usize) -> Option<String> {
        if depth > 5 {
            return None;
        }
        match value {
            serde_json::Value::Object(map) => {
                let is_link_action = map
                    .get("type")
                    .and_then(|v| v.as_str())
                    .is_some_and(|t| t == "follow_link" || t == "click");
                if is_link_action {
                    for key in ["text", "label", "name"] {
                        if let Some(s) = map.get(key).and_then(|v| v.as_str())
                            && !s.trim().is_empty()
                        {
                            return Some(s.trim().to_owned());
                        }
                    }
                }
                map.values().find_map(|v| scan(v, depth + 1))
            }
            serde_json::Value::Array(items) => items.iter().find_map(|v| scan(v, depth + 1)),
            _ => None,
        }
    }
    scan(arguments, 0).or_else(|| scan(content, 0))
}

/// Browser navigation chain of one turn slice, when the pages
/// are connected by named links: `(shape, first browser tool)`.
/// See module docs for the shape encoding.
fn browser_chain(history: &[Message], start: usize) -> Option<(String, String)> {
    let results = results_map(history, start);
    let mut links: Vec<(String, String)> = Vec::new();
    let mut head: Option<String> = None;
    let mut steps: Vec<String> = Vec::new();
    let mut first_tool: Option<String> = None;
    let mut last_pattern: Option<String> = None;
    let mut last_url: Option<String> = None;
    for message in &history[start..] {
        for part in &message.content {
            let ContentPart::ToolCall {
                id,
                name,
                arguments,
            } = part
            else {
                continue;
            };
            if !name.to_ascii_lowercase().starts_with("browser.") {
                continue;
            }
            let Some((is_error, content)) = results.get(id) else {
                continue;
            };
            if subtraj_check_signal(*is_error, content) == Some(false) {
                continue;
            }
            if first_tool.is_none() {
                first_tool = Some(name.clone());
            }
            let dest = url_of(arguments, content);
            let clicked = click_text_of(arguments, content);
            if let Some(url) = &dest
                && last_url.as_deref() != Some(url.as_str())
            {
                let pattern = local_path_pattern(url);
                let link_text = clicked.or_else(|| {
                    links
                        .iter()
                        .find(|(_, href)| !href.is_empty() && href == url)
                        .map(|(t, _)| t.clone())
                });
                if head.is_none() {
                    let title = title_from_text(&content_text(content));
                    head = Some(if title.is_empty() {
                        pattern.clone()
                    } else {
                        title.chars().take(40).collect()
                    });
                } else if let Some(link) = link_text {
                    steps.push(render_link_text(&link));
                }
                last_pattern = Some(pattern);
                last_url = Some(url.clone());
            }
            for pair in links_of(content) {
                if !links.contains(&pair) {
                    links.push(pair);
                }
            }
        }
    }
    let (head, pattern, tool) = (head?, last_pattern?, first_tool?);
    if steps.is_empty() {
        return None;
    }
    let kept: Vec<String> = steps.iter().rev().take(3).rev().cloned().collect();
    let mut chain = vec![head];
    chain.extend(kept.iter().map(|s| format!("'{s}'")));
    Some((format!("{} @ {}", chain.join(" \u{2192} "), pattern), tool))
}

/// Workspace structure of the final successful calls: distinct
/// input files (read before any write of the same path) plus
/// complete command shapes of successful shell runs, capped.
/// Files the agent itself created/overwrote in this turn never
/// count as navigation (T37 item 4): a written path joins the
/// segment list only when a non-writing call read it *before*
/// the first write, and shell compound commands contribute
/// only their complete, well-formed segments (T37 item 2).
/// Meta/bookkeeping tools contribute nothing. `None` when no
/// informative item remains.
fn workspace_shape(history: &[Message], start: usize, cwd: &str) -> Option<String> {
    let results = results_map(history, start);
    let mut segments: Vec<String> = Vec::new();
    let mut written: Vec<String> = Vec::new();
    for message in &history[start..] {
        for part in &message.content {
            let ContentPart::ToolCall {
                id,
                name,
                arguments,
            } = part
            else {
                continue;
            };
            let Some((is_error, content)) = results.get(id) else {
                continue;
            };
            let signal = subtraj_check_signal(*is_error, content);
            if signal == Some(false) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("browser.")
                || primecortex_memory::lesson_hygiene::is_meta_tool_name(&lower)
            {
                continue;
            }
            let shell_like =
                lower == "shell.run" || lower == "code.exec" || lower.starts_with("shell.");
            if shell_like {
                // Only a shell run with an explicit pass verdict
                // contributes commands; its redirection targets
                // count as written by this turn.
                if signal == Some(true) {
                    let command = arg_command(arguments);
                    for path in super::discovered_cmd::shell_written_paths(&command, cwd) {
                        if !written.contains(&path) {
                            written.push(path);
                        }
                    }
                    for shape in super::discovered_cmd::shell_command_shapes(&command) {
                        let shaped = format!("cmd:{shape}");
                        if !segments.contains(&shaped) {
                            segments.push(shaped);
                        }
                    }
                }
                continue;
            }
            if super::discovered_cmd::is_writing_tool(&lower) {
                for path in super::inject::lesson_target_paths(arguments, cwd) {
                    if !written.contains(&path) {
                        written.push(path);
                    }
                }
                continue;
            }
            for path in super::inject::lesson_target_paths(arguments, cwd) {
                if !written.contains(&path) && !segments.contains(&path) {
                    segments.push(path);
                }
            }
        }
    }
    let kept: Vec<String> = segments.iter().rev().take(4).rev().cloned().collect();
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("|"))
    }
}

/// Navigation structure of one exploration turn (T35 item 1):
/// browser chains first, then workspace targets/commands.
/// Returns `(shape, tool)` — the tool is the first browser tool
/// for browser chains (so scoping uses the web fingerprint) and
/// `exploration` for workspace shapes.
pub(super) fn exploration_shape(history: &[Message], cwd: &str) -> Option<(String, String)> {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    if let Some(chain) = browser_chain(history, start) {
        return Some(chain);
    }
    workspace_shape(history, start, cwd).map(|shape| (shape, "exploration".to_owned()))
}
