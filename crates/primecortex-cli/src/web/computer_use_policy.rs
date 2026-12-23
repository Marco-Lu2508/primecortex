//! The apps desktop control may use without asking, persisted as
//! `<data_dir>/computer-use-policy.toml`:
//!
//! ```toml
//! [computer_use.windows]
//! always_allowed_app_ids = ["mspaint.exe"]
//! ```
//!
//! The identifier is what Windows reports for the app: an executable
//! name for a classic program, an app user model id for a packaged
//! app. Removing an entry asks again next time.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// File name inside the data dir.
pub const POLICY_FILE: &str = "computer-use-policy.toml";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct File {
    #[serde(default)]
    computer_use: ComputerUse,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ComputerUse {
    #[serde(default)]
    windows: Windows,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Windows {
    #[serde(default)]
    always_allowed_app_ids: Vec<String>,
}

/// The saved always-allowed apps.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppPolicy {
    ids: Vec<String>,
}

impl AppPolicy {
    /// Load from the data dir (empty when absent or unreadable).
    #[must_use]
    pub fn load(data_dir: &Path) -> Self {
        let text = std::fs::read_to_string(data_dir.join(POLICY_FILE)).unwrap_or_default();
        let parsed: File = toml::from_str(&text).unwrap_or_default();
        Self {
            ids: parsed.computer_use.windows.always_allowed_app_ids,
        }
    }

    /// Persist atomically enough for a local settings file.
    pub fn save(&self, data_dir: &Path) -> std::result::Result<(), String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("policy mkdir {}: {e}", data_dir.display()))?;
        let file = File {
            computer_use: ComputerUse {
                windows: Windows {
                    always_allowed_app_ids: self.ids.clone(),
                },
            },
        };
        let text = toml::to_string(&file).map_err(|e| format!("policy serialize: {e}"))?;
        let path = data_dir.join(POLICY_FILE);
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        std::fs::write(&tmp, text).map_err(|e| format!("policy write: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("policy rename: {e}"))?;
        Ok(())
    }

    /// The saved identifiers.
    #[must_use]
    pub fn ids(&self) -> &[String] {
        &self.ids
    }

    /// Whether `id` may be used without asking.
    #[must_use]
    pub fn allows(&self, id: &str) -> bool {
        self.ids.iter().any(|saved| saved == id)
    }

    /// Remember an app (idempotent).
    pub fn allow(&mut self, id: &str) {
        if !self.allows(id) {
            self.ids.push(id.to_owned());
        }
    }

    /// Forget an app; returns whether it was saved.
    pub fn revoke(&mut self, id: &str) -> bool {
        let before = self.ids.len();
        self.ids.retain(|saved| saved != id);
        self.ids.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_allowed_round_trips_and_revokes() {
        let tmp = std::env::temp_dir().join(format!("pc-policy-{}", uuid::Uuid::new_v4()));
        let mut policy = AppPolicy::load(&tmp);
        assert!(!policy.allows("mspaint.exe"));
        policy.allow("mspaint.exe");
        policy.allow("mspaint.exe");
        policy.allow("Microsoft.Paint_8wekyb3d8bbwe!App");
        policy.save(&tmp).expect("save");
        let loaded = AppPolicy::load(&tmp);
        assert_eq!(loaded.ids().len(), 2);
        assert!(loaded.allows("mspaint.exe"));
        assert!(loaded.allows("Microsoft.Paint_8wekyb3d8bbwe!App"));
        let text = std::fs::read_to_string(tmp.join(POLICY_FILE)).expect("text");
        assert!(text.contains("always_allowed_app_ids"), "{text}");
        let mut loaded = loaded;
        assert!(loaded.revoke("mspaint.exe"));
        assert!(!loaded.allows("mspaint.exe"));
        assert!(!loaded.revoke("mspaint.exe"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_broken_file_loads_as_empty() {
        let tmp = std::env::temp_dir().join(format!("pc-policy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        std::fs::write(tmp.join(POLICY_FILE), "not [valid").expect("write");
        assert!(AppPolicy::load(&tmp).ids().is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
