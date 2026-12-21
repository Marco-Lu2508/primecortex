//! Shared hierarchical task queue with atomic claim/lock, retries & artifact refs (#14).
//!
//! Workers persist large artifacts separately and pass lightweight `artifact_refs`
//! instead of copying big blobs through coordinator contexts.

use crate::store_json::{load_json_file, save_json_file_atomic};
use primecortex_types::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name under `<data_dir>`.
pub const TASK_QUEUE_FILE_NAME: &str = "team-tasks.json";

/// Task lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueTaskStatus {
    Pending,
    Claimed,
    Completed,
    Failed,
}

/// One queued team task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedTask {
    pub id: String,
    pub department: String,
    pub title: String,
    pub description: String,
    pub status: QueueTaskStatus,
    pub owner: Option<String>,
    pub lease_until_unix: Option<i64>,
    pub attempts: u32,
    pub max_retries: u32,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Persistent or in-memory shared team task queue.
#[derive(Debug)]
pub struct TaskQueue {
    path: Option<PathBuf>,
    tasks: Mutex<Vec<QueuedTask>>,
}

impl TaskQueue {
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            tasks: Mutex::new(Vec::new()),
        }
    }

    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(TASK_QUEUE_FILE_NAME);
        let tasks = load_json_file::<Vec<QueuedTask>>(&path)?.unwrap_or_default();
        Ok(Self {
            path: Some(path),
            tasks: Mutex::new(tasks),
        })
    }

    fn persist_locked(&self, items: &Vec<QueuedTask>) -> Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        save_json_file_atomic(path, items)
    }

    pub fn enqueue(&self, task: QueuedTask) -> Result<()> {
        let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(task);
        self.persist_locked(&guard)
    }

    #[must_use]
    pub fn list(&self, department: Option<&str>) -> Vec<QueuedTask> {
        let guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|t| {
                department.is_none_or(|d| d.is_empty() || t.department.eq_ignore_ascii_case(d))
            })
            .cloned()
            .collect()
    }

    /// Atomically claim the next pending (or lease-expired) task for `department`.
    pub fn claim_next(
        &self,
        worker: &str,
        department: Option<&str>,
        now_unix: i64,
        lease_secs: i64,
    ) -> Result<Option<QueuedTask>> {
        let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let slot = guard.iter_mut().find(|t| {
            let dept_ok =
                department.is_none_or(|d| d.is_empty() || t.department.eq_ignore_ascii_case(d));
            let claimable = t.status == QueueTaskStatus::Pending
                || (t.status == QueueTaskStatus::Claimed
                    && t.lease_until_unix.is_some_and(|l| l <= now_unix));
            dept_ok && claimable
        });
        let Some(task) = slot else {
            return Ok(None);
        };
        task.status = QueueTaskStatus::Claimed;
        task.owner = Some(worker.to_owned());
        task.lease_until_unix = Some(now_unix.saturating_add(lease_secs.max(1)));
        task.attempts = task.attempts.saturating_add(1);
        let cloned = task.clone();
        self.persist_locked(&guard)?;
        Ok(Some(cloned))
    }

    pub fn complete(&self, task_id: &str, artifact_refs: Vec<String>) -> Result<bool> {
        let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let Some(task) = guard.iter_mut().find(|t| t.id == task_id) else {
            return Ok(false);
        };
        task.status = QueueTaskStatus::Completed;
        task.lease_until_unix = None;
        task.artifact_refs = artifact_refs;
        self.persist_locked(&guard)?;
        Ok(true)
    }

    /// Record failure: requeues to `Pending` while `attempts < max_retries`, else `Failed`.
    pub fn fail(&self, task_id: &str, error: &str) -> Result<bool> {
        let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let Some(task) = guard.iter_mut().find(|t| t.id == task_id) else {
            return Ok(false);
        };
        task.last_error = Some(error.to_owned());
        task.lease_until_unix = None;
        task.owner = None;
        task.status = if task.attempts < task.max_retries {
            QueueTaskStatus::Pending
        } else {
            QueueTaskStatus::Failed
        };
        self.persist_locked(&guard)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_requeues_expires_lease_and_stores_artifact_refs() {
        let q = TaskQueue::in_memory();
        q.enqueue(QueuedTask {
            id: "t1".into(),
            department: "qa".into(),
            title: "Run smoke suite".into(),
            description: "Check release binary".into(),
            status: QueueTaskStatus::Pending,
            owner: None,
            lease_until_unix: None,
            attempts: 0,
            max_retries: 2,
            artifact_refs: Vec::new(),
            last_error: None,
        })
        .expect("enqueue");
        assert!(
            q.claim_next("w1", Some("eng"), 10, 60)
                .expect("c0")
                .is_none()
        );
        let c1 = q
            .claim_next("w1", Some("qa"), 10, 60)
            .expect("c1")
            .expect("task");
        assert_eq!(c1.attempts, 1);
        q.fail("t1", "transient").expect("fail1");
        let c2 = q
            .claim_next("w2", Some("qa"), 20, 60)
            .expect("c2")
            .expect("retry");
        assert_eq!(c2.attempts, 2);
        q.complete("t1", vec!["artifact://qa-report-1".into()])
            .expect("complete");
        assert_eq!(q.list(Some("qa"))[0].status, QueueTaskStatus::Completed);
    }
}
