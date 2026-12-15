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
//! [`delegation`] adds non-blocking handoffs to other ACP agents /
//! Personal Assistants (`@agent:`/`@assistant:`), [`catalog`] probes
//! installed agent binaries, [`handoff`] detaches a session to a local
//! daemon process, and [`assistants`] stores reusable assistant specs.

pub mod assistants;
pub mod autonomous;
pub mod catalog;
pub mod daemon;
pub mod delegation;
pub mod handoff;
pub mod inbox;
pub mod messaging;
pub mod proactive;
pub mod rlm_bridge;
pub mod routines;
pub mod schedule;
pub mod schedule_tool;
pub mod teams;
pub mod wave;

pub use assistants::{
    ASSISTANTS_FILE_NAME, AssistantStore, PersonalAssistant, assistants_path, open_assistant_store,
};
pub use autonomous::{
    AutonomousBudget, AutonomousOutcome, AutonomousStop, DEFAULT_GATE_TIMEOUT, GateOutcome,
    run_autonomous,
};
pub use catalog::{
    AcpProbe, AgentEntry, AgentLaunch, CatalogResult, PRIMECORTEX_BIN_ENV, catalog_entry,
    not_installed_error, probe_acp, probe_catalog, probe_catalog_with,
};
pub use daemon::{
    DAEMON_HEARTBEATS_FILE, DAEMON_LOG_FILE, DAEMON_PID_FILE, DAEMON_TOKEN_ENV, DaemonHeartbeat,
    DaemonPaths, DaemonStatus, MIN_HEARTBEAT_INTERVAL_SECS, advance_tick, daemon_status,
    follow_log_once, load_heartbeats, load_heartbeats_detailed, parse_heartbeat_spec, pid_alive,
    pid_belongs_to_daemon, read_pid, read_pid_token, run_daemon_loop, save_heartbeats,
    spawn_daemon, stop_daemon,
};
pub use delegation::{
    DEFAULT_DELEGATION_DEPTH, Delegation, DelegationContext, DelegationHub, DelegationStatus,
    MAX_DELEGATION_DEPTH, handoff,
};
pub use handoff::{
    DAEMON_STATUS_FILE_NAME, HandoffRecord, HandoffStore, daemon_binary, spawn_daemon_detached,
};
pub use inbox::{InboxMessage, InboxStore, NotifyUserTool};
pub use messaging::{BusMessage, BusSend, INBOX_CAPACITY, MessageBus};
pub use proactive::triggers::{
    due_responsibilities, enqueue_event_check, in_quiet_hours, next_due_unix, responsibility_due,
};
pub use proactive::{
    AUTO_PAUSE_NO_ACCEPT_RUNS, AUTO_PAUSE_REASON, ActionCard, ActionCardStatus, CHECK_TIMEOUT_ENV,
    CardSource, DEEP_RESERVE_TOKENS, DEFAULT_CHECK_TIMEOUT_SECS, IgnoredPatternKind,
    IgnoredPatternRow, PROACTIVE_FILE_NAME, ProactiveGatewayTarget, ProactivePriority,
    ProactiveRunOutcome, ProactiveRunRecord, ProactiveRunRequest, ProactiveRunTrigger,
    ProactiveRunner, ProactiveRunnerOutcome, ProactiveState, ProactiveStore, SCAN_RESERVE_TOKENS,
    StandingResponsibility, build_proactive_readonly_registry, check_timeout, compute_state_hash,
    deliver_card_to_gateways, is_proactive_read_only_tool, parse_check_timeout_secs,
    run_responsibility_check,
};
pub use rlm_bridge::{
    DEFAULT_RLM_SPAWN_TIMEOUT, MAX_RLM_DEPTH, OrchestratedRlmBridge, rlm_session_depth,
};
pub use routines::{
    PLUGINS_DIR_NAME, PluginManifest, PluginStore, ROUTINES_FILE_NAME, RoutineSpec, RoutineStore,
    RoutineTrigger, SIGNATURE_MAX_SKEW_SECS, parse_signature_timestamp, verify_webhook_hmac,
    verify_webhook_hmac_at,
};
pub use schedule::{
    CatchUpPolicy, CronSchedule, DEFAULT_CATCH_UP_BURST, DEFAULT_MAX_RUNS_PER_JOB, Heartbeat,
    InMemoryJobStore, Job, JobRegistry, JobState, JobStore, NewJob, RunOutcomeKind, RunRecord,
    ScheduleError, ScheduleResult,
};
pub use schedule_tool::ScheduleManageTool;
pub use teams::{BotTeam, TEAMS_FILE_NAME, TeamMember, TeamRunOutcome, TeamStore, run_team};
pub use wave::{
    ChildOutcome, ChildStatus, ChildTask, WaveConfig, WaveHandle, run_wave, run_wave_spawned,
    run_wave_with,
};
