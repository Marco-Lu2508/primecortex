//! Subagent delegation, parallel waves, and scheduling.
//!
//! A wave runs independent child goals concurrently (each on its own
//! provider/agent instance) and collects structured outcomes
//! ([`ChildStatus`]). Scheduling ([`schedule`]) adds cron jobs with
//! IANA zones, run history, and heartbeats on top (Blueprint §1
//! Scheduling row, §2.7 orchestration).

pub mod assistants;
pub mod catalog;
pub mod delegation;
pub mod handoff;
pub mod schedule;
pub mod wave;

pub use assistants::{
    ASSISTANTS_FILE_NAME, AssistantStore, PersonalAssistant, assistants_path, open_assistant_store,
};
pub use catalog::{
    AcpProbe, AgentEntry, AgentLaunch, CatalogResult, PRIMECORTEX_BIN_ENV, catalog_entry,
    not_installed_error, probe_acp, probe_catalog, probe_catalog_with,
};
pub use delegation::{
    DEFAULT_DELEGATION_DEPTH, Delegation, DelegationContext, DelegationHub, DelegationStatus,
    MAX_DELEGATION_DEPTH, handoff,
};
pub use handoff::{
    DAEMON_STATUS_FILE_NAME, DaemonStatus, HANDOFF_DAEMON_BIN_ENV, HANDOFFS_FILE_NAME,
    HandoffRecord, HandoffStore, daemon_binary, spawn_daemon_detached,
};

pub use schedule::{
    CatchUpPolicy, CronSchedule, DEFAULT_CATCH_UP_BURST, DEFAULT_MAX_RUNS_PER_JOB, Heartbeat,
    InMemoryJobStore, Job, JobRegistry, JobState, JobStore, NewJob, RunOutcomeKind, RunRecord,
    ScheduleError, ScheduleResult,
};
pub use wave::{ChildOutcome, ChildStatus, ChildTask, WaveConfig, run_wave, run_wave_with};
