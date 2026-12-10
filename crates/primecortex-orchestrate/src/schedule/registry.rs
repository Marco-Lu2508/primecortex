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

/// Default cap on retained run records per job (newest kept, oldest
/// dropped). Bounds `schedule.json` growth for chatty schedules.
pub const DEFAULT_MAX_RUNS_PER_JOB: usize = 20;

/// What to do with runs missed while the ticker was down (or while a
/// previous tick was still busy firing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CatchUpPolicy {
    /// Fire at most once for the whole missed stretch (the latest
    /// missed slot). Missed slots are collapsed, never replayed one
    /// by one — a backlogged every-second job must not burst N turns
    /// on restart.
    #[default]
    FireOnce,
    /// Skip all missed runs; only slots inside the current tick
    /// window fire (legacy `due_jobs` behaviour).
    SkipMissed,
    /// Replay every missed slot since `since`, oldest first, capped
    /// at `max_burst` slots (default [`DEFAULT_CATCH_UP_BURST`]).
    CatchUp {
        /// Hard cap on replayed slots per job per tick.
        max_burst: usize,
    },
}

/// Default burst cap for [`CatchUpPolicy::CatchUp`].
pub const DEFAULT_CATCH_UP_BURST: usize = 3;

impl CatchUpPolicy {
    /// Parse a CLI-ish spelling (`skip`, `once`/`fire-once`, `catch-up`).
    ///
    /// # Errors
    ///
    /// [`ScheduleError::Job`] on an unknown spelling.
    pub fn parse(text: &str) -> ScheduleResult<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "skip" | "skip-missed" | "skip_missed" => Ok(Self::SkipMissed),
            "once" | "fire-once" | "fire_once" | "" => Ok(Self::FireOnce),
            "catch-up" | "catch_up" | "catchup" => Ok(Self::CatchUp {
                max_burst: DEFAULT_CATCH_UP_BURST,
            }),
            other => Err(ScheduleError::Job(format!(
                "unknown catch-up policy {other:?} (expected skip|once|catch-up)"
            ))),
        }
    }

    /// Stable spelling for logs/config echo.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SkipMissed => "skip",
            Self::FireOnce => "once",
            Self::CatchUp { .. } => "catch-up",
        }
    }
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
    /// An empty store retaining [`DEFAULT_MAX_RUNS_PER_JOB`] runs per job.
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
        let history = guard.entry(run.job_id.clone()).or_default();
        history.push(run);
        // Rotation: keep only the newest N records per job so the
        // persisted history (schedule.json) stays bounded.
        let excess = history.len().saturating_sub(DEFAULT_MAX_RUNS_PER_JOB);
        if excess > 0 {
            history.drain(..excess);
        }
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

    /// Jobs due since `since`, under `policy`: returns one entry per
    /// slot that should fire now (a job with `CatchUp` may appear
    /// several times, oldest slot first). Pure query like
    /// [`JobRegistry::due_jobs`]; the ticker owns firing.
    ///
    /// - [`CatchUpPolicy::SkipMissed`]: only slots in
    ///   `(now - tick, now]` (identical to `due_jobs`).
    /// - [`CatchUpPolicy::FireOnce`]: at most one entry per job —
    ///   the latest missed slot in `(since, now]`.
    /// - [`CatchUpPolicy::CatchUp`]: every missed slot in
    ///   `(since, now]`, capped at `max_burst` *latest* slots per job.
    ///
    /// # Errors
    ///
    /// Propagates store errors.
    pub async fn due_jobs_since(
        &self,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
        tick: std::time::Duration,
        policy: CatchUpPolicy,
    ) -> ScheduleResult<Vec<Job>> {
        let jobs = self.store.list()?;
        let mut out: Vec<Job> = Vec::new();
        for job in jobs {
            if job.state != JobState::Active {
                continue;
            }
            match policy {
                CatchUpPolicy::SkipMissed => {
                    let due = self.due_one(&job, now, tick)?;
                    if due {
                        out.push(job);
                    }
                }
                CatchUpPolicy::FireOnce => {
                    if self.has_slot_after(&job, since, now)? {
                        out.push(job);
                    }
                }
                CatchUpPolicy::CatchUp { max_burst } => {
                    let slots = self.slots_in(&job, since, now, max_burst)?;
                    for _ in 0..slots {
                        out.push(job.clone());
                    }
                }
            }
        }
        Ok(out)
    }

    fn due_one(
        &self,
        job: &Job,
        now: DateTime<Utc>,
        tick: std::time::Duration,
    ) -> ScheduleResult<bool> {
        let tick_secs = i64::try_from(tick.as_secs()).unwrap_or(i64::MAX);
        let window_start = now
            - chrono::Duration::seconds(tick_secs)
            - chrono::Duration::nanoseconds(i64::from(tick.subsec_nanos()));
        match job.schedule.next_after(window_start, job.tz) {
            Ok(dt) => Ok(dt.with_timezone(&Utc) <= now),
            Err(_) => Ok(false),
        }
    }

    fn has_slot_after(
        &self,
        job: &Job,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> ScheduleResult<bool> {
        match job.schedule.next_after(since, job.tz) {
            Ok(dt) => Ok(dt.with_timezone(&Utc) <= now),
            Err(_) => Ok(false),
        }
    }

    /// Count of slots in `(since, now]`, capped at `cap` (returns the
    /// cap when the true count is higher — the *latest* slots fire).
    fn slots_in(
        &self,
        job: &Job,
        since: DateTime<Utc>,
        now: DateTime<Utc>,
        cap: usize,
    ) -> ScheduleResult<usize> {
        if cap == 0 {
            return Ok(0);
        }
        let mut cursor = since;
        let mut count = 0usize;
        while let Ok(dt) = job.schedule.next_after(cursor, job.tz) {
            let when = dt.with_timezone(&Utc);
            if when > now {
                break;
            }
            count += 1;
            if count >= cap {
                // Cap reached: remaining (older-than-latest) slots are
                // dropped by policy; firing `cap` times now is the
                // documented behaviour.
                break;
            }
            cursor = when;
        }
        Ok(count)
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

    #[tokio::test]
    async fn run_history_rotates_to_newest_n() {
        let reg = JobRegistry::in_memory();
        let job = reg
            .create(NewJob::new("rot", "0 9 * * *", "UTC", "p"))
            .await
            .expect("create");
        let total = DEFAULT_MAX_RUNS_PER_JOB + 5;
        for i in 0..total {
            reg.record_run(RunRecord {
                job_id: job.id.clone(),
                started_at: utc(2026, 1, 1, 9, 0, 0)
                    + chrono::Duration::seconds(i64::try_from(i).expect("i64")),
                finished_at: None,
                outcome: RunOutcomeKind::Success,
                summary: format!("run {i}"),
                duration_ms: None,
            })
            .await
            .expect("record");
        }
        let runs = reg.runs_for(&job.id).await.expect("runs");
        assert_eq!(runs.len(), DEFAULT_MAX_RUNS_PER_JOB);
        assert_eq!(runs[0].summary, "run 5", "oldest five dropped");
        assert_eq!(
            runs.last().expect("last").summary,
            format!("run {}", total - 1)
        );
    }

    #[tokio::test]
    async fn catch_up_policies_collapse_or_skip_missed_slots() {
        let reg = JobRegistry::in_memory();
        // Every-second job: slots at :00,:01,:02,:03,:04…
        reg.create(NewJob::new("sec", "* * * * * *", "UTC", "p"))
            .await
            .expect("create");
        let since = utc(2026, 1, 1, 0, 0, 0);
        let now = utc(2026, 1, 1, 0, 0, 4);
        let tick = std::time::Duration::from_secs(1);

        // FireOnce (default): the whole missed stretch fires once.
        let once = reg
            .due_jobs_since(since, now, tick, CatchUpPolicy::FireOnce)
            .await
            .expect("once");
        assert_eq!(once.len(), 1, "missed stretch collapses to one firing");

        // SkipMissed: only the current tick window (now-1s, now].
        let skip = reg
            .due_jobs_since(since, now, tick, CatchUpPolicy::SkipMissed)
            .await
            .expect("skip");
        assert_eq!(skip.len(), 1, "only the :04 slot is in-window");
        // ... and with a since far in the past it stays window-only:
        let long_ago = utc(2025, 12, 31, 0, 0, 0);
        let skip_ago = reg
            .due_jobs_since(long_ago, now, tick, CatchUpPolicy::SkipMissed)
            .await
            .expect("skip ago");
        assert_eq!(skip_ago.len(), 1, "skip never replays the backlog");

        // CatchUp: replay missed slots, capped at max_burst.
        let burst = reg
            .due_jobs_since(since, now, tick, CatchUpPolicy::CatchUp { max_burst: 2 })
            .await
            .expect("burst");
        assert_eq!(burst.len(), 2, "burst capped at max_burst");

        // ParseSpellings + labels.
        assert_eq!(
            CatchUpPolicy::parse("skip").expect("p"),
            CatchUpPolicy::SkipMissed
        );
        assert_eq!(
            CatchUpPolicy::parse("once").expect("p"),
            CatchUpPolicy::FireOnce
        );
        assert_eq!(
            CatchUpPolicy::parse("catch-up").expect("p"),
            CatchUpPolicy::CatchUp {
                max_burst: DEFAULT_CATCH_UP_BURST
            }
        );
        assert!(CatchUpPolicy::parse("bogus").is_err());
    }
}
