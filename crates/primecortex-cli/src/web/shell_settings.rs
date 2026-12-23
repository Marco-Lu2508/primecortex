//! Desktop-shell settings (Appshots, pop-out window, notifications).
//! These fields live beside `settings_api::AppSettings` in their own
//! helper module so the large settings file only gains the field
//! declarations; all normalization and tests live here.

use super::settings_api::AppSettings;
use std::path::Path;

/// Valid Appshot destinations (`automatic` | `current` | `new`).
pub const APPSHOT_DESTINATIONS: &[&str] = &["automatic", "current", "new"];
/// Valid notification modes (`always` | `background` | `never`).
pub const NOTIFICATION_MODES: &[&str] = &["always", "background", "never"];

/// Normalize an Appshot destination; unknown values become `automatic`.
pub fn normalize_appshot_destination(value: &str) -> String {
    let v = value.trim().to_ascii_lowercase();
    if APPSHOT_DESTINATIONS.contains(&v.as_str()) {
        v
    } else {
        "automatic".to_owned()
    }
}

/// Normalize the notification mode; unknown values become `background`.
pub fn normalize_notification_mode(value: &str) -> String {
    let v = value.trim().to_ascii_lowercase();
    if NOTIFICATION_MODES.contains(&v.as_str()) {
        v
    } else {
        "background".to_owned()
    }
}

/// Normalize the Appshot hotkey name; unknown values fall back to
/// `alt_alt` (both Alt keys). `off` disables the hotkey.
pub fn normalize_appshot_hotkey(value: &str) -> String {
    let v = value.trim().to_ascii_lowercase();
    match v.as_str() {
        "off" => "off".to_owned(),
        "alt_alt" | "both_alt" => "alt_alt".to_owned(),
        "ctrl_shift_space" => "ctrl_shift_space".to_owned(),
        _ => "alt_alt".to_owned(),
    }
}

/// Apply shell normalization to settings in place.
pub fn normalize_shell_fields(s: &mut AppSettings) {
    s.appshot_destination = normalize_appshot_destination(&s.appshot_destination);
    s.appshot_hotkey = normalize_appshot_hotkey(&s.appshot_hotkey);
    s.notification_mode = normalize_notification_mode(&s.notification_mode);
}

/// Load settings, applying shell normalization.
#[allow(dead_code)]
pub fn load_shell_settings(data_dir: &Path) -> AppSettings {
    let mut s = AppSettings::load(data_dir);
    normalize_shell_fields(&mut s);
    s
}

/// Persisted appshot the shell hands to the UI. Stored by the shell,
/// never by a model or a web page.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AppshotRecord {
    /// Attachment id under `uploads/` (`att_…`).
    pub attachment_id: String,
    /// Window title at capture time (no typed text is stored).
    pub window_title: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_and_modes_normalize() {
        assert_eq!(normalize_appshot_destination("current"), "current");
        assert_eq!(normalize_appshot_destination(" NEW "), "new");
        assert_eq!(normalize_appshot_destination("junk"), "automatic");
        assert_eq!(normalize_notification_mode("always"), "always");
        assert_eq!(normalize_notification_mode("junk"), "background");
        assert_eq!(normalize_appshot_hotkey("off"), "off");
        assert_eq!(
            normalize_appshot_hotkey("ctrl_shift_space"),
            "ctrl_shift_space"
        );
        assert_eq!(normalize_appshot_hotkey("junk"), "alt_alt");
    }

    #[test]
    fn shell_defaults_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("pc-shell-settings-{}", uuid::Uuid::new_v4()));
        let mut s = AppSettings {
            appshot_destination: "new".into(),
            appshot_hotkey: "off".into(),
            notification_mode: "never".into(),
            popout_always_on_top: false,
            ..AppSettings::default()
        };
        normalize_shell_fields(&mut s);
        s.save(&tmp).expect("save");
        let loaded = load_shell_settings(&tmp);
        assert_eq!(loaded.appshot_destination, "new");
        assert_eq!(loaded.appshot_hotkey, "off");
        assert_eq!(loaded.notification_mode, "never");
        assert!(!loaded.popout_always_on_top);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
