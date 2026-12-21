//! Atomic file persistence for [`A2aServer`] tasks so task history survives
//! server restarts (`0o600` on Unix, temp + `sync_all` + rename).

use super::{A2aServer, A2aTask, TaskEntry};
use primecortex_types::{PrimeCortexError, Result};
use std::io::Write as _;
use std::path::Path;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

impl A2aServer {
    /// Snapshot all currently retained A2A tasks.
    #[must_use]
    pub fn snapshot_tasks(&self) -> Vec<A2aTask> {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| e.task.clone())
            .collect()
    }

    /// Atomically persist all retained A2A tasks to `path` (`0o600` on Unix).
    pub fn save_tasks_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                PrimeCortexError::Storage(format!("create {}: {e}", parent.display()))
            })?;
        }
        let tasks = self.snapshot_tasks();
        let bytes = serde_json::to_vec_pretty(&tasks)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize a2a tasks: {e}")))?;
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        let write_res = (|| -> std::io::Result<()> {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(PrimeCortexError::Storage(format!(
                "write {}: {e}",
                tmp.display()
            )));
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            PrimeCortexError::Storage(format!("rename {}: {e}", path.display()))
        })?;
        Ok(())
    }

    /// Restore A2A tasks from `path` (missing file returns `Ok(0)`).
    pub fn load_tasks_from(&self, path: &Path) -> Result<usize> {
        if !path.is_file() {
            return Ok(0);
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", path.display())))?;
        let items: Vec<A2aTask> = serde_json::from_str(&raw)
            .map_err(|e| PrimeCortexError::Storage(format!("parse {}: {e}", path.display())))?;
        let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut loaded = 0usize;
        for task in items {
            if guard.len() >= self.max_tasks && !guard.contains_key(&task.id) {
                break;
            }
            let id = task.id.clone();
            guard.insert(
                id,
                TaskEntry {
                    task,
                    cancel: CancellationToken::new(),
                    created: Instant::now(),
                },
            );
            loaded += 1;
        }
        Ok(loaded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{A2aMessage, A2aPart, TaskState, TaskStatus};

    #[test]
    fn tasks_survive_atomic_save_and_reload() {
        let dir = std::env::temp_dir().join(format!("pc-a2a-persist-{}", uuid::Uuid::new_v4()));
        let path = dir.join("a2a-tasks.json");

        let server = A2aServer::new();
        server
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                "task-1".into(),
                TaskEntry {
                    task: A2aTask {
                        id: "task-1".into(),
                        session_id: Some("sess-9".into()),
                        status: TaskStatus {
                            state: TaskState::Completed,
                            message: Some(A2aMessage {
                                role: "agent".into(),
                                parts: vec![A2aPart::Text {
                                    text: "done".into(),
                                }],
                            }),
                            timestamp: "2026-12-21T09:00:00Z".into(),
                        },
                        history: Vec::new(),
                    },
                    cancel: CancellationToken::new(),
                    created: Instant::now(),
                },
            );
        server.save_tasks_to(&path).expect("save");

        let restored = A2aServer::new();
        assert_eq!(restored.load_tasks_from(&path).expect("load"), 1);
        let snap = restored.snapshot_tasks();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].id, "task-1");
        assert_eq!(snap[0].status.state, TaskState::Completed);

        let missing = dir.join("absent.json");
        assert_eq!(restored.load_tasks_from(&missing).expect("missing"), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
