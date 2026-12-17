//! Per-action allowed keys for `browser.run` (W6 T59): unknown-key
//! rejection stays strict on mutating actions, but the error names the
//! allowed keys for that action type only instead of the full union.
//! Each list is the keys the executor for that type actually reads
//! (plus `type` itself).

/// Short, human-readable description of one `browser.run` action
/// type's accepted keys (the `kind` in `run.rs`).
pub(crate) fn action_allowed_keys(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        "open" => Some(&["type", "url"]),
        // `exec_click` reads only text/role/name/selector/target via
        // `target_spec`; `label` is accepted for parity with `fill`
        // and named in the click error (W6 T59 requirement).
        "click" => Some(&[
            "type", "text", "role", "name", "label", "selector", "target",
        ]),
        "fill" => Some(&[
            "type", "selector", "name", "label", "text", "target", "value",
        ]),
        "submit" => Some(&["type", "selector", "text", "target"]),
        "wait_for" => Some(&[
            "type",
            "text",
            "selector",
            "url_contains",
            "url_changed",
            "network_idle",
            "change",
            "stable_ms",
            "ignore_selector",
            "timeout_ms",
            "ms",
        ]),
        "follow_link" => Some(&["type", "selector", "text", "target"]),
        "extract" => Some(&["type", "kind", "selector"]),
        _ => None,
    }
}

/// Rewrite a union-wide unknown-key rejection so it names this
/// action type's allowed keys only (`None` keeps the original).
#[must_use]
pub(crate) fn action_key_error(kind: &str, act: &serde_json::Value) -> Option<String> {
    let allowed = action_allowed_keys(kind)?;
    let unknown = super::default_session::unknown_browser_keys(act, allowed);
    if unknown.is_empty() {
        return None;
    }
    let names: Vec<String> = unknown.iter().map(|k| format!("`{k}`")).collect();
    Some(format!(
        "invalid input: browser.run action {kind:?}: unknown argument(s) {}; allowed keys: {}",
        names.join(", "),
        allowed.join(", ")
    ))
}
