//! Local handoff daemon file store (`primecortex handoff`).
//!
//! Honest scope: this is **not** a cloud backend. A handoff records
//! a session (or a short task message) in `<data-dir>/handoffs.json`
//! next to a small status file the detached local daemon
//! (`primecortex handoff daemon`, spawned detached by `send`)
//! updates as it continues the work. `list`/`get` read those files.
//! When no daemon answers, the record says so — nothing is faked
//! as "running in the cloud".
//!
//! Files (all inside the caller's data dir):
//! - `handoffs.json`: array of [`HandoffRecord`].
//! - `handoff-daemon.json`: last daemon heartbeat/status written by
//!   the daemon loop (pid, state, updated_at).

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name of the handoff records inside the data dir.
pub const HANDOFFS_FILE_NAME: &str = "handoffs.json";
/// File name of the local daemon heartbeat inside the data dir.
pub const DAEMON_STATUS_FILE_NAME: &str = "handoff-daemon.json";
/// Env var naming the detached daemon binary (default: this binary,
/// discovered next to the running executable).
pub const HANDOFF_DAEMON_BIN_ENV: &str = "PRIMECORTEX_HANDOFF_DAEMON_BIN";

/// One handoff record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HandoffRecord {
    /// Opaque handoff id.
    pub id: String,
    /// Session handed off, when the handoff carries one.
    pub session_id: Option<String>,
    /// Task/message text carried by the handoff.
    pub message: String,
    /// Lifecycle: `queued` → `running` → `done`/`failed` (daemon-owned).
    pub status: String,
    /// Daemon pid that picked the record up, when known.
    pub daemon_pid: Option<u32>,
    /// Result text when done.
    pub result: Option<String>,
    /// Error text when failed.
    pub error: Option<String>,
    /// Unix seconds when queued.
    pub created_at: i64,
    /// Unix seconds of the last status change.
    pub updated_at: i64,
}

impl HandoffRecord {
    /// JSON shape for CLI output.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "session_id": self.session_id,
            "message": self.message,
            "status": self.status,
            "daemon_pid": self.daemon_pid,
            "result": self.result,
            "error": self.error,
            "created_at": self.created_at,
            "updated_at": self.updated_at,
        })
    }
}

/// Heartbeat written by the local detached daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    /// Daemon process id.
    pub pid: u32,
    /// `running` while the loop is alive.
    pub state: String,
    /// Unix seconds of the last heartbeat.
    pub updated_at: i64,
    /// Records this daemon has completed.
    #[serde(default)]
    pub handled: usize,
}

/// JSON file store for handoffs + daemon heartbeat.
pub struct HandoffStore {
    records_path: PathBuf,
    daemon_path: PathBuf,
    cache: Mutex<Vec<HandoffRecord>>,
}

impl HandoffStore {
    /// Open the store rooted at `data_dir` (missing files = empty).
    pub fn open(data_dir: &Path) -> Result<Self> {
        let records_path = data_dir.join(HANDOFFS_FILE_NAME);
        let records = crate::store_json::load_json_file::<Vec<HandoffRecord>>(&records_path)?
            .unwrap_or_default();
        Ok(Self {
            records_path,
            daemon_path: data_dir.join(DAEMON_STATUS_FILE_NAME),
            cache: Mutex::new(records),
        })
    }

    /// In-memory store for tests (persist is a no-op sink; the
    /// daemon heartbeat file still goes to `data_dir` when set via
    /// [`Self::with_daemon_path`]).
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            records_path: PathBuf::from(":memory:"),
            daemon_path: PathBuf::from(":memory:-daemon"),
            cache: Mutex::new(Vec::new()),
        }
    }

    /// All records, newest first.
    #[must_use]
    pub fn list(&self) -> Vec<HandoffRecord> {
        let mut all = self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone();
        all.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        all
    }

    /// One record by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<HandoffRecord> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|r| r.id == id)
            .cloned()
    }

    /// Queue a new handoff (`queued` status) and persist it.
    pub fn queue(&self, session_id: Option<String>, message: String) -> Result<HandoffRecord> {
        if message.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "handoff message must not be empty".to_owned(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        let record = HandoffRecord {
            id: format!("hoff-{}", uuid::Uuid::new_v4()),
            session_id,
            message,
            status: "queued".to_owned(),
            daemon_pid: None,
            result: None,
            error: None,
            created_at: now,
            updated_at: now,
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(record.clone());
        self.persist()?;
        Ok(record)
    }

    /// Update one record's status/result (daemon-owned writes).
    pub fn update(
        &self,
        id: &str,
        status: &str,
        daemon_pid: Option<u32>,
        result: Option<String>,
        error: Option<String>,
    ) -> Result<()> {
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let Some(rec) = guard.iter_mut().find(|r| r.id == id) else {
                return Err(PrimeCortexError::NotFound(format!("handoff {id}")));
            };
            rec.status = status.to_owned();
            if daemon_pid.is_some() {
                rec.daemon_pid = daemon_pid;
            }
            if result.is_some() {
                rec.result = result;
            }
            if error.is_some() {
                rec.error = error;
            }
            rec.updated_at = chrono::Utc::now().timestamp();
        }
        self.persist()
    }

    /// The next `queued` record (oldest first), when any.
    #[must_use]
    pub fn next_queued(&self) -> Option<HandoffRecord> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| r.status == "queued")
            .min_by_key(|r| r.created_at)
            .cloned()
    }

    /// Write the daemon heartbeat file.
    pub fn write_heartbeat(&self, status: &DaemonStatus) -> Result<()> {
        if self.daemon_path.as_os_str() == ":memory:-daemon" {
            return Ok(());
        }
        crate::store_json::save_json_file_atomic(&self.daemon_path, status)
    }

    /// Read the daemon heartbeat (`None` when no daemon ever ran).
    #[must_use]
    pub fn daemon_status(&self) -> Option<DaemonStatus> {
        if self.daemon_path.as_os_str() == ":memory:-daemon" || !self.daemon_path.is_file() {
            return None;
        }
        let text = std::fs::read_to_string(&self.daemon_path).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn persist(&self) -> Result<()> {
        if self.records_path.as_os_str() == ":memory:" {
            return Ok(());
        }
        let snapshot = self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone();
        crate::store_json::save_json_file_atomic(&self.records_path, &snapshot)
    }
}

/// Resolve the detached-daemon binary: explicit env override wins,
/// else the sibling of the running executable, else `PATH`.
#[must_use]
pub fn daemon_binary() -> Option<String> {
    if let Some(explicit) = std::env::var(HANDOFF_DAEMON_BIN_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        && Path::new(&explicit).is_file()
    {
        return Some(explicit);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join("primecortex");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// Spawn the local handoff daemon detached (own session, stdio to
/// /dev/null) when a binary is resolvable. Returns the child pid,
/// or `None` honestly when no daemon binary exists on this machine.
pub fn spawn_daemon_detached(data_dir: &Path) -> Option<u32> {
    let bin = daemon_binary()?;
    let mut cmd = std::process::Command::new(&bin);
    cmd.args(["handoff", "daemon", "--data-dir"])
        .arg(data_dir.as_os_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY (setsid): `pre_exec` only calls `setsid`, which is
        // async-signal-safe; detaches the daemon from the terminal.
        unsafe {
            cmd.pre_exec(|| {
                if libc_setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd.spawn().ok().map(|c| c.id())
}

#[cfg(unix)]
fn libc_setsid() -> i32 {
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: plain FFI call, no Rust state touched.
    unsafe { setsid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_list_get_update_round_trip() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("pc-handoff-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let store = HandoffStore::open(&dir).expect("open");
        assert!(store.list().is_empty());
        assert!(store.daemon_status().is_none());

        let rec = store
            .queue(
                Some("sess-1".to_owned()),
                "continue the refactor".to_owned(),
            )
            .expect("queue");
        assert_eq!(rec.status, "queued");
        assert_eq!(store.next_queued().expect("queued").id, rec.id);

        store
            .update(&rec.id, "running", Some(4242), None, None)
            .expect("mark running");
        let got = store.get(&rec.id).expect("get");
        assert_eq!(got.status, "running");
        assert_eq!(got.daemon_pid, Some(4242));

        store
            .update(&rec.id, "done", None, Some("finished".to_owned()), None)
            .expect("mark done");

        // Reopen from disk: records + heartbeat survive.
        let reopened = HandoffStore::open(&dir).expect("reopen");
        assert_eq!(reopened.list().len(), 1);
        assert_eq!(reopened.get(&rec.id).expect("get").status, "done");
        assert!(matches!(
            reopened.queue(None, "  ".to_owned()),
            Err(PrimeCortexError::InvalidInput(_))
        ));
        reopened
            .write_heartbeat(&DaemonStatus {
                pid: 4242,
                state: "running".to_owned(),
                updated_at: 123,
                handled: 1,
            })
            .expect("heartbeat");
        let status = reopened.daemon_status().expect("heartbeat read");
        assert_eq!(status.pid, 4242);
        assert_eq!(status.handled, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn golden_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pc-t14-handoff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn golden_handoffs_file_loads_identically() {
        // Byte shape emitted by the pre-consolidation writer
        // (`to_string_pretty` of the record vec).
        let dir = golden_dir();
        let golden = "[\n  {\n    \"id\": \"hoff-golden-1\",\n    \"session_id\": \"sess-1\",\n    \"message\": \"continue the refactor\",\n    \"status\": \"queued\",\n    \"daemon_pid\": null,\n    \"result\": null,\n    \"error\": null,\n    \"created_at\": 1700000000,\n    \"updated_at\": 1700000000\n  }\n]";
        std::fs::write(dir.join("handoffs.json"), golden).expect("write golden");
        let store = HandoffStore::open(&dir).expect("open golden");
        let rec = store.get("hoff-golden-1").expect("get golden");
        assert_eq!(rec.session_id.as_deref(), Some("sess-1"));
        assert_eq!(rec.message, "continue the refactor");
        assert_eq!(rec.status, "queued");
        assert_eq!(rec.created_at, 1_700_000_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_handoffs_file_fails_closed_without_overwrite() {
        let dir = golden_dir();
        let path = dir.join("handoffs.json");
        std::fs::write(&path, "{not json").expect("write corrupt");
        let err = match HandoffStore::open(&dir) {
            Ok(_) => panic!("corrupt store must fail to open"),
            Err(e) => e,
        };
        assert!(matches!(err, PrimeCortexError::Storage(_)), "got: {err:?}");
        assert_eq!(
            std::fs::read_to_string(&path).expect("read back"),
            "{not json",
            "failed open must never overwrite the corrupt file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
