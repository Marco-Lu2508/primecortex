//! Built-in tools: `fs.*`, `shell.run`, `git.*`.
//!
//! Phase 1 registers: `fs.read`, `fs.write`, `fs.edit`, `fs.ls`,
//! `fs.grep`, `shell.run`, `git.status`, `git.diff`, `git.log`.
//! `web.*` and the rest land in later phases (blueprint §6).

pub mod edit;
pub mod fs;
pub mod git;
pub(crate) mod glob;
pub(crate) mod grep_match;
pub(crate) mod path;
pub mod shell;
pub(crate) mod walk;
pub mod write;

// Re-exported for the security hook pipeline (primecortex-core): one
// secret-key definition shared by shell env scrubbing and redaction
// defaults, so the two policies can never drift apart.
pub use shell::{is_secret_key, scrubbed_env};

pub use edit::EditFileTool;
pub use fs::{GrepTool, ListDirTool, ReadFileTool};
pub use git::{GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool};
pub use shell::ShellRunTool;
pub use write::WriteFileTool;
