//! One JSON file helper for the orchestrate stores
//! (`assistants.json`, `teams.json`, `handoffs.json`).
//!
//! Load is fail-closed: a missing file yields `None` (the caller
//! starts empty), but a present file that does not parse is an
//! honest `Err` — never a silently emptied store that the next
//! save would overwrite. Save is atomic: serialize pretty JSON to
//! a sibling temp file (`0600` on Unix), `sync_all`, then rename
//! over the target, creating the parent directory when needed.
//! This mirrors `ProactiveStore`'s persist path (temp + rename +
//! `0600`) and adds the `sync_all` the older writers lacked.

use primecortex_types::{PrimeCortexError, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::io::Write as _;
use std::path::Path;

/// Load and parse the JSON document at `path`.
///
/// `Ok(None)` when the file does not exist; `Err(Storage)` when it
/// exists but cannot be read or parsed (including an empty file,
/// which is not valid JSON).
pub(crate) fn load_json_file<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
    let value: T = serde_json::from_str(&text)
        .map_err(|e| PrimeCortexError::Storage(format!("parse {}: {e}", path.display())))?;
    Ok(Some(value))
}

/// Serialize `value` as pretty JSON and atomically replace `path`
/// (parent directory created when missing; temp file `0600` on
/// Unix, flushed with `sync_all` before the rename).
pub(crate) fn save_json_file_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| PrimeCortexError::Storage(format!("create {}: {e}", parent.display())))?;
    }
    let json = serde_json::to_string_pretty(value)
        .map_err(|e| PrimeCortexError::Storage(format!("serialize {}: {e}", path.display())))?;
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    if let Err(e) = write_tmp_sync(&tmp, json.as_bytes()) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PrimeCortexError::Storage(format!(
            "write {}: {e}",
            path.display()
        )));
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        PrimeCortexError::Storage(format!("write {}: {e}", path.display()))
    })
}

/// Write `bytes` to a fresh temp file and flush it to disk.
fn write_tmp_sync(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut file = std::fs::File::create(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_path(file: &str) -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!("pc-t14-storejson-{}", uuid::Uuid::new_v4()))
            .join(file)
    }

    #[test]
    fn save_creates_parent_and_load_round_trips() {
        let path = temp_path("nested/store.json");
        let value = json!({"k": "v", "n": 1});
        save_json_file_atomic(&path, &value).expect("save");
        let loaded: serde_json::Value = load_json_file(&path).expect("load").expect("present");
        assert_eq!(loaded, value);
        assert!(
            !path
                .parent()
                .expect("parent")
                .read_dir()
                .expect("readdir")
                .filter_map(std::result::Result::ok)
                .any(|e| e.file_name().to_string_lossy().contains(".tmp.")),
            "temp file must not linger after rename"
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_has_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_path("store.json");
        save_json_file_atomic(&path, &json!({"k": "v"})).expect("save");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn missing_file_loads_as_none_and_corrupt_is_an_error() {
        let path = temp_path("store.json");
        let missing: Option<serde_json::Value> = load_json_file(&path).expect("load missing");
        assert!(missing.is_none());
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, "{not json").expect("write corrupt");
        assert!(matches!(
            load_json_file::<serde_json::Value>(&path),
            Err(PrimeCortexError::Storage(_))
        ));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }
}
