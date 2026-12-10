//! Personal Assistants (Codeg-parity): a reusable named entry =
//! target agent + default options + standing instructions.
//! Mentioning an assistant in the web composer delegates to its
//! agent with its instructions prepended ([`super::delegation`]
//! reads `standing_instructions`); the record persists as JSON in
//! the data dir so assistants survive a server restart.

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name inside the data dir holding the assistants JSON array.
pub const ASSISTANTS_FILE_NAME: &str = "assistants.json";

/// One reusable Personal Assistant entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonalAssistant {
    /// Mention handle (unique, URL-safe by convention).
    pub name: String,
    /// Target agent catalog id (e.g. `primecortex`).
    pub agent_id: String,
    /// Default options passed through to the delegation (free-form
    /// key/value, e.g. `{"reasoning": "high"}` — surfaced in the UI
    /// and recorded on the task card; the self path currently maps
    /// `reasoning` onto the worker config).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub options: HashMap<String, String>,
    /// Standing instructions prepended to every delegated task.
    #[serde(default)]
    pub standing_instructions: String,
}

impl PersonalAssistant {
    /// JSON shape for the web UI.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "agent_id": self.agent_id,
            "options": self.options,
            "standing_instructions": self.standing_instructions,
        })
    }
}

/// JSON-backed assistant store (`<data-dir>/assistants.json`).
/// Missing file = empty store (no error); corrupt file = honest
/// storage error, never a silently emptied list.
pub struct AssistantStore {
    path: PathBuf,
    cache: Mutex<Vec<PersonalAssistant>>,
}

impl AssistantStore {
    /// Load (or create) the store file at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let assistants = if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
            serde_json::from_str(&text)
                .map_err(|e| PrimeCortexError::Storage(format!("parse {}: {e}", path.display())))?
        } else {
            Vec::new()
        };
        Ok(Self {
            path,
            cache: Mutex::new(assistants),
        })
    }

    /// Ephemeral store for tests (no file; persist is a no-op sink).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: PathBuf::from(":memory:"),
            cache: Mutex::new(Vec::new()),
        }
    }

    /// All assistants, in insertion order.
    #[must_use]
    pub fn list(&self) -> Vec<PersonalAssistant> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// One assistant by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<PersonalAssistant> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|a| a.name == name)
            .cloned()
    }

    /// Insert or replace one assistant (same name replaces).
    pub fn upsert(&self, assistant: PersonalAssistant) -> Result<()> {
        if assistant.name.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "assistant name must not be empty".to_owned(),
            ));
        }
        if assistant.agent_id.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "assistant agent_id must not be empty".to_owned(),
            ));
        }
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.iter_mut().find(|a| a.name == assistant.name) {
                *existing = assistant;
            } else {
                guard.push(assistant);
            }
        }
        self.persist()
    }

    /// Delete one assistant by name (`NotFound` when unknown).
    pub fn delete(&self, name: &str) -> Result<()> {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|a| a.name != name);
        if guard.len() == before {
            return Err(PrimeCortexError::NotFound(format!("assistant {name:?}")));
        }
        drop(guard);
        self.persist()
    }

    fn persist(&self) -> Result<()> {
        if self.path.as_os_str() == ":memory:" {
            return Ok(());
        }
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                PrimeCortexError::Storage(format!("create {}: {e}", parent.display()))
            })?;
        }
        let snapshot = self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let text = serde_json::to_string_pretty(&snapshot)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize assistants: {e}")))?;
        std::fs::write(&self.path, text)
            .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", self.path.display())))
    }
}

/// Path of the assistants file inside a data dir.
#[must_use]
pub fn assistants_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ASSISTANTS_FILE_NAME)
}

/// Open the store for a data dir.
pub fn open_assistant_store(data_dir: &Path) -> Result<AssistantStore> {
    AssistantStore::open(assistants_path(data_dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> PersonalAssistant {
        PersonalAssistant {
            name: "reviewer".to_owned(),
            agent_id: "primecortex".to_owned(),
            options: HashMap::from([("reasoning".to_owned(), "high".to_owned())]),
            standing_instructions: "Be terse. Cite file paths.".to_owned(),
        }
    }

    #[test]
    fn upsert_get_delete_round_trip_and_persistence() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("pc-assistants-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = AssistantStore::open(dir.join("assistants.json")).expect("open");
        assert!(store.list().is_empty());
        store.upsert(sample()).expect("upsert");
        let got = store.get("reviewer").expect("get");
        assert_eq!(got.agent_id, "primecortex");
        assert_eq!(got.options["reasoning"], "high");
        // Replace by name, then reopen from disk.
        let mut updated = sample();
        updated.standing_instructions = "new rules".to_owned();
        store.upsert(updated).expect("replace");
        assert_eq!(store.list().len(), 1);
        let reopened = AssistantStore::open(dir.join("assistants.json")).expect("reopen");
        assert_eq!(
            reopened.get("reviewer").expect("get").standing_instructions,
            "new rules"
        );
        reopened.delete("reviewer").expect("delete");
        assert!(reopened.list().is_empty());
        assert!(matches!(
            reopened.delete("reviewer"),
            Err(PrimeCortexError::NotFound(_))
        ));
        // Empty name rejected.
        assert!(matches!(
            reopened.upsert(PersonalAssistant {
                name: "  ".to_owned(),
                ..sample()
            }),
            Err(PrimeCortexError::InvalidInput(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
