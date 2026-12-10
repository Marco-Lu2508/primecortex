//! Built-in tools: `fs.*`, `shell.run`, `git.*`, `web.*`.
//!
//! Phase 1 registers: `fs.read`, `fs.write`, `fs.edit`, `fs.ls`,
//! `fs.grep`, `shell.run`, `git.status`, `git.diff`, `git.log`.
//! `web.fetch` / `web.search` (SSRF-guarded static fetch, SearXNG
//! endpoint via `PRIMECORTEX_WEB_SEARCH_URL`), `browser.fetch` (real
//! JS rendering via local headless Chromium/CDP, honest `Unsupported`
//! without `PRIMECORTEX_CHROMIUM`), interactive PTY sessions
//! (`shell.open`/`write`/`read`/`kill`) and `voice.transcribe`
//! (local whisper.cpp, honest `Unsupported` when unconfigured).

pub(crate) mod browser_cdp;
pub mod edit;
pub mod fs;
pub mod git;
pub(crate) mod glob;
pub(crate) mod grep_match;
pub(crate) mod path;
pub mod pty_shell;
pub mod shell;
pub mod voice;
pub(crate) mod walk;
pub mod web;
pub(crate) mod web_html;
pub(crate) mod web_http;
pub mod write;

// Re-exported for the security hook pipeline (primecortex-core): one
// secret-key definition shared by shell env scrubbing and redaction
// defaults, so the two policies can never drift apart.
pub use shell::{is_secret_key, scrubbed_env};

pub use browser_cdp::BrowserFetchTool;
pub use edit::EditFileTool;
pub use fs::{GrepTool, ListDirTool, ReadFileTool};
pub use git::{GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool};
pub use pty_shell::{ShellKillTool, ShellOpenTool, ShellReadTool, ShellWriteTool};
pub use shell::ShellRunTool;
pub use voice::{VoiceStatus, VoiceTranscribeTool, voice_status};
pub use web::{WebFetchTool, WebSearchTool};
pub use write::WriteFileTool;
