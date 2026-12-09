//! Built-in tools: `fs.*`, `shell.run`, `git.*`, `web.*`.
//!
//! Phase 1 registers: `fs.read`, `fs.write`, `fs.edit`, `fs.ls`,
//! `fs.grep`, `shell.run`, `git.status`, `git.diff`, `git.log`.
//! `web.fetch` / `web.search` (SSRF-guarded static fetch, SearXNG
//! endpoint via `PRIMECORTEX_WEB_SEARCH_URL`) plus the honest-
//! `Unsupported` `browser.fetch` placeholder joined in a later phase
//! (blueprint §6); real browser automation still follows there.

pub mod edit;
pub mod fs;
pub mod git;
pub(crate) mod glob;
pub(crate) mod grep_match;
pub(crate) mod path;
pub mod shell;
pub(crate) mod walk;
pub mod web;
pub(crate) mod web_html;
pub(crate) mod web_http;
pub mod write;

// Re-exported for the security hook pipeline (primecortex-core): one
// secret-key definition shared by shell env scrubbing and redaction
// defaults, so the two policies can never drift apart.
pub use shell::{is_secret_key, scrubbed_env};

pub use edit::EditFileTool;
pub use fs::{GrepTool, ListDirTool, ReadFileTool};
pub use git::{GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool};
pub use shell::ShellRunTool;
pub use web::{BrowserFetchTool, WebFetchTool, WebSearchTool};
pub use write::WriteFileTool;
