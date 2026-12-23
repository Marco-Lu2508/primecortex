//! Window keyboard shortcuts (Windows column of the ChatGPT command
//! list). Only shell shortcuts live here; browser-tab shortcuts
//! (Ctrl+T/W/L, Alt+Left/Right, Ctrl+R with page focus) belong to
//! the browser branch, and the command menu (Ctrl+K, Ctrl+/) to the
//! design branch. Nothing here takes a shortcut away from a text
//! field: callers skip text-entry targets first.

use serde::{Deserialize, Serialize};

/// One shell shortcut action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellShortcut {
    /// Ctrl+[ or Mouse Back: browser back, else the app's history back.
    NavigateBack,
    /// Ctrl+] or Mouse Forward.
    NavigateForward,
    /// Ctrl++ / Ctrl+= / Ctrl+Numpad+.
    ZoomIn,
    /// Ctrl+- / Ctrl+Numpad-.
    ZoomOut,
    /// Ctrl+0 / Ctrl+Numpad0.
    ZoomReset,
    /// F11.
    ToggleFullscreen,
    /// Ctrl+Q.
    Quit,
    /// Ctrl+, (Settings is owned by the design branch's views; the
    /// shell only forwards it).
    OpenSettings,
    /// Ctrl+B toggle sidebar (forwarded to the UI).
    ToggleSidebar,
}

/// Zoom levels cycled by ZoomIn/ZoomOut.
pub const ZOOM_LEVELS: &[f64] = &[0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

/// Next zoom level after `current` in the given direction.
pub fn next_zoom(current: f64, up: bool) -> f64 {
    if up {
        ZOOM_LEVELS
            .iter()
            .copied()
            .find(|z| *z > current + 0.001)
            .unwrap_or(*ZOOM_LEVELS.last().unwrap_or(&1.0))
    } else {
        ZOOM_LEVELS
            .iter()
            .copied()
            .rev()
            .find(|z| *z < current - 0.001)
            .unwrap_or(*ZOOM_LEVELS.first().unwrap_or(&1.0))
    }
}

/// Whether the event target is a text field (never steal its keys).
#[allow(dead_code)]
pub fn is_text_entry(tag: &str, is_content_editable: bool) -> bool {
    is_content_editable
        || matches!(
            tag.to_ascii_uppercase().as_str(),
            "INPUT" | "TEXTAREA" | "SELECT"
        )
}

/// Map a key event description to a shell shortcut. `key` is the
/// logical key name (`"["`, `"]"`, `"+"`, `"="`, `"-"`, `"0"`,
/// `"F11"`, `"q"`, `","`, `"b"`), `code` the physical code
/// (`"BracketLeft"`, `"NumpadAdd"`, …).
pub fn match_shortcut(
    key: &str,
    code: &str,
    ctrl: bool,
    in_text_field: bool,
) -> Option<ShellShortcut> {
    if in_text_field {
        return None;
    }
    if code == "F11" {
        return Some(ShellShortcut::ToggleFullscreen);
    }
    if !ctrl {
        return None;
    }
    match code {
        "BracketLeft" => Some(ShellShortcut::NavigateBack),
        "BracketRight" => Some(ShellShortcut::NavigateForward),
        "Equal" | "NumpadAdd" => Some(ShellShortcut::ZoomIn),
        "Minus" | "NumpadSubtract" => Some(ShellShortcut::ZoomOut),
        "Digit0" | "Numpad0" => Some(ShellShortcut::ZoomReset),
        "KeyQ" => Some(ShellShortcut::Quit),
        _ => match key {
            "[" => Some(ShellShortcut::NavigateBack),
            "]" => Some(ShellShortcut::NavigateForward),
            "+" | "=" => Some(ShellShortcut::ZoomIn),
            "-" => Some(ShellShortcut::ZoomOut),
            "0" => Some(ShellShortcut::ZoomReset),
            "q" | "Q" => Some(ShellShortcut::Quit),
            "," => Some(ShellShortcut::OpenSettings),
            "b" | "B" => Some(ShellShortcut::ToggleSidebar),
            _ => None,
        },
    }
}

/// Page-level shortcut (the webview delivers DOM keys; the shell
/// only matches its own set). Returns the action name the bridge
/// forwards, or `None` for browser-branch and menu keys.
#[allow(dead_code)]
pub fn page_shortcut(
    key: &str,
    ctrl: bool,
    meta: bool,
    in_text_field: bool,
) -> Option<&'static str> {
    let _ = meta;
    if in_text_field || !ctrl {
        return None;
    }
    match key {
        "[" => Some("navigate_back"),
        "]" => Some("navigate_forward"),
        "+" | "=" => Some("zoom_in"),
        "-" => Some("zoom_out"),
        "0" => Some("zoom_reset"),
        "q" | "Q" => Some("quit"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_steps_through_the_levels() {
        assert_eq!(next_zoom(1.0, true), 1.1);
        assert_eq!(next_zoom(1.1, false), 1.0);
        assert_eq!(next_zoom(2.0, true), 2.0);
        assert_eq!(next_zoom(0.5, false), 0.5);
    }

    #[test]
    fn text_fields_keep_their_keys() {
        assert!(is_text_entry("textarea", false));
        assert!(is_text_entry("input", false));
        assert!(is_text_entry("div", true));
        assert!(!is_text_entry("div", false));
        assert_eq!(
            match_shortcut("[", "BracketLeft", true, true),
            None,
            "no stealing from text fields"
        );
    }

    #[test]
    fn shell_shortcuts_match_the_windows_column() {
        let m = |k: &str, c: &str, ctrl: bool| match_shortcut(k, c, ctrl, false);
        assert_eq!(
            m("[", "BracketLeft", true),
            Some(ShellShortcut::NavigateBack)
        );
        assert_eq!(
            m("]", "BracketRight", true),
            Some(ShellShortcut::NavigateForward)
        );
        assert_eq!(m("", "F11", false), Some(ShellShortcut::ToggleFullscreen));
        assert_eq!(m("0", "Digit0", true), Some(ShellShortcut::ZoomReset));
        assert_eq!(m("q", "KeyQ", true), Some(ShellShortcut::Quit));
        assert_eq!(m("q", "KeyQ", false), None);
        // Browser-branch keys stay untouched here.
        assert_eq!(m("t", "KeyT", true), None);
        assert_eq!(m("k", "KeyK", true), None);
    }
}
