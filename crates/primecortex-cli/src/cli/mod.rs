//! Shared CLI plumbing: flag parsing, provider resolution, and agent
//! construction used by the subcommand implementations in `crate::commands`.
//!
//! The `use` block below is the former `main.rs` import block, kept here so
//! child modules can `use super::*;` exactly as the flat `main.rs` did.

use primecortex_acp::AcpServer;
use primecortex_cli::{
    approve_all_approver, data_dir_from_env, deny_all_approver, open_job_registry,
    open_memory_store, open_session_store, resolve_data_dir, skills_dir, stdin_is_terminal,
    terminal_approver,
};
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_provider::catalog::{ProvidersConfig, find_provider};
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_provider::retry::RetryConfig;
use primecortex_provider::routing::{ModelRole, ProviderRegistry, RoleRoute, RoutingConfig};
use primecortex_skills::SkillRegistry;
use primecortex_tools::{
    HarnessProfile, LoadedMcp, ToolRegistry, builtin_registry, load_mcp_into, mcp_config_path,
    profiled_registry,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod agent_build;
pub mod flags;
pub mod flags_groups;
pub mod flags_strict;
pub mod provider;
pub mod usage;

#[cfg(test)]
mod codemode_gate_tests;
#[cfg(test)]
mod flags_table_tests;

pub(crate) use agent_build::*;
pub(crate) use flags::*;
pub(crate) use flags_groups::*;
pub(crate) use provider::*;
pub(crate) use usage::USAGE;
