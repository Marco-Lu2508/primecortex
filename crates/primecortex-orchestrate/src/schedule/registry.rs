//! Scheduled jobs, run history, and the registry behind them.
//!
//! Phase 1 keeps everything in memory behind the [`JobStore`] trait;
//! a SQLite-backed store slots in later without changing callers
//! (Blueprint §2.7/§2.10: scheduler + run history, pauseable,
//! restart-safe — persistence is the store's job, not the registry's).

use super::cron::{CronSchedule, parse_zone};
use super::error::{ScheduleError, ScheduleResult};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

/// Stable job identifier.
pub type JobId = String;

/// Lifecycle state of a scheduled job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// Enabled; will fire when due.
    Active,
    /// Disabled by the operator; never fires, schedule retained.
    Paused,
}

/// What a job does when it fires. Kept as data (not a closure) so jobs
/// stay inspectable and serializable for the later persistent store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPayload {
    /// Prompt handed to the agent/provider when due.
    pub prompt: String,
    /// Optional per-job working directory override.
    pub cwd: Option<String>,
    /// Optional context chaining: id of a job whose last output feeds
    /// this job's next run (Hermes `context_from` pattern).
    pub context_from: Option<JobId>,
}

/// One registered scheduled job.
#[derive(Debug, Clone)]
pub struct Job {
    /// Stable id (caller-supplied or generated).
    pub id: JobId,
    /// Human label for UI/tool listings.
    pub label: String,
    /// Cron expression exactly as registered (trimmed).
    pub expression: String,
    /// IANA zone the expression is evaluated in (canonical name).
    pub zone: String,
    /// Parsed schedule.
    pub schedule: CronSchedule,
    /// Resolved zone.
    pub tz: Tz,
    /// Action to run when due.
    pub payload: JobPayload,
    /// Paused jobs never fire.
    pub state: JobState,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

impl Job {
    /// Next run strictly after `after` (honoring pause state).
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] when paused; propagates
    /// [`ScheduleError::NoNextRun`] from the schedule.
    pub fn next_run_after(&self, after: DateTime<Utc>) -> ScheduleResult<DateTime<Tz>> {
        if self.state == JobState::Paused {
            return Err(ScheduleError::Job(format!("job {} is paused", self.id)));
        }
        self.schedule.next_after(after, self.tz)
    }

    /// Whether this job is currently paused.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state == JobState::Paused
    }
}

/// Parameters for creating a job.
#[derive(Debug, Clone)]
pub struct NewJob {
    /// Human label.
    pub label: String,
    /// Cron expression (5 or 6 fields).
    pub expression: String,
    /// IANA zone name; defaults to `UTC` when empty.
    pub zone: String,
    /// Prompt to run when due.
    pub prompt: String,
    /// Optional working-directory override.
    pub cwd: Option<String>,
    /// Optional chaining source job.
    pub context_from: Option<JobId>,
}

impl NewJob {
    /// A job that runs `prompt` on `expression` in `zone`.
    #[must_use]
    pub fn new(
        label: impl Into<String>,
        expression: impl Into<String>,
        zone: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            label: label.into(),
            expression: expression.into(),
            zone: zone.into(),
            prompt: prompt.into(),
            cwd: None,
            context_from: None,
        }
    }
}

/// Outcome kind of one recorded run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcomeKind {
    /// Run completed (agent turn finished).
    Success,
    /// Run failed (error returned/thrown).
    Failed,
    /// Run was cancelled before completion.
    Cancelled,
}

/// One recorded job run.
#[derive(Debug, Clone)]
pub struct RunRecord {
    /// Job this run belongs to.
    pub job_id: JobId,
    /// When the run was scheduled for / started.
    pub started_at: DateTime<Utc>,
    /// When the run finished, when known.
    pub finished_at: Option<DateTime<Utc>>,
    /// Success / failure / cancellation.
    pub outcome: RunOutcomeKind,
    /// Short summary (output text or error description).
    pub summary: String,
    /// Wall-clock duration in milliseconds, when measured.
    pub duration_ms: Option<u64>,
}

/// Persistence boundary for jobs + run history.
///
/// Phase 1 ships [`InMemoryJobStore`]; a durable SQLite store implements
/// the same trait later (Blueprint §2.10 `schedules` table).
pub trait JobStore: Send + Sync {
    /// Insert a job; fails when the id already exists.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] on duplicate id.
    fn insert(&self, job: Job) -> ScheduleResult<()>;

    /// Fetch a job by id.
    fn get(&self, id: &str) -> ScheduleResult<Option<Job>>;

    /// Replace a job (must exist).
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] when the id is unknown.
    fn replace(&self, job: Job) -> ScheduleResult<()>;

    /// Delete a job; returns whether it existed.
    fn remove(&self, id: &str) -> ScheduleResult<bool>;

    /// All jobs, sorted by id for stable listings.
    fn list(&self) -> ScheduleResult<Vec<Job>>;

    /// Append one run record.
    fn record_run(&self, run: RunRecord) -> ScheduleResult<()>;

    /// Run history for one job, oldest first.
    fn runs_for(&self, id: &str) -> ScheduleResult<Vec<RunRecord>>;
}

/// In-memory [`JobStore`] for Phase 1 (process-local, no durability).
#[derive(Debug, Default)]
pub struct InMemoryJobStore {
    jobs: std::sync::Mutex<HashMap<JobId, Job>>,
    runs: std::sync::Mutex<HashMap<JobId, Vec<RunRecord>>>,
}

impl InMemoryJobStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl JobStore for InMemoryJobStore {
    fn insert(&self, job: Job) -> ScheduleResult<()> {
        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| ScheduleError::Job("job store mutex poisoned".to_owned()))?;
        if guard.contains_key(&job.id) {
            return Err(ScheduleError::Job(format!("job {} already exists", job.id)));
        }
        guard.insert(job.id.clone(), job);
        Ok(())
    }

    fn get(&self, id: &str) -> ScheduleResult<Option<Job>> {
        let guard = self
            .jobs
            .lock()
            .map_err(|_| ScheduleError::Job("job store mutex poisoned".to_owned()))?;
        Ok(guard.get(id).cloned())
    }

    fn replace(&self, job: Job) -> ScheduleResult<()> {
        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| ScheduleError::Job("job store mutex poisoned".to_owned()))?;
        if !guard.contains_key(&job.id) {
            return Err(ScheduleError::Job(format!("job {} not found", job.id)));
        }
        guard.insert(job.id.clone(), job);
        Ok(())
    }

    fn remove(&self, id: &str) -> ScheduleResult<bool> {
        let mut guard = self
            .jobs
            .lock()
            .map_err(|_| ScheduleError::Job("job store mutex poisoned".to_owned()))?;
        let existed = guard.remove(id).is_some();
        drop(guard);
        if existed {
            let mut runs = self
                .runs
                .lock()
                .map_err(|_| ScheduleError::Job("job store mutex poisoned".to_owned()))?;
            runs.remove(id);
        }
        Ok(existed)
    }

    fn list(&self) -> ScheduleResult<Vec<Job>> {
        let guard = self
            .jobs
            .lock()
            .map_err(|_| ScheduleError::Job("job store mutex poisoned".to_owned()))?;
        let mut jobs: Vec<Job> = guard.values().cloned().collect();
        jobs.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(jobs)
    }

    fn record_run(&self, run: RunRecord) -> ScheduleResult<()> {
        let mut guard = self
            .runs
            .lock()
            .map_err(|_| ScheduleError::Job("run history mutex poisoned".to_owned()))?;
        guard.entry(run.job_id.clone()).or_default().push(run);
        Ok(())
    }

    fn runs_for(&self, id: &str) -> ScheduleResult<Vec<RunRecord>> {
        let guard = self
            .runs
            .lock()
            .map_err(|_| ScheduleError::Job("run history mutex poisoned".to_owned()))?;
        Ok(guard.get(id).cloned().unwrap_or_default())
    }
}

/// Async-friendly job registry (create/list/pause/resume/remove + runs).
///
/// Wraps any [`JobStore`]; the in-memory store is the Phase-1 default.
/// The registry itself holds no scheduler loop — callers (CLI tool,
/// gateway ticker, tests) ask [`JobRegistry::due_jobs`] what is due.
pub struct JobRegistry {
    store: Arc<dyn JobStore>,
    /// Serializes create/pause/resume/remove/replace sequences.
    mutation_lock: AsyncMutex<()>,
    /// Monotonic counter for generated ids.
    counter: std::sync::atomic::AtomicU64,
}

impl JobRegistry {
    /// Registry over the in-memory store.
    #[must_use]
    pub fn in_memory() -> Self {
        Self::with_store(Arc::new(InMemoryJobStore::new()))
    }

    /// Registry over a caller-provided store.
    #[must_use]
    pub fn with_store(store: Arc<dyn JobStore>) -> Self {
        Self {
            store,
            mutation_lock: AsyncMutex::new(()),
            counter: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Create a job. Id is derived from the label plus a monotonic
    /// suffix, so identical labels still get distinct jobs.
    ///
    /// # Errors
    ///
    /// Propagates cron/zone parse errors; [`ScheduleError::Job`] when
    /// the generated id collides (effectively unreachable).
    pub async fn create(&self, new: NewJob) -> ScheduleResult<Job> {
        let label = new.label.trim().to_owned();
        if label.is_empty() {
            return Err(ScheduleError::Job("job label must not be empty".to_owned()));
        }
        if new.prompt.trim().is_empty() {
            return Err(ScheduleError::Job(
                "job prompt must not be empty".to_owned(),
            ));
        }
        let zone_name = if new.zone.trim().is_empty() {
            "UTC".to_owned()
        } else {
            new.zone.trim().to_owned()
        };
        let tz = parse_zone(&zone_name)?;
        let schedule = CronSchedule::parse(&new.expression)?;
        // Serialize id generation + insert so concurrent creates with
        // the same label cannot collide on the counter read.
        let _guard = self.mutation_lock.lock().await;
        if let Some(ctx) = &new.context_from {
            if self.store.get(ctx)?.is_none() {
                return Err(ScheduleError::Job(format!(
                    "context_from job {ctx} not found"
                )));
            }
        }
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let id = format!("{}-{}", slugify(&label), n);
        let job = Job {
            id: id.clone(),
            label,
            expression: schedule.expression().to_owned(),
            zone: tz.name().to_owned(),
            schedule,
            tz,
            payload: JobPayload {
                prompt: new.prompt,
                cwd: new.cwd,
                context_from: new.context_from,
            },
            state: JobState::Active,
            created_at: Utc::now(),
        };
        self.store.insert(job.clone())?;
        Ok(job)
    }

    /// Fetch one job by id.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] when unknown.
    pub async fn get(&self, id: &str) -> ScheduleResult<Job> {
        self.store
            .get(id)?
            .ok_or_else(|| ScheduleError::Job(format!("job {id} not found")))
    }

    /// All jobs, sorted by id.
    ///
    /// # Errors
    ///
    /// Propagates store errors.
    pub async fn list(&self) -> ScheduleResult<Vec<Job>> {
        self.store.list()
    }

    /// Pause a job (it stops firing; schedule is retained).
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] when unknown.
    pub async fn pause(&self, id: &str) -> ScheduleResult<Job> {
        self.set_state(id, JobState::Paused).await
    }

    /// Resume a paused job.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] when unknown.
    pub async fn resume(&self, id: &str) -> ScheduleResult<Job> {
        self.set_state(id, JobState::Active).await
    }

    /// Remove a job and its run history. Returns whether it existed.
    ///
    /// # Errors
    ///
    /// Propagates store errors.
    pub async fn remove(&self, id: &str) -> ScheduleResult<bool> {
        let _guard = self.mutation_lock.lock().await;
        self.store.remove(id)
    }

    /// Record one finished run in the job's history.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] when the job is unknown.
    pub async fn record_run(&self, run: RunRecord) -> ScheduleResult<()> {
        if self.store.get(&run.job_id)?.is_none() {
            return Err(ScheduleError::Job(format!("job {} not found", run.job_id)));
        }
        self.store.record_run(run)
    }

    /// Run history for one job, oldest first.
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] when unknown.
    pub async fn runs_for(&self, id: &str) -> ScheduleResult<Vec<RunRecord>> {
        if self.store.get(id)?.is_none() {
            return Err(ScheduleError::Job(format!("job {id} not found")));
        }
        self.store.runs_for(id)
    }

    /// Jobs due at `now`: active jobs whose next run after `now - tick`
    /// is at or before `now`. This is a pure query (no firing, no
    /// history mutation) so a ticker loop owns side effects.
    ///
    /// A job is due when its next run in `(now - tick, now]` exists —
    /// i.e. a run time falls inside the tick window ending at `now`.
    /// Paused jobs and schedules with no run in the horizon are skipped.
    ///
    /// # Errors
    ///
    /// Propagates store errors. `tick` of zero returns due jobs whose
    /// run time equals `now` exactly (window of a single instant).
    pub async fn due_jobs(
        &self,
        now: DateTime<Utc>,
        tick: std::time::Duration,
    ) -> ScheduleResult<Vec<Job>> {
        let tick_secs = i64::try_from(tick.as_secs()).unwrap_or(i64::MAX);
        let window_start = now
            - chrono::Duration::seconds(tick_secs)
            - chrono::Duration::nanoseconds(i64::from(tick.subsec_nanos()));
        let mut due = Vec::new();
        for job in self.store.list()? {
            if job.state != JobState::Active {
                continue;
            }
            let next = match job.schedule.next_after(window_start, job.tz) {
                Ok(dt) => dt.with_timezone(&Utc),
                Err(_) => continue,
            };
            if next <= now {
                due.push(job);
            }
        }
        Ok(due)
    }

    async fn set_state(&self, id: &str, state: JobState) -> ScheduleResult<Job> {
        let _guard = self.mutation_lock.lock().await;
        let mut job = self
            .store
            .get(id)?
            .ok_or_else(|| ScheduleError::Job(format!("job {id} not found")))?;
        job.state = state;
        self.store.replace(job.clone())?;
        Ok(job)
    }
}

/// Lowercase slug for job ids: alphanumerics and `-`, others become `-`.
fn slugify(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if out.chars().last().is_some_and(|c| c != '-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "job".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, mi, s)
            .single()
            .expect("test time")
    }

    #[tokio::test]
    async fn create_list_pause_resume_remove() {
        let reg = JobRegistry::in_memory();
        let job = reg
            .create(NewJob::new(
                "morning",
                "0 9 * * *",
                "Europe/Berlin",
                "say hi",
            ))
            .await
            .expect("create");
        assert_eq!(job.state, JobState::Active);
        assert_eq!(job.zone, "Europe/Berlin");
        let jobs = reg.list().await.expect("list");
        assert_eq!(jobs.len(), 1);

        let paused = reg.pause(&job.id).await.expect("pause");
        assert!(paused.is_paused());
        // Paused jobs report no next run.
        assert!(paused.next_run_after(utc(2026, 1, 1, 0, 0, 0)).is_err());
        // ... and are never due.
        let due = reg
            .due_jobs(
                utc(2026, 1, 15, 8, 0, 0),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("due");
        assert!(due.is_empty());

        let resumed = reg.resume(&job.id).await.expect("resume");
        assert_eq!(resumed.state, JobState::Active);
        let next = resumed
            .next_run_after(utc(2026, 1, 15, 7, 0, 0))
            .expect("next");
        assert_eq!(next.to_rfc3339(), "2026-01-15T09:00:00+01:00");

        assert!(reg.remove(&job.id).await.expect("remove"));
        assert!(!reg.remove(&job.id).await.expect("remove again"));
        assert!(reg.list().await.expect("list").is_empty());
    }

    #[tokio::test]
    async fn duplicate_labels_get_distinct_ids() {
        let reg = JobRegistry::in_memory();
        let a = reg
            .create(NewJob::new("x", "0 9 * * *", "UTC", "p"))
            .await
            .expect("a");
        let b = reg
            .create(NewJob::new("x", "0 9 * * *", "UTC", "p"))
            .await
            .expect("b");
        assert_ne!(a.id, b.id);
    }

    #[tokio::test]
    async fn invalid_create_is_rejected() {
        let reg = JobRegistry::in_memory();
        assert!(
            reg.create(NewJob::new("", "0 9 * * *", "UTC", "p"))
                .await
                .is_err()
        );
        assert!(
            reg.create(NewJob::new("x", "nonsense", "UTC", "p"))
                .await
                .is_err()
        );
        assert!(
            reg.create(NewJob::new("x", "0 9 * * *", "Mars/Olympus", "p"))
                .await
                .is_err()
        );
        assert!(
            reg.create(NewJob {
                label: "x".into(),
                expression: "0 9 * * *".into(),
                zone: "UTC".into(),
                prompt: "p".into(),
                cwd: None,
                context_from: Some("missing".into()),
            })
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn run_history_is_recorded_in_order() {
        let reg = JobRegistry::in_memory();
        let job = reg
            .create(NewJob::new("h", "0 9 * * *", "UTC", "p"))
            .await
            .expect("create");
        for i in 0..3 {
            reg.record_run(RunRecord {
                job_id: job.id.clone(),
                started_at: utc(2026, 1, 1, 9, 0, i),
                finished_at: Some(utc(2026, 1, 1, 9, 0, i)),
                outcome: RunOutcomeKind::Success,
                summary: format!("run {i}"),
                duration_ms: Some(10),
            })
            .await
            .expect("record");
        }
        let runs = reg.runs_for(&job.id).await.expect("runs");
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].summary, "run 0");
        assert_eq!(runs[2].summary, "run 2");
        assert!(
            reg.runs_for("missing")
                .await
                .expect_err("unknown job")
                .to_string()
                .contains("not found")
        );
    }

    #[tokio::test]
    async fn due_jobs_respects_tick_window() {
        let reg = JobRegistry::in_memory();
        // 09:00 Berlin = 08:00 UTC in January.
        reg.create(NewJob::new("d", "0 9 * * *", "Europe/Berlin", "p"))
            .await
            .expect("create");
        // Tick window (07:59, 08:00] contains 09:00 Berlin -> due.
        let due = reg
            .due_jobs(
                utc(2026, 1, 15, 8, 0, 0),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("due");
        assert_eq!(due.len(), 1);
        // One minute later the run has left the window -> not due.
        let later = reg
            .due_jobs(
                utc(2026, 1, 15, 8, 1, 0),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("due");
        assert!(later.is_empty());
        // Long before the run -> not due.
        let early = reg
            .due_jobs(
                utc(2026, 1, 15, 6, 0, 0),
                std::time::Duration::from_secs(60),
            )
            .await
            .expect("due");
        assert!(early.is_empty());
    }

    #[test]
    fn slugify_handles_noise() {
        assert_eq!(slugify("Morning Report!"), "morning-report");
        assert_eq!(slugify("!!!"), "job");
        assert_eq!(slugify("  a  b  "), "a-b");
    }
}
