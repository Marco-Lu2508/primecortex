//! Scheduling: cron jobs, heartbeats, and run history.
//!
//! Blueprint §1 (Scheduling/Cron row) and §2.7: cron dialect with IANA
//! zones, pausable jobs, run history, heartbeats. Phase 1 is in-memory
//! behind the [`JobStore`] trait; the firing ticker and the SQLite
//! store land in later waves — this module computes *when* things are
//! due and records *what ran*, it never runs prompts by itself.

pub mod cron;
pub mod error;
pub mod heartbeat;
pub mod registry;

pub use cron::{CronSchedule, MAX_SEARCH_DAYS, next_run, parse_zone};
pub use error::{ScheduleError, ScheduleResult};
pub use heartbeat::{Heartbeat, MIN_HEARTBEAT_INTERVAL};
pub use registry::{
    CatchUpPolicy, DEFAULT_CATCH_UP_BURST, DEFAULT_MAX_RUNS_PER_JOB, InMemoryJobStore, Job, JobId,
    JobPayload, JobRegistry, JobState, JobStore, NewJob, RunOutcomeKind, RunRecord,
};
