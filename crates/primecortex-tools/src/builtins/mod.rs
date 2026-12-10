//! Built-in tools: `fs.*`, `shell.run`, `git.*`, `web.*`.
//!
//! Phase 1 registers: `fs.read`, `fs.write`, `fs.edit`, `fs.ls`,
//! `fs.grep`, `shell.run`, `git.status`, `git.diff`, `git.log`.
//! `web.fetch` / `web.search` (SSRF-guarded static fetch, SearXNG
//! endpoint via `PRIMECORTEX_WEB_SEARCH_URL`), `browser.fetch` (real
//! JS rendering via local headless Chromium/CDP, honest `Unsupported`
//! without `PRIMECORTEX_CHROMIUM`), interactive PTY sessions
//! (`shell.open`/`write`/`read`/`kill`), `voice.transcribe`
//! (local whisper.cpp, honest `Unsupported` when unconfigured),
//! `voice.speak` (local espeak/piper/flite TTS, honest
//! `Unsupported` without a backend binary),
//! `image.read` (local image inspection + capped base64 preview),
//! `diff.view` (per-file read-only diff review), `code.exec`
//! (probed built-in sandbox snippet execution) and `programmatic`
//! (RLM-style persistent python3 REPL, no sandbox promises),
//! `image.generate`/`vision.analyze` (operator-backend hooks only)
//! and `computer.screenshot`/`computer.click`/`computer.type`
//! (screenshot via operator template or auto-detected
//! grim/scrot/import; click/type via real `xdotool` when
//! `DISPLAY` + `xdotool` exist, honest `Unsupported` otherwise).

pub(crate) mod browser_cdp;
pub mod code_exec;
pub(crate) mod computer;
pub mod diff_view;
pub mod edit;
pub mod fs;
pub mod git;
pub(crate) mod glob;
pub(crate) mod grep_match;
pub mod image;
pub(crate) mod media;
pub(crate) mod path;
pub mod programmatic;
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
pub use code_exec::CodeExecTool;
pub use computer::{
    ComputerClickTool, ComputerScreenshotTool, ComputerTypeTool, ScreenshotBackend,
};
pub use diff_view::DiffViewTool;
pub use edit::EditFileTool;
pub use fs::{GrepTool, ListDirTool, ReadFileTool};
pub use git::{GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool};
pub use image::ImageReadTool;
pub use media::{ImageGenerateTool, VisionAnalyzeTool};
pub use programmatic::ProgrammaticTool;
pub use pty_shell::{ShellKillTool, ShellOpenTool, ShellReadTool, ShellWriteTool};
pub use shell::ShellRunTool;
pub use voice::{
    TtsBackend, VoiceSpeakTool, VoiceStatus, VoiceTranscribeTool, detect_tts_backend,
    detect_tts_backend_with, voice_status,
};
pub use web::{WebFetchTool, WebSearchTool};
pub use write::WriteFileTool;
