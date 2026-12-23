//! One running app per user: a second launch brings the first to the front.

use crate::{control, sidecar};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Port and token of the running app, for a second launch.
#[derive(Serialize, Deserialize)]
pub struct Instance {
    pub port: u16,
    pub token: String,
}

fn path() -> PathBuf {
    sidecar::app_dir().join("instance.json")
}

/// Hand over to an app that is already running.
pub fn focus_running() -> bool {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|s| serde_json::from_str::<Instance>(&s).ok())
        .is_some_and(|i| control::send(i.port, &i.token, "focus").is_ok())
}

pub fn write(instance: &Instance) -> std::io::Result<()> {
    use std::io::Write as _;
    let path = self::path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)?
        .write_all(serde_json::to_string(instance)?.as_bytes())
}

pub fn remove() {
    let _ = std::fs::remove_file(path());
}
