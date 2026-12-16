//! Subcommand implementations, one module per command family.
//!
//! The `use` block below is the former `main.rs` import block (plus the
//! `crate::cli` plumbing), kept here so child modules can `use super::*;`
//! exactly as the flat `main.rs` did. `pub(crate) use <area>::*;` re-exports
//! keep every command reachable from the thin `main.rs` dispatch.

use crate::cli::*;
use primecortex_cli::tui::runtime::{TuiRuntime, tui_agent, tui_agent_without_approver};
use primecortex_cli::tui::state::Key as TuiKey;
use primecortex_cli::{
    FileJobStore, MEMORY_DB_NAME, SCHEDULE_DB_NAME, SCHEDULE_FILE_NAME, SESSION_DB_NAME,
    approve_all_approver, deny_all_approver, ensure_dir, grep_sessions, open_job_registry,
    open_memory_store, open_session_store, render_jsonl, render_markdown, render_transcript_json,
    skills_dir,
};
use primecortex_core::{Agent, AgentConfig, SessionSink, SessionStore};
use primecortex_eval::{Scenario, run_scenarios};
use primecortex_orchestrate::JobRegistry;
use primecortex_orchestrate::{ChildTask, Heartbeat, WaveConfig, run_wave_with};
use primecortex_provider::Provider;
use primecortex_provider::catalog::{PROVIDER_CATALOG, ProvidersConfig, find_provider, mask_key};
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::routing::{ModelRole, ProviderRegistry};
use primecortex_skills::{SkillRegistry, render_skill_md};
use primecortex_tools::{
    ChromiumDoctorReport, HarnessProfile, Tool, ToolContext, ToolRegistry, VoiceSpeakTool,
    builtin_registry, chromium_doctor_report, mcp_config_path, profiled_registry, voice_status,
};
use primecortex_types::{
    ContentPart, MemoryEntry, MemoryKind, Message, PrimeCortexError, Role, Session, SessionId,
    SkillStatus,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Print a usage error to stderr and exit 2 — the single exit code
/// for every argument/usage error (CLI-24), so scripts can rely on
/// the documented convention instead of per-command 0/1/2 mixes.
pub(crate) fn exit_usage(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(2);
}

/// Drop guard closing every registered browser session
/// (Chromium process trees killed, ephemeral profile dirs
/// removed) when the owning CLI command ends — panic unwinds
/// included, where an awaited close cannot run. Normal paths
/// close explicitly first (the guard then finds an empty
/// registry). This exists because browser sessions live in a
/// process-global table that is never dropped at process exit,
/// and `std::process::exit` paths bypass destructors entirely —
/// callers must close explicitly BEFORE any process exit.
pub(crate) struct BrowserCleanupGuard;

impl Drop for BrowserCleanupGuard {
    fn drop(&mut self) {
        primecortex_tools::close_all_browser_sessions_sync();
    }
}

pub mod acp;
pub mod auth;
pub mod batch;
pub mod bench_fixtures;
pub mod bench_harness;
pub mod bench_score;
#[cfg(test)]
mod browser_cleanup_tests;
pub mod daemon;
pub mod doctor;
pub mod eval;
pub mod eval_pilot;
pub mod eval_skill;
pub mod gateways;
pub mod harness;
pub mod learning;
pub(crate) mod learning_feedback;
pub mod mcp;
pub mod memory;
pub mod memory_episodes;
pub mod memory_lessons;
#[cfg(test)]
mod memory_lessons_t44_tests;
#[cfg(test)]
mod memory_lessons_tests;
pub mod memory_lessons_views;
#[cfg(test)]
mod memory_reflect_tests;
pub mod plugins;
pub mod providers;
pub mod refine;
pub mod repl;
pub mod rollback;
pub mod run;
pub mod run_json;
pub mod run_session;
#[cfg(test)]
mod run_session_tests;
#[cfg(test)]
mod run_sink_tests;
pub mod schedule;
pub mod sessions;
pub(crate) mod sessions_purge;
pub mod skills;
pub mod teams;
pub mod trust;
pub mod tui;
pub mod vault;
pub mod wave;
pub mod web;

pub(crate) use acp::*;
pub(crate) use auth::*;
pub(crate) use batch::*;
pub(crate) use bench_fixtures::*;
pub(crate) use bench_harness::*;
pub(crate) use bench_score::*;
pub(crate) use daemon::*;
pub(crate) use doctor::*;
pub(crate) use eval::*;
pub(crate) use eval_pilot::*;
pub(crate) use eval_skill::*;
pub(crate) use gateways::*;
pub(crate) use harness::*;
pub(crate) use learning::*;
pub(crate) use mcp::*;
pub(crate) use memory::*;
pub(crate) use plugins::*;
pub(crate) use providers::*;
pub(crate) use refine::*;
pub(crate) use repl::*;
pub(crate) use rollback::*;
pub(crate) use run::*;
pub(crate) use run_json::*;
pub(crate) use run_session::*;
pub(crate) use schedule::*;
pub(crate) use sessions::*;
pub(crate) use skills::*;
pub(crate) use teams::*;
pub(crate) use trust::*;
pub(crate) use tui::*;
pub(crate) use vault::*;
pub(crate) use wave::*;
pub(crate) use web::*;
