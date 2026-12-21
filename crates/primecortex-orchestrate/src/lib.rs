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
//!
//! # Multi-agent inventory (one row per mechanism)
//!
//! Spawn turns built by the orchestrate crate go through the one
//! child-turn substrate in [`delegation`] (`spawn_child_turn` for
//! provider-built agents, `spawn_child_turn_on` for a caller-owned
//! agent); stores listed with `store_json` write via
//! `store_json::save_json_file_atomic`.
//!
//! | Mechanism | Owner file | Spawn path | Store file | Status model | Substrate after T14 |
//! |---|---|---|---|---|---|
//! | core subagents | `primecortex-core/src/subagent.rs` | `subagent.delegate` → `SubagentManager::spawn` turns | in-memory registry (+ session transcripts) | `SubagentStatus` snapshots | core substrate itself (approver/token/budget rules reused, not re-implemented) |
//! | ACP server | `primecortex-acp/src/server.rs` | `session/prompt` agent turns | session store | ACP `stopReason` | unchanged (server split is a later task) |
//! | wave | `wave.rs` | `run_wave_spawned` workers | none (join outcomes) | `ChildStatus` | `spawn_child_turn` |
//! | teams | `teams.rs` | members via `run_wave_with`, then coordinator turn | `teams.json` (`store_json`) | per-member `ChildOutcome` | `spawn_child_turn` (both steps) |
//! | delegation | `delegation.rs` | `handoff`: self via wave, foreign over ACP stdio | in-memory `DelegationHub` | `DelegationStatus` | `spawn_child_turn` (self); foreign process unchanged |
//! | assistants | `assistants.rs` | no own execution; `@assistant:` → `delegation::handoff` | `assistants.json` (`store_json`) | — (store only) | delegation → wave → `spawn_child_turn` |
//! | local handoff | `handoff.rs` | detached `primecortex handoff daemon` process drains the queue | `handoffs.json`, `handoff-daemon.json` (`store_json` writes) | `queued`/`running`/`done`/`failed` strings | unchanged process model |
//! | catalog | `catalog.rs` | `probe_acp` (`initialize` only, no turns) | none | installed flag + `AcpProbe` | unchanged (discovery, not spawning) |
//! | messaging | `messaging.rs` | none; in-process bus steering wave children | none | `BusSend` | unchanged (the one bus) |
//! | RLM bridge | `rlm_bridge.rs` | `rlm.spawn`/`rlm.send` turns | in-memory agent map | `stop_reason` string + depth | `spawn_child_turn` |
//! | autonomous | `autonomous.rs` | successive turns on the caller's agent | none | `AutonomousStop` | `spawn_child_turn_on` (caller-agent seam) |
//! | cron/schedule | `schedule/{registry,cron,heartbeat}.rs` | ticker fires prompts as turns (CLI) | `schedule.json` (CLI-owned `FileJobStore`) | `JobState` + run records | unchanged |
//! | daemon heartbeats | `daemon.rs` | detached keep-alive process | `daemon-heartbeats.json` | `DaemonHeartbeat` records | unchanged |
//! | routines | `routines.rs` | webhook/interval triggers run by CLI/web hosts | `routines.json` | `RoutineSpec` state | unchanged |
//! | proactive | `proactive.rs` (→ `proactive/` in T13) | ticker evaluates responsibilities, delivers action cards | `proactive.json` | `ActionCardStatus` | unchanged by this task |
//! | A2A | `primecortex-a2a/src/lib.rs` | client tools call external agents; server-side tasks | in-memory task store | A2A task state | unchanged (external protocol) |
//! | vault team-sync | `primecortex-vault/src/{team_sync,vcs,db}.rs` | cross-container sync over HTTP/JSON, own VCS | own DB/VCS dirs | `TeamKnowledgeStatus` | unchanged (external sync protocol) |

pub mod action_ledger;
pub mod assistants;
pub mod audit_chain;
pub mod autonomous;
pub mod call_bridge;
pub mod catalog;
pub mod comms_policy;
pub mod contacts;
pub mod daemon;
pub mod daemon_proactive;
pub mod delegation;
pub mod dlp_firewall;
pub mod email_alias;
pub mod finance_math;
pub mod forget_topic;
pub mod handoff;
pub mod health_watchdog;
pub mod inbox;
pub mod meeting_notes;
pub mod messaging;
pub mod meta_supervisor;
pub mod open_loops;
pub mod proactive;
pub mod rbac;
pub mod rlm_bridge;
pub mod routines;
pub mod schedule;
pub mod schedule_tool;
pub(crate) mod store_json;
pub mod task_queue;
pub mod teams;
pub mod teams_policy;
pub mod version_store;
pub mod wave;
pub mod worktree;

pub use action_ledger::{
    ACTION_LEDGER_FILE_NAME, ActionLedger, ActionRecord, ActionState, ReserveVerdict,
};
pub use assistants::{
    ASSISTANTS_FILE_NAME, AssistantStore, PersonalAssistant, assistants_path, open_assistant_store,
};
pub use audit_chain::{AuditChain, AuditChainEntry, GENESIS_HASH};
pub use autonomous::{
    AutonomousBudget, AutonomousOutcome, AutonomousStop, DEFAULT_GATE_TIMEOUT, GateOutcome,
    run_autonomous,
};
pub use call_bridge::{CallDirection, CallSession, CallState, CallUtterance};
pub use catalog::{
    AcpProbe, AgentEntry, AgentLaunch, CatalogResult, PRIMECORTEX_BIN_ENV, catalog_entry,
    not_installed_error, probe_acp, probe_catalog, probe_catalog_with,
};
pub use comms_policy::{
    CommsPolicy, CommsRequest, CommsVerdict, DEFAULT_RECORDING_DISCLOSURE, evaluate_outbound_comm,
};
pub use contacts::{
    CONTACTS_FILE_NAME, Contact, ContactChannel, ContactStore, EscalationDecision, QuietHours,
    Urgency, decide_channel,
};
pub use daemon::{
    DAEMON_HEARTBEAT_TIMEOUT_ENV, DAEMON_HEARTBEATS_FILE, DAEMON_LOG_FILE, DAEMON_PID_FILE,
    DAEMON_TOKEN_ENV, DaemonHeartbeat, DaemonPaths, DaemonStatus, MIN_HEARTBEAT_INTERVAL_SECS,
    advance_tick, daemon_heartbeat_timeout, daemon_status, follow_log_once, load_heartbeats,
    load_heartbeats_detailed, parse_heartbeat_spec, pid_alive, pid_belongs_to_daemon, read_pid,
    read_pid_token, run_daemon_loop, save_heartbeats, spawn_daemon, stop_daemon,
};
pub use daemon_proactive::{
    DaemonProactiveSummary, inspect_daemon_proactive, summarize_proactive_state,
};
pub use delegation::{
    DEFAULT_DELEGATION_DEPTH, Delegation, DelegationContext, DelegationHub, DelegationStatus,
    MAX_DELEGATION_DEPTH, handoff,
};
pub use dlp_firewall::{
    FirewallFinding, FirewallReport, FirewallSeverity, ToolAnomalyDetector, luhn_valid,
    redact_sensitive, scan_text,
};
pub use email_alias::parse_loop_alias;
pub use finance_math::{
    InvoiceCheckRequest, InvoiceCheckResult, InvoiceLine, Money, reconcile_invoice,
};
pub use forget_topic::{ForgetReport, forget_topic};
pub use handoff::{
    DAEMON_STATUS_FILE_NAME, HandoffRecord, HandoffStore, daemon_binary, spawn_daemon_detached,
};
pub use health_watchdog::{HealthCheck, HealthReport, HealthStatus, run_watchdog};
pub use inbox::{InboxMessage, InboxStore, NotifyUserTool};
pub use meeting_notes::{
    MeetingActionItem, MeetingSummary, extract_meeting_summary, meeting_items_to_loops,
};
pub use messaging::{BusMessage, BusSend, INBOX_CAPACITY, MessageBus};
pub use meta_supervisor::{BottleneckFinding, SupervisorInput, analyze_bottlenecks};
pub use open_loops::{
    AutonomyTier, LoopEvent, MAX_LOOP_EVENTS, OPEN_LOOPS_FILE_NAME, OpenLoop, OpenLoopStatus,
    OpenLoopStore,
};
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
pub use rbac::{Permission, Principal, RbacRole, authorize};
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
pub use task_queue::{QueueTaskStatus, QueuedTask, TASK_QUEUE_FILE_NAME, TaskQueue};
pub use teams::{BotTeam, TEAMS_FILE_NAME, TeamMember, TeamRunOutcome, TeamStore, run_team};
pub use teams_policy::{
    ResourceMode, filter_registry_for_member, run_members_with_policy, team_has_policy,
};
pub use version_store::{VERSION_STORE_FILE_NAME, VersionEntry, VersionStore};
pub use wave::{
    ChildOutcome, ChildStatus, ChildTask, IsolationMode, WaveConfig, WaveHandle, run_wave,
    run_wave_spawned, run_wave_with,
};
pub use worktree::{
    WORKTREES_DIR, create_worktree, is_clean, remove_worktree, sanitize_label, worktrees_root,
};
