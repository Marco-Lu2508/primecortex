//! Subagent delegation, parallel waves, scheduling, agent messaging,
//! bounded autonomous runs and the keep-alive daemon.
//!
//! A wave runs independent child goals concurrently (each on its own
//! provider/agent instance) and collects structured outcomes
//! ([`ChildStatus`]). Scheduling ([`schedule`]) adds cron jobs with
//! IANA zones, run history, and heartbeats on top (Blueprint §1
//! Scheduling row, §2.7 orchestration). [`messaging`] adds a bounded
//! in-process message bus so the parent can steer running children;
//! [`autonomous`] bounds multi-turn runs by turns/tokens/time with an
//! optional quality gate; [`daemon`] keeps heartbeats/sessions alive
//! in a detached process (PID file + log follow, no systemd).

pub mod autonomous;
pub mod daemon;
pub mod messaging;
pub mod schedule;
pub mod wave;

pub use autonomous::{
    AutonomousBudget, AutonomousOutcome, AutonomousStop, GateOutcome, run_autonomous,
};
pub use daemon::{
    DAEMON_HEARTBEATS_FILE, DAEMON_LOG_FILE, DAEMON_PID_FILE, DaemonHeartbeat, DaemonPaths,
    DaemonStatus, daemon_status, follow_log_once, load_heartbeats, parse_heartbeat_spec, pid_alive,
    read_pid, run_daemon_loop, save_heartbeats, spawn_daemon, stop_daemon,
};
pub use messaging::{BusMessage, BusSend, INBOX_CAPACITY, MessageBus};
pub use schedule::{
    CatchUpPolicy, CronSchedule, DEFAULT_CATCH_UP_BURST, DEFAULT_MAX_RUNS_PER_JOB, Heartbeat,
    InMemoryJobStore, Job, JobRegistry, JobState, JobStore, NewJob, RunOutcomeKind, RunRecord,
    ScheduleError, ScheduleResult,
};
pub use wave::{
    ChildOutcome, ChildStatus, ChildTask, WaveConfig, WaveHandle, run_wave, run_wave_spawned,
    run_wave_with,
};
