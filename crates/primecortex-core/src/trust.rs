//! Workspace trust store (findings A1/A2).
//!
//! A workspace is trusted only when its canonical path is listed in
//! `<data-dir>/trusted-workspaces.json`. Trust gates exactly two
//! things: whether `<cwd>/.primecortex/hooks.toml` may load at all
//! (hooks run via `sh -c`, so a cloned repo must never get them for
//! free) and whether workspace rules may *lower* approval floors
//! (see [`crate::rules`]). Data-dir (operator) hooks and rules are
//! never affected.

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// File name of the trust store inside the data dir.
pub const TRUST_STORE_FILE_NAME: &str = "trusted-workspaces.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TrustStoreFile {
    #[serde(default)]
    trusted: Vec<String>,
}

/// Path of the trust store file for `data_dir`.
#[must_use]
pub fn trust_store_path(data_dir: &Path) -> PathBuf {
    data_dir.join(TRUST_STORE_FILE_NAME)
}

/// Canonical form of `path` for store keys: `fs::canonicalize` when
/// the path exists, otherwise a lexical absolute form (`.`/`..`
/// folded against the current dir). Pure string fallback — never an
/// error: trust checks must answer `false` (untrusted), not fail.
#[must_use]
pub fn canonical_workspace_key(path: &Path) -> String {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon.to_string_lossy().into_owned();
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut parts: Vec<std::ffi::OsString> = Vec::new();
    for comp in absolute.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop();
            }
            other => parts.push(other.as_os_str().to_owned()),
        }
    }
    let mut out = PathBuf::from(std::path::MAIN_SEPARATOR.to_string());
    for part in parts {
        out.push(part);
    }
    out.to_string_lossy().into_owned()
}

fn load_store(data_dir: &Path) -> Result<TrustStoreFile> {
    let path = trust_store_path(data_dir);
    if !path.exists() {
        return Ok(TrustStoreFile::default());
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
    serde_json::from_str::<TrustStoreFile>(&text)
        .map_err(|e| PrimeCortexError::Storage(format!("invalid {}: {e}", path.display())))
}

fn save_store(data_dir: &Path, store: &TrustStoreFile) -> Result<()> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| PrimeCortexError::Storage(format!("create {}: {e}", data_dir.display())))?;
    let path = trust_store_path(data_dir);
    let text = serde_json::to_string_pretty(store)
        .map_err(|e| PrimeCortexError::Storage(format!("serialize trust store: {e}")))?;
    std::fs::write(&path, text)
        .map_err(|e| PrimeCortexError::Storage(format!("write {}: {e}", path.display())))
}

/// Sorted canonical keys of every trusted workspace in `data_dir`
/// (empty when no store exists yet). A corrupt store is an error —
/// callers doing trust *checks* use [`is_trusted_workspace`] instead.
pub fn list_trusted_workspaces(data_dir: &Path) -> Result<Vec<String>> {
    let mut keys = load_store(data_dir)?.trusted;
    keys.sort();
    keys.dedup();
    Ok(keys)
}

/// Whether `workspace` (canonicalized) is trusted in `data_dir`.
/// Fail-closed: a missing or corrupt store means *untrusted*.
#[must_use]
pub fn is_trusted_workspace(data_dir: &Path, workspace: &Path) -> bool {
    let Ok(store) = load_store(data_dir) else {
        return false;
    };
    let key = canonical_workspace_key(workspace);
    store.trusted.iter().any(|entry| entry == &key)
}

/// Add `workspace` (canonicalized) to the trust store. Returns the
/// canonical key that was stored.
pub fn trust_workspace(data_dir: &Path, workspace: &Path) -> Result<String> {
    if !workspace.exists() {
        return Err(PrimeCortexError::InvalidInput(format!(
            "trust: workspace path does not exist: {}",
            workspace.display()
        )));
    }
    let key = canonical_workspace_key(workspace);
    let mut store = load_store(data_dir)?;
    if !store.trusted.contains(&key) {
        store.trusted.push(key.clone());
        store.trusted.sort();
        save_store(data_dir, &store)?;
    }
    Ok(key)
}

/// Remove `workspace` from the trust store. Returns whether an entry
/// was present (the store file is rewritten only on a change).
pub fn untrust_workspace(data_dir: &Path, workspace: &Path) -> Result<bool> {
    let key = canonical_workspace_key(workspace);
    let mut store = load_store(data_dir)?;
    let before = store.trusted.len();
    store.trusted.retain(|entry| entry != &key);
    let removed = store.trusted.len() != before;
    if removed {
        save_store(data_dir, &store)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pcx2-trust-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("data dir");
        dir
    }

    #[test]
    fn trust_roundtrip_and_untrust() {
        let data = temp_data("store");
        let ws = temp_data("ws");
        assert!(
            !is_trusted_workspace(&data, &ws),
            "fresh store trusts nothing"
        );
        assert!(list_trusted_workspaces(&data).expect("list").is_empty());

        // Trust via a non-canonical spelling (`..` + trailing slash):
        // the key is canonical, and lookups match any spelling.
        std::fs::create_dir_all(ws.join("sub")).expect("sub dir");
        let spelled = ws.join("sub").join("..");
        let key = trust_workspace(&data, &spelled).expect("trust");
        assert!(key.ends_with(ws.file_name().expect("name").to_str().expect("str")));
        assert!(is_trusted_workspace(&data, &ws));
        assert_eq!(
            list_trusted_workspaces(&data).expect("list"),
            vec![key.clone()]
        );

        // Idempotent re-trust, then untrust removes it exactly once.
        assert_eq!(trust_workspace(&data, &ws).expect("re-trust"), key);
        assert_eq!(list_trusted_workspaces(&data).expect("list").len(), 1);
        assert!(untrust_workspace(&data, &ws).expect("untrust"));
        assert!(!is_trusted_workspace(&data, &ws));
        assert!(!untrust_workspace(&data, &ws).expect("untrust again"));

        let _ = std::fs::remove_dir_all(&data);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn corrupt_store_is_untrusted_not_trusted() {
        let data = temp_data("corrupt");
        std::fs::write(trust_store_path(&data), "{not json").expect("corrupt store");
        assert!(!is_trusted_workspace(&data, &data));
        assert!(list_trusted_workspaces(&data).is_err());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn trust_requires_existing_path() {
        let data = temp_data("missing");
        let ghost = data.join("does-not-exist");
        assert!(trust_workspace(&data, &ghost).is_err());
        let _ = std::fs::remove_dir_all(&data);
    }
}
