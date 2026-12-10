//! Tool trait, registry and built-in tools.
//!
//! Phase-1 built-ins: `fs.read`, `fs.write`, `fs.edit`, `fs.ls`,
//! `fs.grep`, `shell.run` (approval-gated), `git.status`, `git.diff`,
//! `git.log` — plus `web.fetch`, `web.search`, `browser.fetch` (real
//! Chromium/CDP rendering when `PRIMECORTEX_CHROMIUM` is set, honest
//! `Unsupported` otherwise), interactive PTY sessions
//! (`shell.open`/`write`/`read`/`kill`), `voice.transcribe`
//! (local whisper.cpp, honest `Unsupported` when unconfigured),
//! `image.read` (local image inspection + capped base64 preview),
//! `diff.view` (per-file read-only diff review) and `code.exec`
//! (honest `Unsupported` without a configured sandbox launcher).
//! All registered by [`builtin_registry`] so callers wire them with one
//! line. The registry contract lands in phase 1 so the core loop and
//! evals have something real to drive.

pub mod builtins;
pub mod mcp_bridge;
pub mod registry;

pub use builtins::{
    BrowserFetchTool, CodeExecTool, ComputerClickTool, ComputerScreenshotTool, ComputerTypeTool,
    DiffViewTool, EditFileTool, GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool, GrepTool,
    ImageGenerateTool, ImageReadTool, ListDirTool, ReadFileTool, ShellKillTool, ShellOpenTool,
    ShellReadTool, ShellRunTool, ShellWriteTool, VisionAnalyzeTool, VoiceSpeakTool, VoiceStatus,
    VoiceTranscribeTool, WebFetchTool, WebSearchTool, WriteFileTool, voice_status,
};
pub use mcp_bridge::{
    LoadedMcp, McpConfig, McpServerConfig, load_mcp_config, load_mcp_into, mcp_config_path,
};
pub use registry::ToolRegistry;

/// Build a [`ToolRegistry`] pre-populated with every built-in:
/// `fs.read`, `fs.write`, `fs.edit`, `fs.ls`, `fs.grep`, `shell.run`,
/// `git.status`, `git.diff`, `git.log`, `git.commit`, `web.fetch`,
/// `web.search`, `browser.fetch`, `shell.open`/`write`/`read`/`kill`,
/// `voice.transcribe`, `image.read`, `diff.view`, `code.exec`.
#[must_use]
pub fn builtin_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(std::sync::Arc::new(ReadFileTool));
    registry.register(std::sync::Arc::new(WriteFileTool));
    registry.register(std::sync::Arc::new(EditFileTool));
    registry.register(std::sync::Arc::new(ListDirTool));
    registry.register(std::sync::Arc::new(GrepTool));
    registry.register(std::sync::Arc::new(ShellRunTool));
    registry.register(std::sync::Arc::new(ShellOpenTool));
    registry.register(std::sync::Arc::new(ShellWriteTool));
    registry.register(std::sync::Arc::new(ShellReadTool));
    registry.register(std::sync::Arc::new(ShellKillTool));
    registry.register(std::sync::Arc::new(VoiceTranscribeTool));
    // voice.speak is real when a local TTS binary (espeak/piper) is
    // installed; without one it returns an honest Unsupported naming
    // what was looked for — never fabricated audio.
    registry.register(std::sync::Arc::new(VoiceSpeakTool::new()));
    registry.register(std::sync::Arc::new(GitStatusTool));
    registry.register(std::sync::Arc::new(GitDiffTool));
    registry.register(std::sync::Arc::new(DiffViewTool));
    registry.register(std::sync::Arc::new(GitLogTool));
    registry.register(std::sync::Arc::new(GitCommitTool));
    registry.register(std::sync::Arc::new(WebFetchTool));
    registry.register(std::sync::Arc::new(WebSearchTool));
    registry.register(std::sync::Arc::new(ImageReadTool));
    // image.generate / vision.analyze are real only with an
    // operator-configured backend (PRIMECORTEX_IMAGE_CMD /
    // PRIMECORTEX_VISION_*); without one they return an honest
    // Unsupported — never fabricated media or analysis.
    registry.register(std::sync::Arc::new(ImageGenerateTool));
    registry.register(std::sync::Arc::new(VisionAnalyzeTool));
    // computer.* are honest hooks: screenshot is real only with a
    // configured local tool (PRIMECORTEX_SCREENSHOT_CMD); click/type
    // always return Unsupported naming the missing GUI backend —
    // PrimeCortex fakes no GUI automation.
    registry.register(std::sync::Arc::new(ComputerScreenshotTool));
    registry.register(std::sync::Arc::new(ComputerClickTool));
    registry.register(std::sync::Arc::new(ComputerTypeTool));
    // code.exec is real only with an operator-configured sandbox
    // launcher (PRIMECORTEX_CODE_SANDBOX); without it the tool returns
    // an honest Unsupported and runs nothing — never a fake sandbox.
    registry.register(std::sync::Arc::new(CodeExecTool));
    // browser.fetch is real when PRIMECORTEX_CHROMIUM names a local
    // Chromium binary (CDP rendering); without it the tool returns an
    // honest Unsupported naming the env var — never a fake fetch.
    registry.register(std::sync::Arc::new(BrowserFetchTool));
    registry
}

use async_trait::async_trait;
use primecortex_types::{Result, ToolDefinition, ToolOutput};

/// Execution context handed to every tool run.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Working directory tools operate in.
    pub cwd: String,
    /// Session this run belongs to (for audit logs).
    pub session_id: String,
}

/// A callable tool.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Static definition advertised to the provider.
    fn definition(&self) -> ToolDefinition;

    /// Run the tool with validated JSON arguments.
    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput>;
}
