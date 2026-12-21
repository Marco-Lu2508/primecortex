//! Versioned prompt/policy/workflow store with SHA-256 hashes & 1-click rollback (#34).

use crate::store_json::{load_json_file, save_json_file_atomic};
use primecortex_types::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name under `<data_dir>`.
pub const VERSION_STORE_FILE_NAME: &str = "policy-versions.json";

/// One immutable version snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionEntry {
    pub version: u64,
    pub at_unix: i64,
    pub author: String,
    pub reason: String,
    pub sha256: String,
    pub content: String,
}

fn sha256_hex(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Persistent or in-memory append-only version store.
#[derive(Debug)]
pub struct VersionStore {
    path: Option<PathBuf>,
    histories: Mutex<BTreeMap<String, Vec<VersionEntry>>>,
}

impl VersionStore {
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            histories: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(VERSION_STORE_FILE_NAME);
        let histories =
            load_json_file::<BTreeMap<String, Vec<VersionEntry>>>(&path)?.unwrap_or_default();
        Ok(Self {
            path: Some(path),
            histories: Mutex::new(histories),
        })
    }

    fn persist_locked(&self, map: &BTreeMap<String, Vec<VersionEntry>>) -> Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        save_json_file_atomic(path, map)
    }

    /// Commit a new immutable version under `key`.
    pub fn commit(
        &self,
        key: impl Into<String>,
        author: impl Into<String>,
        reason: impl Into<String>,
        content: impl Into<String>,
        at_unix: i64,
    ) -> Result<VersionEntry> {
        let key = key.into();
        let content = content.into();
        let mut guard = self.histories.lock().unwrap_or_else(|e| e.into_inner());
        let hist = guard.entry(key).or_default();
        let version = hist.last().map_or(1, |e| e.version + 1);
        let entry = VersionEntry {
            version,
            at_unix,
            author: author.into(),
            reason: reason.into(),
            sha256: sha256_hex(&content),
            content,
        };
        hist.push(entry.clone());
        self.persist_locked(&guard)?;
        Ok(entry)
    }

    #[must_use]
    pub fn history(&self, key: &str) -> Vec<VersionEntry> {
        self.histories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        self.histories
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    /// Roll back by appending a new version copying `target_version`'s content.
    pub fn rollback(
        &self,
        key: &str,
        target_version: u64,
        author: impl Into<String>,
        at_unix: i64,
    ) -> Result<Option<VersionEntry>> {
        let content = {
            let guard = self.histories.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .get(key)
                .and_then(|h| h.iter().find(|e| e.version == target_version))
                .map(|e| e.content.clone())
        };
        let Some(c) = content else {
            return Ok(None);
        };
        let created = self.commit(
            key.to_owned(),
            author,
            format!("rollback to v{target_version}"),
            c,
            at_unix,
        )?;
        Ok(Some(created))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_versions_persists_and_rolls_back_append_only() {
        let dir = std::env::temp_dir().join(format!("pc-ver-store-{}", uuid::Uuid::new_v4()));
        let store = VersionStore::open(&dir).expect("open");
        let v1 = store
            .commit("policy.comms", "owner", "init", "max=6", 10)
            .expect("v1");
        let v2 = store
            .commit("policy.comms", "owner", "raise", "max=20", 20)
            .expect("v2");
        assert_eq!(v1.version, 1);
        assert_eq!(v2.version, 2);
        assert_ne!(v1.sha256, v2.sha256);

        let v3 = store
            .rollback("policy.comms", 1, "owner", 30)
            .expect("rb")
            .expect("exists");
        assert_eq!(v3.version, 3);
        assert_eq!(v3.content, "max=6");
        assert_eq!(v3.sha256, v1.sha256);

        let reloaded = VersionStore::open(&dir).expect("reopen");
        assert_eq!(reloaded.history("policy.comms").len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
