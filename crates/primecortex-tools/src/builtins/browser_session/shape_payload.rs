//! Shaped browser payloads (W5 T41): the `outline` rendering
//! plus the open/run/wait payload appliers. See `shape` for
//! the shape switch itself.
use super::digest::{DIGEST_MAX_FRAME_TEXT_CHARS, DIGEST_MAX_FRAMES};
use super::frame_parity::state_with_digest_frames;
use super::shape::frame_path_of;
use super::wait_change::{WAIT_NO_CHANGE_HINT, current_wait_digest};
use super::*;
use crate::builtins::browser_cua::{AxTreeSnapshot, build_ax_snapshot};

/// Collapse a page-controlled name for outline lines.
fn outline_name(raw: &str) -> String {
    strip_control_chars(raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(120)
        .collect()
}

fn field_str<'a>(v: &'a serde_json::Value, key: &str) -> &'a str {
    v.get(key).and_then(|x| x.as_str()).unwrap_or_default()
}

fn heading_level_for(name: &str, digest_text: &str) -> Option<usize> {
    for line in digest_text.lines() {
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) {
            // SAFETY-UTF8: `hashes` counts leading `#` chars (1 byte
            // each), so byte offset `hashes` is a boundary.
            #[allow(clippy::string_slice)]
            let rest = line[hashes..].trim();
            if rest.eq_ignore_ascii_case(name) {
                return Some(hashes);
            }
        }
    }
    None
}

fn trimmed_field_str<'a>(v: &'a serde_json::Value, key: &str) -> &'a str {
    field_str(v, key).trim()
}

fn link_href_for(name: &str, digest: &serde_json::Value) -> Option<String> {
    let links = digest.get("links").and_then(|v| v.as_array())?;
    let exact = links
        .iter()
        .find(|l| trimmed_field_str(l, "text").eq_ignore_ascii_case(name));
    let loose = links.iter().find(|l| {
        !name.is_empty()
            && trimmed_field_str(l, "text")
                .to_ascii_lowercase()
                .contains(&name.to_ascii_lowercase())
    });
    exact
        .or(loose)
        .map(|l| field_str(l, "href"))
        .filter(|h| !h.is_empty())
        .map(ToOwned::to_owned)
}

fn field_for(name: &str, digest: &serde_json::Value) -> Option<(String, String, String)> {
    let forms = digest.get("forms").and_then(|v| v.as_array())?;
    let matches = |f: &serde_json::Value| {
        field_str(f, "label").trim().eq_ignore_ascii_case(name)
            || field_str(f, "name").trim().eq_ignore_ascii_case(name)
    };
    for form in forms {
        if let Some(fields) = form.get("fields").and_then(|v| v.as_array())
            && let Some(field) = fields.iter().find(|f| matches(f))
        {
            let get = |k: &str| field_str(field, k).trim().to_owned();
            return Some((get("name"), get("label"), get("type")));
        }
    }
    None
}

/// Render the `outline` shape from a stored AX snapshot and the
/// capped digest: one line per node,
/// `{indent}{role} "name" [level=N] [href="…"] [field name="…"
/// type="…"] [value="…"] [#<cua-id>]`, then same-origin frame
/// blocks. Roles are mapped to the names `browser.run` resolves
/// (`text entry area` → `textbox`, `search box` → `searchbox`).
/// Pure: unit-tested without a browser.
#[must_use]
pub(crate) fn render_outline(snap: &AxTreeSnapshot, digest: &serde_json::Value) -> String {
    let digest_text = field_str(digest, "text");
    let mut lines: Vec<String> = Vec::new();
    let mut total = 0usize;
    let push = |lines: &mut Vec<String>, total: &mut usize, line: String| {
        if !lines.is_empty() && *total + line.len() + 1 > OUTLINE_MAX_CHARS {
            return false;
        }
        *total += line.len() + 1;
        lines.push(line);
        true
    };
    for node in snap.nodes.iter().take(OUTLINE_MAX_NODES) {
        let role = match node.role.as_str() {
            "text entry area" => "textbox",
            "search box" => "searchbox",
            other => other,
        };
        let name = outline_name(&node.name);
        let mut line = format!("{}{role}", "  ".repeat(usize::from(node.depth.min(4))));
        if !name.is_empty() {
            line.push_str(&format!(" {name:?}"));
        }
        if role == "heading"
            && let Some(level) = heading_level_for(&name, digest_text)
        {
            line.push_str(&format!(" [level={level}]"));
        }
        if role == "link"
            && let Some(href) = link_href_for(&name, digest)
        {
            line.push_str(&format!(" [href={:?}]", strip_control_chars(&href)));
        }
        if let Some((fname, flabel, ftype)) = field_for(&name, digest) {
            if !fname.is_empty() {
                line.push_str(&format!(" [field name={fname:?} type={ftype:?}]"));
            } else {
                line.push_str(&format!(" [field label={flabel:?} type={ftype:?}]"));
            }
        }
        if node.settable && !node.value.is_empty() && node.value != node.name {
            let value: String = strip_control_chars(&node.value).chars().take(80).collect();
            line.push_str(&format!(" [value={value:?}]"));
        }
        line.push_str(&format!(" [#{}]", node.id));
        if !push(&mut lines, &mut total, line) {
            break;
        }
    }
    let frames = digest.get("frames").and_then(|v| v.as_array());
    if let Some(frames) = frames {
        for frame in frames.iter().take(DIGEST_MAX_FRAMES) {
            if frame.get("same_origin").and_then(|v| v.as_bool()) != Some(true) {
                continue;
            }
            let text = field_str(frame, "text");
            if text.trim().is_empty() {
                continue;
            }
            let src = field_str(frame, "src");
            let marker = format!("[frame {}]", frame_path_of(src));
            if !push(&mut lines, &mut total, marker) {
                break;
            }
            let body: String = strip_control_chars(text)
                .chars()
                .take(DIGEST_MAX_FRAME_TEXT_CHARS)
                .collect();
            let mut stop = false;
            for frame_line in body.lines() {
                if !push(&mut lines, &mut total, frame_line.to_owned()) {
                    stop = true;
                    break;
                }
            }
            if stop || !push(&mut lines, &mut total, "[/frame]".to_owned()) {
                break;
            }
        }
    }
    lines.join("\n")
}

/// Build the outline (and the digest it is enriched from) for the
/// session's current page, storing the AX snapshot on the session
/// so the outline's `[#id]` refs resolve in `browser.cua`.
pub(crate) async fn build_page_outline_and_digest(
    sess: &mut BrowserSession,
) -> (String, serde_json::Value) {
    let snap = build_ax_snapshot(sess, OUTLINE_MAX_NODES).await;
    sess.last_ax_snapshot = Some(snap.clone());
    let digest = build_page_digest(sess)
        .await
        .unwrap_or_else(|| cap_digest(serde_json::json!({})));
    let outline = render_outline(&snap, &digest);
    (outline, digest)
}

/// The shaped final extraction for `browser.run`: the bounded
/// digest in `full`/`lean`, the outline in `outline`.
pub(crate) async fn shaped_extraction(
    sess: &mut BrowserSession,
    resolved: &ResolvedResultShape,
) -> serde_json::Value {
    if resolved.shape == ResultShape::Outline {
        let (outline, _digest) = build_page_outline_and_digest(sess).await;
        serde_json::json!({
            "kind": "outline", "outline": outline, "untrusted_page_content": true,
        })
    } else {
        let digest = build_page_digest(sess)
            .await
            .unwrap_or_else(|| cap_digest(serde_json::json!({})));
        serde_json::json!({"kind": "digest", "digest": digest})
    }
}

/// Shape a `browser.wait` payload / `wait_for` action entry:
/// `full`/`lean` carry `digest`, `outline` carries `outline`
/// instead. The no-change hint is a `full`-only field (unless the
/// `+hint` modifier fires on an empty page); `lean`/`outline`
/// add top-level `untrusted_page_content`.
pub(crate) async fn apply_wait_shape(
    entry: &mut serde_json::Value,
    sess: &mut BrowserSession,
    resolved: &ResolvedResultShape,
    change_timed_out: bool,
) {
    match resolved.shape {
        ResultShape::Outline => {
            let (outline, digest) = build_page_outline_and_digest(sess).await;
            let empty = outline.trim().is_empty() && digest_text_is_empty(&digest);
            entry["outline"] = serde_json::json!(outline);
            entry["untrusted_page_content"] = serde_json::json!(true);
            if resolved.short_hint && empty {
                entry["hint"] = serde_json::json!(SHORT_EMPTY_HINT);
            }
        }
        ResultShape::Full | ResultShape::Lean => {
            let digest = current_wait_digest(sess).await;
            let empty = digest_text_is_empty(&digest);
            entry["digest"] = digest;
            if resolved.shape == ResultShape::Lean {
                entry["untrusted_page_content"] = serde_json::json!(true);
            }
            if change_timed_out && resolved.shape == ResultShape::Full && !resolved.short_hint {
                entry["hint"] = serde_json::json!(WAIT_NO_CHANGE_HINT);
            } else if resolved.short_hint && empty {
                entry["hint"] = serde_json::json!(SHORT_EMPTY_HINT);
            }
        }
    }
}

/// Add the top-level safety fields (`untrusted_page_content` and
/// `captcha_detected` over url/title/text) to a shaped payload.
pub(crate) fn add_safety_fields(payload: &mut serde_json::Value, text: &str) {
    let url = field_str(payload, "url").to_owned();
    let title = field_str(payload, "title").to_owned();
    payload["untrusted_page_content"] = serde_json::json!(true);
    payload["captcha_detected"] = serde_json::json!(detect_captcha_challenge(&url, &title, text));
}

/// Apply the resolved shape to a `browser.open` payload whose
/// `session`/`url`/`title` base keys are already present:
/// `full` adds `state`/`hint`/`digest` (today's payload, with the
/// short hint replacing the long one under `+hint`), `lean` adds
/// `digest` plus safety fields, `outline` adds the outline plus
/// safety fields. No `state`/`hint` is emitted outside `full`
/// except the empty-page short hint under `+hint`.
pub(crate) fn apply_open_shape(
    payload: &mut serde_json::Value,
    resolved: &ResolvedResultShape,
    ax_state: String,
    digest: Option<serde_json::Value>,
    outline: Option<String>,
) {
    match resolved.shape {
        ResultShape::Full => {
            // Parity (W6 T59): `state` carries the same same-origin
            // frame blocks as `digest.frames`.
            let ax_state = match digest.as_ref().and_then(|d| d.get("frames")) {
                Some(frames) => state_with_digest_frames(&ax_state, frames),
                None => ax_state,
            };
            payload["state"] = serde_json::json!(ax_state);
            let empty = digest.as_ref().is_none_or(digest_text_is_empty);
            if resolved.short_hint {
                if empty {
                    payload["hint"] = serde_json::json!(SHORT_EMPTY_HINT);
                }
            } else {
                payload["hint"] = serde_json::json!(FULL_OPEN_HINT);
            }
            if let Some(digest) = digest {
                payload["digest"] = digest;
            }
        }
        ResultShape::Lean => {
            let text = digest
                .as_ref()
                .map_or_else(String::new, |d| field_str(d, "text").to_owned());
            let empty = text.trim().is_empty();
            if let Some(digest) = digest {
                payload["digest"] = digest;
            }
            add_safety_fields(payload, &text);
            if resolved.short_hint && empty {
                payload["hint"] = serde_json::json!(SHORT_EMPTY_HINT);
            }
        }
        ResultShape::Outline => {
            let outline = outline.unwrap_or_default();
            let empty = outline.trim().is_empty();
            payload["outline"] = serde_json::json!(outline);
            add_safety_fields(payload, &outline);
            if resolved.short_hint && empty {
                payload["hint"] = serde_json::json!(SHORT_EMPTY_HINT);
            }
        }
    }
}
