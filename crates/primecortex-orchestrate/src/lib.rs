//! Subagent delegation, parallel waves, and scheduling.
//!
//! A wave runs independent child goals concurrently (each on its own
//! provider/agent instance) and collects structured outcomes
//! ([`ChildStatus`]). Scheduling ([`schedule`]) adds cron jobs with
//! IANA zones, run history, and heartbeats on top (Blueprint §1
//! Scheduling row, §2.7 orchestration).

pub mod schedule;
pub mod wave;

pub use schedule::{
    CatchUpPolicy, CronSchedule, DEFAULT_CATCH_UP_BURST, DEFAULT_MAX_RUNS_PER_JOB, Heartbeat,
    InMemoryJobStore, Job, JobRegistry, JobState, JobStore, NewJob, RunOutcomeKind, RunRecord,
    ScheduleError, ScheduleResult,
};
pub use wave::{ChildOutcome, ChildStatus, ChildTask, WaveConfig, run_wave, run_wave_with};
