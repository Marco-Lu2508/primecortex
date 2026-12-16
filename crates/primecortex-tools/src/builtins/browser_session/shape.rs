//! Switchable `browser.open` / `browser.run` / `browser.wait`
//! result shapes (W5 T41), selected by
//! `PRIMECORTEX_BROWSER_RESULT_SHAPE` (env) or the equivalent
//! `browser_result_shape` key in `<data_dir>/harness.json`
//! (env wins). Accepted values: `full` (default, today's payload:
//! AX `state`, bounded `digest`, long `hint`), `lean` (`digest`
//! only, plus `url`/`title`/`session` and the safety fields
//! `untrusted_page_content`, `captcha_detected`, `consent_banner`
//! and `warnings` where the tool carries them), `outline` (an
//! AX-style outline string instead of the digest — one line per
//! node with role, name, link href, heading level, form-field
//! name/type and the numeric `[#id]` ref the stored AX snapshot
//! resolves for `browser.cua`; `browser.run` uses the role+name
//! and field name on the line), and the `+hint` modifier
//! (`lean+hint`, `full+hint`, `outline+hint`): a one-line hint of
//! at most 120 chars emitted only when the page text is empty.
//! With `+hint` on `full`, the short hint replaces the long one.
//! Unknown values fall back to `full` and add a `warnings` entry
//! to the shaped payloads. Same-origin frame text is inlined in
//! the outline and in `digest.text` (`full`/`lean`) between
//! `[frame <src-path>]` and `[/frame]` markers.
use super::digest::DIGEST_MAX_TEXT_CHARS;
use super::*;

/// Env switch for the browser result shape.
pub(crate) const BROWSER_RESULT_SHAPE_ENV: &str = "PRIMECORTEX_BROWSER_RESULT_SHAPE";
/// Config key equivalent to [`BROWSER_RESULT_SHAPE_ENV`]:
/// `browser_result_shape` in `<data_dir>/harness.json` (the nested
/// `browser.result_shape` / `browser.browser_result_shape` forms
/// are also accepted).
pub(crate) const BROWSER_RESULT_SHAPE_CONFIG_KEY: &str = "browser_result_shape";
/// The long `browser.open` hint carried by the `full` shape.
pub(crate) const FULL_OPEN_HINT: &str = "The bounded `digest` (text, links, forms, same-origin frames) usually names the next link or field directly — prefer following a digest link / `follow_link`, one `browser.run` call (open/click/fill/submit/wait_for/extract), `browser.wait {change:true}` for delayed content, or `browser.find` for bounded same-origin site search over step-by-step polling and coordinate clicks. Use AX `state` refs with `browser.cua` only as the fallback for canvas or non-DOM UIs.";
/// One-line hint for the `+hint` modifier, emitted only when the
/// page text is empty or whitespace (≤ 120 chars).
pub(crate) const SHORT_EMPTY_HINT: &str = "No visible page text yet; it may still be loading — try browser.wait {change:true} or re-open.";
/// Max AX nodes rendered into an outline (the `browser.open` AX cap).
pub(crate) const OUTLINE_MAX_NODES: usize = 150;
/// Max total chars of an outline string.
pub(crate) const OUTLINE_MAX_CHARS: usize = 4_000;

/// One browser result shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResultShape {
    /// Today's payload: AX `state` + `digest` + long `hint` (default).
    Full,
    /// `digest` only, plus url/title/session and safety fields.
    Lean,
    /// AX outline string instead of the digest; no `hint`.
    Outline,
}

/// A resolved shape selection plus its parse warning, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedResultShape {
    /// The base shape payloads are shaped with.
    pub(crate) shape: ResultShape,
    /// The `+hint` modifier: emit [`SHORT_EMPTY_HINT`] on empty pages.
    pub(crate) short_hint: bool,
    /// Set when the raw value was unknown (fallback `full`).
    pub(crate) warning: Option<String>,
}

impl ResolvedResultShape {
    fn full(short_hint: bool) -> Self {
        Self {
            shape: ResultShape::Full,
            short_hint,
            warning: None,
        }
    }

    /// Parse one raw value (`full` | `lean` | `outline`, optionally
    /// `+hint`); `source` names where it came from in warnings.
    /// Pure: unit-tested without env or files.
    pub(crate) fn parse_raw(raw: Option<&str>, source: &str) -> Self {
        let Some(raw) = raw.filter(|v| !v.trim().is_empty()) else {
            return Self::full(false);
        };
        let mut shape: Option<ResultShape> = None;
        let mut short_hint = false;
        let mut known = true;
        for token in raw.split('+') {
            match token.trim().to_ascii_lowercase().as_str() {
                "full" => known &= shape.replace(ResultShape::Full).is_none(),
                "lean" => known &= shape.replace(ResultShape::Lean).is_none(),
                "outline" => known &= shape.replace(ResultShape::Outline).is_none(),
                "hint" | "short" | "hint=short" => short_hint = true,
                _ => known = false,
            }
        }
        if !known {
            return Self {
                shape: ResultShape::Full,
                short_hint: false,
                warning: Some(format!(
                    "unknown browser result shape {raw:?} in {source}; using full \
                     (accepted: full, lean, outline, full+hint, lean+hint, outline+hint)"
                )),
            };
        }
        Self {
            shape: shape.unwrap_or(ResultShape::Full),
            short_hint,
            warning: None,
        }
    }

    /// Resolve env over config: a non-empty env value wins (even
    /// an unknown one, which falls back to `full` with a warning);
    /// otherwise the config value applies. Pure.
    pub(crate) fn resolve(env: Option<&str>, config: Option<&str>) -> Self {
        if env.is_some_and(|v| !v.trim().is_empty()) {
            Self::parse_raw(env, BROWSER_RESULT_SHAPE_ENV)
        } else {
            Self::parse_raw(
                config,
                &format!("harness.json {BROWSER_RESULT_SHAPE_CONFIG_KEY}"),
            )
        }
    }
}

/// The `browser_result_shape` config value from
/// `<data_dir>/harness.json`, when that file exists and carries
/// the key (top-level `browser_result_shape`, or nested under
/// `browser`). Mirrors the data-dir resolution browser profiles
/// use (`PRIMECORTEX_DATA_DIR`, then `XDG_DATA_HOME`, then
/// `<cwd>/primecortex-data`).
fn config_result_shape() -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let data_dir = resolve_browser_data_dir(
        std::env::var_os("PRIMECORTEX_DATA_DIR"),
        std::env::var_os("XDG_DATA_HOME"),
        &cwd,
    );
    let path = data_dir.join("harness.json");
    if !path.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let nested = parsed.get("browser").and_then(|b| {
        b.get("result_shape")
            .or_else(|| b.get(BROWSER_RESULT_SHAPE_CONFIG_KEY))
    });
    parsed
        .get(BROWSER_RESULT_SHAPE_CONFIG_KEY)
        .or(nested)
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
}

/// The live result shape: env `PRIMECORTEX_BROWSER_RESULT_SHAPE`
/// first, then the `browser_result_shape` config key, else `full`.
#[must_use]
pub(crate) fn current_result_shape() -> ResolvedResultShape {
    ResolvedResultShape::resolve(
        std::env::var(BROWSER_RESULT_SHAPE_ENV).ok().as_deref(),
        config_result_shape().as_deref(),
    )
}

/// Merge the shape parse warning (if any) into a payload's
/// `warnings` array.
pub(crate) fn add_shape_warning(payload: &mut serde_json::Value, warning: &Option<String>) {
    let Some(warning) = warning else { return };
    match payload.get_mut("warnings") {
        Some(serde_json::Value::Array(arr)) => arr.push(serde_json::json!(warning)),
        _ => {
            payload["warnings"] = serde_json::json!([warning]);
        }
    }
}

/// Whether a capped digest carries no visible text.
#[must_use]
pub(crate) fn digest_text_is_empty(digest: &serde_json::Value) -> bool {
    digest
        .get("text")
        .and_then(|v| v.as_str())
        .is_none_or(|t| t.trim().is_empty())
}

/// The path component of a frame `src` (`/inner` for
/// `https://example.com/inner?x=1`); the src itself when it has
/// no path. Used by the `[frame <src-path>]` inline markers.
#[must_use]
pub(crate) fn frame_path_of(src: &str) -> String {
    let trimmed = src.trim();
    let after_host = match trimmed.find("://") {
        // SAFETY-UTF8: `i + 3` crosses the ASCII `://` found by `find`.
        #[allow(clippy::string_slice)]
        Some(i) => &trimmed[i + 3..],
        None => trimmed,
    };
    let path = match after_host.find('/') {
        // SAFETY-UTF8: `i` is the byte index of `/` in `after_host` per
        // `find` on the same string.
        #[allow(clippy::string_slice)]
        Some(i) => &after_host[i..],
        None => after_host,
    };
    path.split(['?', '#'])
        .next()
        .unwrap_or(path)
        .chars()
        .take(300)
        .collect()
}

/// `digest.text` with same-origin frame blocks inlined: each
/// same-origin frame with text gains a
/// `[frame <src-path>]` … `[/frame]` block (appended at the end
/// when the page JS did not already inline it at the frame's
/// position), in addition to `digest.frames`. The total stays
/// within the shared [`DIGEST_MAX_TEXT_CHARS`] cap.
#[must_use]
pub(crate) fn text_with_inline_frames(text: &str, frames: &[serde_json::Value]) -> String {
    let mut out = strip_control_chars(text);
    for frame in frames {
        if frame.get("same_origin").and_then(|v| v.as_bool()) != Some(true) {
            continue;
        }
        let frame_text = frame
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim();
        if frame_text.is_empty() {
            continue;
        }
        let src = frame
            .get("src")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let marker = format!("[frame {}]", frame_path_of(src));
        if out.contains(&marker) {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&marker);
        out.push('\n');
        out.push_str(frame_text);
        out.push_str("\n[/frame]");
    }
    out.chars().take(DIGEST_MAX_TEXT_CHARS).collect()
}

/// Attach consent-report refs from the session's stored AX
/// snapshot (`[#id]` outline refs) and remember the report.
pub(crate) fn attach_consent_refs_from_snapshot(
    sess: &mut BrowserSession,
    report: &mut ConsentReport,
) {
    let cands: Vec<(String, String)> =
        sess.last_ax_snapshot
            .as_ref()
            .map_or_else(Vec::new, |snap| {
                snap.nodes
                    .iter()
                    .map(|n| (n.name.clone(), n.id.to_string()))
                    .collect()
            });
    attach_refs_by_name(report, &cands);
    sess.last_consent_banner = Some(report.clone());
}
