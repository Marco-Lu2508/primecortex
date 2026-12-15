//! Subcommand implementations, one module per command family.
//!
//! The `use` block below is the former `main.rs` import block (plus the
//! `crate::cli` plumbing), kept here so child modules can `use super::*;`
//! exactly as the flat `main.rs` did. `pub(crate) use <area>::*;` re-exports
//! keep every command reachable from the thin `main.rs` dispatch.

use crate::cli::*;
use primecortex_acp::AcpServer;
use primecortex_cli::tui::runtime::{TuiRuntime, tui_agent, tui_agent_without_approver};
use primecortex_cli::tui::state::Key as TuiKey;
use primecortex_cli::{
    MEMORY_DB_NAME, SCHEDULE_FILE_NAME, SESSION_DB_NAME, approve_all_approver, data_dir_from_env,
    deny_all_approver, ensure_dir, grep_sessions, open_job_registry, open_memory_store,
    open_session_store, parse_approval_answer, render_jsonl, render_markdown,
    render_transcript_json, resolve_data_dir, skills_dir, stdin_is_terminal, terminal_approver,
};
use primecortex_core::{Agent, AgentConfig, SessionSink, SessionStore, StoreSink};
use primecortex_eval::{Scenario, run_scenarios};
use primecortex_orchestrate::JobRegistry;
use primecortex_orchestrate::{ChildTask, Heartbeat, WaveConfig, run_wave_with};
use primecortex_provider::Provider;
use primecortex_provider::catalog::{PROVIDER_CATALOG, ProvidersConfig, find_provider, mask_key};
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_provider::retry::RetryConfig;
use primecortex_provider::routing::{ModelRole, ProviderRegistry, RoleRoute, RoutingConfig};
use primecortex_skills::{SkillRegistry, render_skill_md};
use primecortex_tools::{
    HarnessProfile, LoadedMcp, Tool, ToolContext, ToolRegistry, VoiceSpeakTool, builtin_registry,
    load_mcp_into, mcp_config_path, profiled_registry, voice_status,
};
use primecortex_types::{
    ContentPart, MemoryEntry, MemoryKind, Message, PrimeCortexError, Role, Session, SessionId,
    SkillStatus,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod acp;
pub mod auth;
pub mod batch;
pub mod daemon;
pub mod doctor;
pub mod eval;
pub mod eval_pilot;
pub mod gateways;
pub mod harness;
pub mod mcp;
pub mod memory;
pub mod plugins;
pub mod providers;
pub mod refine;
pub mod repl;
pub mod rollback;
pub mod run;
pub mod schedule;
pub mod sessions;
pub mod skills;
pub mod teams;
pub mod tui;
pub mod vault;
pub mod wave;
pub mod web;

pub(crate) use acp::*;
pub(crate) use auth::*;
pub(crate) use batch::*;
pub(crate) use daemon::*;
pub(crate) use doctor::*;
pub(crate) use eval::*;
pub(crate) use eval_pilot::*;
pub(crate) use gateways::*;
pub(crate) use harness::*;
pub(crate) use mcp::*;
pub(crate) use memory::*;
pub(crate) use plugins::*;
pub(crate) use providers::*;
pub(crate) use refine::*;
pub(crate) use repl::*;
pub(crate) use rollback::*;
pub(crate) use run::*;
pub(crate) use schedule::*;
pub(crate) use sessions::*;
pub(crate) use skills::*;
pub(crate) use teams::*;
pub(crate) use tui::*;
pub(crate) use vault::*;
pub(crate) use wave::*;
pub(crate) use web::*;
