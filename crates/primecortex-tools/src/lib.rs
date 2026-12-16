//! Tool trait, registry and built-in tools.
//!
//! Phase-1 built-ins: `fs.read`, `fs.write`, `fs.edit`, `fs.delete`,
//! `fs.move`, `fs.ls`,
//! `fs.grep`, `shell.run` (approval-gated), `git.status`, `git.diff`,
//! `git.log` — plus `web.fetch`, `web.search`, `browser.fetch` (real
//! Chromium/CDP rendering when `PRIMECORTEX_CHROMIUM` is set, honest
//! `Unsupported` otherwise), interactive PTY sessions
//! (`shell.open`/`write`/`read`/`kill`), `voice.transcribe`
//! (local whisper.cpp, honest `Unsupported` when unconfigured),
//! `voice.speak` (local espeak/piper/flite TTS, honest `Unsupported` without
//! a backend), `image.read` (local image inspection + capped base64 preview),
//! `diff.view` (per-file read-only diff review), `repo.map`
//! (cheap read-only Rust symbol index, line-heuristic on-demand scan), `code.exec`
//! (probed built-in sandbox execution) and `programmatic`
//! (RLM-style persistent python3 REPL — no sandbox promises).
//! All registered by [`builtin_registry`] so callers wire them with one
//! line. The registry contract lands in phase 1 so the core loop and
//! evals have something real to drive.

pub mod builtins;
pub mod mcp_bridge;
pub mod registry;

pub use builtins::attachments::{
    AttachmentRouteMode, AttachmentWire, DEFAULT_MAX_NATIVE_PDF_BYTES, ModelMediaCapabilities,
    RoutedAttachment, canonical_mime, extract_docx_text, extract_pdf_text, extract_pptx_text,
    extract_xlsx_markdown, route_attachment,
};
pub use builtins::browser_allowlist::{
    PrivateOriginAllowlist, browser_private_allowlist_for, clear_browser_private_allowlist,
    set_browser_private_allowlist,
};
pub use builtins::browser_diag::{ChromiumDoctorReport, chromium_doctor_report};
pub use builtins::browser_session::{
    BrowserCursorEvent, BrowserFrame, BrowserPageMeta, BrowserScreencastPacket, BrowserSessionInfo,
    BrowserTabInfo, close_all_browser_sessions, close_all_browser_sessions_sync,
    close_browser_session, web_browser_action, web_browser_available, web_browser_close,
    web_browser_close_tab, web_browser_cursor_at, web_browser_frame, web_browser_key,
    web_browser_key_fast, web_browser_list, web_browser_mouse, web_browser_mouse_fast,
    web_browser_navigate, web_browser_new_tab, web_browser_open, web_browser_resize,
    web_browser_resize_dpr, web_browser_subscribe_cursor, web_browser_subscribe_stream,
    web_browser_switch_tab, web_browser_tabs,
};
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use builtins::browser_session::{fake_shared_lock_for_tests, plant_fake_browser_for_tests};
pub use builtins::enterprise_plugins::test_enterprise_plugin;
pub use builtins::harness_config::{
    HarnessConfig, SUPPORTED_LANGUAGES, SUPPORTED_THEMES, register_harness_tools,
};
pub use builtins::native_plugins::{
    CanvasArtifact, GithubDeviceStart, NativePluginEntry, NativePluginView, NativePluginsConfig,
    builtin_plugin_catalog, list_canvas_artifacts, poll_github_device_flow,
    register_native_plugin_tools, start_github_device_flow, upsert_canvas_artifact,
    verify_github_token,
};
pub use builtins::plugin_oauth::{
    OAUTH_FAMILIES, OAuthAppCreds, OAuthAppsConfig, OAuthCompleteResult, OAuthFamilySpec,
    OAuthFamilyView, OAuthFlowStore, OAuthStartResult, dcr_resource_url_for,
    ensure_fresh_oauth_token, list_oauth_family_views, oauth_family_for,
    try_dynamic_client_registration,
};
pub use builtins::pty_shell::{
    PtySessionInfo, web_kill_session, web_list_sessions, web_open_session, web_read_session,
    web_resize_session, web_subscribe_session, web_write_session,
};
pub use builtins::{
    BridgedProgrammaticTool, BrowserCloseTool, BrowserCuaTool, BrowserEvalTool, BrowserFetchTool,
    BrowserFindTool, BrowserOpenProfileTool, BrowserOpenTool, BrowserRunTool,
    BrowserScreenshotTool, BrowserSnapshotTool, BrowserWaitTool, CodeExecTool, CodeModeExecuteTool,
    CodeModeSearchTool, ComputerClickTool, ComputerScreenshotTool, ComputerTypeTool, DiffViewTool,
    EditFileTool, FsDeleteTool, FsMoveTool, GitCommitTool, GitDiffTool, GitLogTool, GitStatusTool,
    GrepTool, ImageGenerateTool, ImageReadTool, ListDirTool, LspDiagnosticsTool, ProgrammaticTool,
    ReadFileTool, RepoMapTool, RlmSpawnBridge, SandboxBackend, SandboxOutput, ScreenshotBackend,
    ShellKillTool, ShellListTool, ShellOpenTool, ShellReadTool, ShellRunTool, ShellWaitTool,
    ShellWriteTool, TodoListTool, VisionAnalyzeTool, VoiceSpeakTool, VoiceStatus,
    VoiceTranscribeTool, WebFetchTool, WebSearchTool, WriteFileTool, register_codemode_tools,
    register_codemode_tools_with_gate, voice_status,
};
pub use mcp_bridge::{
    DeferredBuiltinTool, DeferredStore, LoadedMcp, McpConfig, McpServerConfig, ToolSearchTool,
    load_mcp_config, load_mcp_into, mcp_config_path,
};
pub use registry::{CallGate, GateVerdict, ToolCapabilities, ToolRegistry};

/// Build a [`ToolRegistry`] pre-populated with every built-in:
/// `fs.read`, `fs.write`, `fs.edit`, `fs.delete`, `fs.move`, `fs.ls`, `fs.grep`, `shell.run`,
/// `git.status`, `git.diff`, `git.log`, `git.commit`, `repo.map`,
/// `web.fetch`, `web.search`, `browser.fetch`, `shell.open`/`write`/`read`/`kill`,
/// `voice.transcribe`, `voice.speak`, `image.read`, `diff.view`,
/// `code.exec`, `programmatic`, `image.generate`, `vision.analyze`,
/// `computer.screenshot`/`click`/`type`.
#[must_use]
pub fn builtin_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(std::sync::Arc::new(ReadFileTool));
    registry.register(std::sync::Arc::new(WriteFileTool));
    registry.register(std::sync::Arc::new(EditFileTool));
    registry.register(std::sync::Arc::new(FsDeleteTool));
    registry.register(std::sync::Arc::new(FsMoveTool));
    registry.register(std::sync::Arc::new(ListDirTool));
    registry.register(std::sync::Arc::new(GrepTool));
    registry.register(std::sync::Arc::new(ShellRunTool));
    registry.register(std::sync::Arc::new(ShellOpenTool));
    registry.register(std::sync::Arc::new(ShellWriteTool));
    registry.register(std::sync::Arc::new(ShellReadTool));
    registry.register(std::sync::Arc::new(ShellWaitTool));
    registry.register(std::sync::Arc::new(ShellListTool));
    registry.register(std::sync::Arc::new(ShellKillTool));
    registry.register(std::sync::Arc::new(VoiceTranscribeTool));
    // voice.speak is real when a local TTS binary (espeak/piper/flite) is
    // installed; without one it returns an honest Unsupported naming
    // what was looked for — never fabricated audio.
    registry.register(std::sync::Arc::new(VoiceSpeakTool::new()));
    registry.register(std::sync::Arc::new(GitStatusTool));
    registry.register(std::sync::Arc::new(GitDiffTool));
    registry.register(std::sync::Arc::new(DiffViewTool));
    registry.register(std::sync::Arc::new(GitLogTool));
    registry.register(std::sync::Arc::new(GitCommitTool));
    // repo.map is the cheap read-only Rust symbol index (masterplan
    // 2.2): on-demand line-heuristic scan, hard-capped output; also
    // part of the minimal coding core (cheap exploration).
    registry.register(std::sync::Arc::new(RepoMapTool));
    registry.register(std::sync::Arc::new(WebFetchTool));
    registry.register(std::sync::Arc::new(WebSearchTool));
    registry.register(std::sync::Arc::new(ImageReadTool));
    // image.generate / vision.analyze are real only with an
    // operator-configured backend (PRIMECORTEX_IMAGE_CMD /
    // PRIMECORTEX_VISION_*); without one they return an honest
    // Unsupported — never fabricated media or analysis.
    registry.register(std::sync::Arc::new(ImageGenerateTool));
    registry.register(std::sync::Arc::new(VisionAnalyzeTool));
    // computer.* are honest hooks: screenshot runs through the
    // operator-configured template (PRIMECORTEX_SCREENSHOT_CMD)
    // or an auto-detected grim/scrot/import; click/type run the
    // real xdotool when DISPLAY+xdotool exist — otherwise honest
    // Unsupported naming what is missing. PrimeCortex fakes no
    // GUI automation.
    registry.register(std::sync::Arc::new(ComputerScreenshotTool::new()));
    registry.register(std::sync::Arc::new(ComputerClickTool::new()));
    registry.register(std::sync::Arc::new(ComputerTypeTool::new()));
    // code.exec resolves a PROBED sandbox backend (operator launcher,
    // unshare namespaces, bwrap, or the rlimit fallback with
    // allow_net=true); without one it returns an honest Unsupported
    // and runs nothing — never a fake sandbox.
    registry.register(std::sync::Arc::new(CodeExecTool));
    // programmatic is the RLM-style persistent python3 REPL: approval-
    // gated, scrubbed env, but NO OS sandbox (stated honestly in its
    // definition; same caveat Prime states for RLM).
    registry.register(std::sync::Arc::new(ProgrammaticTool));
    // browser.fetch is real when PRIMECORTEX_CHROMIUM names a local
    // Chromium binary (CDP rendering); without it the tool returns an
    // honest Unsupported naming the env var — never a fake fetch.
    registry.register(std::sync::Arc::new(BrowserFetchTool));
    // Consolidated browser surface (W3 T12): exactly browser.open,
    // browser.snapshot, browser.cua, browser.screenshot, browser.eval,
    // browser.close, browser.fetch. Navigation/tab/interaction actions
    // live inside browser.cua; internal web_browser_* fns stay for the
    // web route.
    registry.register(std::sync::Arc::new(BrowserCuaTool));
    registry.register(std::sync::Arc::new(BrowserOpenTool));
    registry.register(std::sync::Arc::new(BrowserOpenProfileTool));
    registry.register(std::sync::Arc::new(BrowserSnapshotTool));
    registry.register(std::sync::Arc::new(BrowserScreenshotTool));
    registry.register(std::sync::Arc::new(BrowserEvalTool));
    registry.register(std::sync::Arc::new(BrowserCloseTool));
    registry.register(std::sync::Arc::new(BrowserRunTool));
    registry.register(std::sync::Arc::new(BrowserFindTool));
    registry.register(std::sync::Arc::new(BrowserWaitTool));
    registry.register(std::sync::Arc::new(TodoListTool));
    registry.register(std::sync::Arc::new(LspDiagnosticsTool));
    // Pure-Rust Media Suite (all zero-leak deferred behind tool_search = 0 Turn-1 tokens).
    registry.register(std::sync::Arc::new(
        builtins::media_suite::VideoGenerateTool,
    ));
    registry.register(std::sync::Arc::new(builtins::media_suite::VideoEditTool));
    registry.register(std::sync::Arc::new(builtins::media_suite::VideoExtendTool));
    registry.register(std::sync::Arc::new(builtins::media_suite::VideoUpscaleTool));
    registry.register(std::sync::Arc::new(builtins::media_suite::ImageEditTool));
    registry.register(std::sync::Arc::new(
        builtins::media_suite::MusicGenerateTool,
    ));
    // tool_search activates deferred MCP + built-in extension tools.
    registry.register(std::sync::Arc::new(ToolSearchTool::new(
        std::sync::Arc::new(mcp_bridge::DeferredStore::new()),
    )));
    // Cloudflare-style pure-Rust Code Mode (`codemode.search` + `codemode.execute`).
    register_codemode_tools(&mut registry);
    registry
}

/// Ultra-compact coding & navigation core kept eager in [`HarnessProfile::Smart`].
/// Every other tool (browser, vault, memory, skills, subagents, native plugins,
/// canvas, harness, PTY shells, media, code-mode, todo, web, MCP) is zero-leak
/// deferred behind `tool_search` (0 prompt tokens until activated on demand).
pub const SMART_EAGER_TOOLS: &[&str] = &[
    "fs.read",
    "fs.write",
    "fs.edit",
    "fs.delete",
    "fs.move",
    "fs.ls",
    "fs.grep",
    "shell.run",
    "git.status",
    "git.diff",
    "memory.add",
    "memory.recall",
    "memory.forget",
    "session.search",
    "tool_search",
];

/// Browser-family tools the Smart profile pre-activates for a turn
/// whose user text contains an `http(s)://` URL (W5 T31): the
/// model can call them from the first request instead of spending
/// one step on `tool_search`. `browser.eval`/`browser.open_profile`
/// stay deferred (rare, approval-gated escapes a URL turn does not
/// imply). Measured schema cost is documented in
/// `docs/BROWSER.md` / `docs/TOOL-AUDIT.md`.
pub const SMART_BROWSER_PREFETCH_TOOLS: &[&str] = &[
    "browser.open",
    "browser.run",
    "browser.find",
    "browser.wait",
    "browser.snapshot",
    "browser.cua",
    "browser.screenshot",
    "browser.close",
    "browser.fetch",
];

/// Whether `text` contains an `http://` or `https://` URL
/// (case-insensitive scheme check; no parsing, no network).
#[must_use]
pub fn text_contains_http_url(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("http://") || lower.contains("https://")
}

/// Smart prefetch: when `text` contains a URL, activate
/// [`SMART_BROWSER_PREFETCH_TOOLS`] in `store` so the browser
/// family is advertised from the turn's first request. Returns
/// true when prefetch fired. A turn without a URL activates
/// nothing (browser schemas stay zero-leak deferred).
pub fn smart_prefetch_browser_if_url(text: &str, store: &DeferredStore) -> bool {
    if !text_contains_http_url(text) {
        return false;
    }
    let _ = store.activate_names(SMART_BROWSER_PREFETCH_TOOLS);
    true
}

/// Build a zero-leak smart-deferred registry from `base`: only
/// [`SMART_EAGER_TOOLS`] stay upfront; every other tool is wrapped in
/// [`DeferredBuiltinTool`] sharing one [`DeferredStore`], and `tool_search`
/// is wired to that store.
#[must_use]
pub fn apply_smart_deferral(
    base: &ToolRegistry,
    store: std::sync::Arc<DeferredStore>,
) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    for def in base.all_catalog_definitions() {
        let Some(tool) = base.get(&def.name) else {
            continue;
        };
        if def.name == "tool_search" {
            continue;
        }
        if SMART_EAGER_TOOLS.contains(&def.name.as_str()) {
            out.register_replacing(&def.name, tool);
        } else {
            out.register(std::sync::Arc::new(DeferredBuiltinTool::new(
                tool,
                std::sync::Arc::clone(&store),
            )));
        }
    }
    out.register(std::sync::Arc::new(ToolSearchTool::new(store)));
    out
}

/// Harness profile: which built-in toolset a turn is offered.
///
/// - [`HarnessProfile::Rich`] (default): every built-in, full schemas upfront.
/// - [`HarnessProfile::Smart`]: coding + agent core schemas upfront, heavy media/
///   computer/PTY/CDP/REPL built-ins deferred behind `tool_search`.
/// - [`HarnessProfile::Minimal`]: coding core only ([`MINIMAL_PROFILE_TOOLS`]).
/// - [`HarnessProfile::BashOnly`]: only `shell.run`.
/// - [`HarnessProfile::Plan`]: read-only planning tools only
///   ([`PLAN_PROFILE_TOOLS`]) — zero mutating or approval-gated tools.
///
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HarnessProfile {
    /// All built-ins (historical behaviour).
    #[default]
    Rich,
    /// Full capability with heavy built-ins deferred behind `tool_search`.
    Smart,
    /// Coding-core subset ([`MINIMAL_PROFILE_TOOLS`]).
    Minimal,
    /// Only `shell.run`.
    BashOnly,
    /// Read-only plan mode ([`PLAN_PROFILE_TOOLS`]).
    Plan,
}

/// Tool names the [`HarnessProfile::Minimal`] profile allows. Names
/// are matched against the registry actually passed to
/// [`profiled_registry`]; `memory.recall` is listed so a registry
/// that registers it (memory tools are wired outside the built-ins)
/// keeps it under `minimal` instead of silently losing it.
pub const MINIMAL_PROFILE_TOOLS: &[&str] = &[
    "fs.read",
    "fs.write",
    "fs.edit",
    "fs.ls",
    "shell.run",
    "git.status",
    "git.diff",
    "git.commit",
    "repo.map",
    "web.fetch",
    "memory.recall",
];

/// Tool names the [`HarnessProfile::BashOnly`] profile allows.
pub const BASH_ONLY_PROFILE_TOOLS: &[&str] = &["shell.run"];

/// Tool names the [`HarnessProfile::Plan`] profile allows:
/// read-only inspection, search and recall tools only. Every
/// name here is picked by `mutates == false` (and
/// `requires_approval == false`) in `builtin_registry()` —
/// `shell.run`, `code.exec`, all `fs.write`/`fs.edit`/`fs.mkdir`,
/// mutating `browser.*` tools and `memory.add` are excluded by
/// construction. `memory.recall`/`session.search` are listed so
/// registries that wire them outside the built-ins keep them
/// (same pattern as [`MINIMAL_PROFILE_TOOLS`]). The fence test
/// (`plan_profile_has_zero_mutating_or_gated_tools`) pins the
/// invariant against the real registry.
pub const PLAN_PROFILE_TOOLS: &[&str] = &[
    "fs.read",
    "fs.ls",
    "fs.grep",
    "repo.map",
    "web.fetch",
    "web.search",
    "git.status",
    "git.diff",
    "git.log",
    "lsp.diagnostics",
    "diff.view",
    "todo.list",
    "codemode.search",
    "image.read",
    "vision.analyze",
    "memory.recall",
    "session.search",
];

impl HarnessProfile {
    /// Stable CLI/env name (`rich` | `smart` | `minimal` | `bash-only` | `plan`).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Rich => "rich",
            Self::Smart => "smart",
            Self::Minimal => "minimal",
            Self::BashOnly => "bash-only",
            Self::Plan => "plan",
        }
    }

    /// All stable names, for `--profile` error messages.
    pub const NAMES: [&'static str; 5] = ["rich", "smart", "minimal", "bash-only", "plan"];

    /// Parse a CLI/env profile name (case-insensitive; `bash_only`
    /// accepted as an alias of the canonical `bash-only`). `None`
    /// for anything else — callers turn that into an unsupported
    /// message, never a panic.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rich" => Some(Self::Rich),
            "smart" => Some(Self::Smart),
            "minimal" => Some(Self::Minimal),
            "bash-only" | "bash_only" => Some(Self::BashOnly),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }

    /// Whether this profile offers tool `name`. `Rich`/`Smart` allow every
    /// name (Smart defers heavy built-ins behind `tool_search`).
    #[must_use]
    pub fn allows(&self, name: &str) -> bool {
        match self {
            Self::Rich | Self::Smart => true,
            Self::Minimal => MINIMAL_PROFILE_TOOLS.contains(&name),
            Self::BashOnly => BASH_ONLY_PROFILE_TOOLS.contains(&name),
            Self::Plan => PLAN_PROFILE_TOOLS.contains(&name),
        }
    }
}

/// Pure registry filter: build a new registry holding only the
/// tools `profile` allows, cloned (`Arc`) from `builtins` under
/// their advertised names (`register_replacing` keeps names stable
/// for wrapper tools whose own definition name differs).
///
/// Deterministic and side-effect free: the input registry is
/// untouched, and filtering twice is idempotent. `Rich` returns an
/// equivalent copy (same names, same tool handles).
#[must_use]
pub fn profiled_registry(builtins: &ToolRegistry, profile: HarnessProfile) -> ToolRegistry {
    let mut out = ToolRegistry::new();
    for def in builtins.all_catalog_definitions() {
        if profile.allows(&def.name)
            && let Some(tool) = builtins.get(&def.name)
        {
            out.register_replacing(&def.name, tool);
        }
    }
    if profile == HarnessProfile::Smart {
        if out.has_deferred_proxies() {
            return out;
        }
        let store = out
            .get("tool_search")
            .and_then(|t| t.deferred_store())
            .unwrap_or_else(|| std::sync::Arc::new(DeferredStore::new()));
        return apply_smart_deferral(&out, store);
    }
    out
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

    /// Static capability facts (egress / interactive / idempotent
    /// read) used by the guardrails instead of tool-name prefixes.
    /// The default derives from [`Tool::definition`]
    /// ([`ToolCapabilities::derive_from_definition`]); override where
    /// the tool's own behaviour is known more precisely than its name
    /// (e.g. a plugin tool whose prefix the name table cannot know).
    fn capabilities(&self) -> ToolCapabilities {
        ToolCapabilities::derive_from_definition(&self.definition())
    }

    /// Run the tool with validated JSON arguments.
    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput>;

    /// True when this tool is a [`DeferredBuiltinTool`] proxy (keeps
    /// [`profiled_registry`] idempotent across repeated calls).
    fn is_deferred_proxy(&self) -> bool {
        false
    }

    /// True when this deferred proxy has NOT been activated yet and should be
    /// omitted from `ToolRegistry::definitions()` (true zero-leak: 0 tokens
    /// sent to the provider until `tool_search` activates it).
    fn is_hidden_deferred(&self) -> bool {
        false
    }

    /// Optional shared [`DeferredStore`] exposed by [`ToolSearchTool`].
    fn deferred_store(&self) -> Option<std::sync::Arc<DeferredStore>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_types::{ToolDefinition, ToolOutput};
    use std::sync::Arc;

    fn names(reg: &ToolRegistry) -> Vec<String> {
        reg.definitions().iter().map(|d| d.name.clone()).collect()
    }

    #[test]
    fn rich_profile_keeps_every_builtin() {
        let builtins = builtin_registry();
        let rich = profiled_registry(&builtins, HarnessProfile::Rich);
        assert_eq!(names(&rich), names(&builtins));
        // Spot-check the long tail rich must not lose.
        for expected in ["code.exec", "browser.fetch", "programmatic", "voice.speak"] {
            assert!(rich.contains(expected), "rich must keep {expected}");
        }
        // Idempotent: filtering a filtered registry changes nothing.
        let again = profiled_registry(&rich, HarnessProfile::Rich);
        assert_eq!(names(&again), names(&builtins));
    }

    #[test]
    fn builtin_registry_names_are_unique() {
        // Opus 1.7 audit guard (docs/TOOL-AUDIT.md): the registry is a
        // HashMap keyed by name, so a duplicate registration would
        // silently shadow the earlier tool instead of failing. Pin the
        // audited surface: 54 unique built-in names at audit time.
        // Adding or removing a built-in must update this count together
        // with docs/TOOL-AUDIT.md — and a removal additionally needs
        // eval evidence (masterplan STOP rule 1), never this test alone.
        let defs = builtin_registry().definitions();
        let unique: std::collections::HashSet<&str> =
            defs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            unique.len(),
            defs.len(),
            "builtin_registry must not register a tool name twice: {defs:?}"
        );
        assert_eq!(
            defs.len(),
            54,
            "audited built-in count changed; update docs/TOOL-AUDIT.md with the change"
        );
        // Audit snapshot for docs/TOOL-AUDIT.md (run with --nocapture):
        // per-tool flags and definition sizes feeding the prefix cost.
        for def in &defs {
            println!(
                "AUDIT {} mutates={} requires_approval={} desc_chars={} params_chars={}",
                def.name,
                def.mutates,
                def.requires_approval,
                def.description.chars().count(),
                def.parameters.to_string().chars().count(),
            );
        }
    }

    #[test]
    fn browser_surface_is_the_consolidated_eleven() {
        let reg = builtin_registry();
        let mut browser_names: Vec<String> = reg
            .definitions()
            .iter()
            .map(|d| d.name.clone())
            .filter(|n| n.starts_with("browser."))
            .collect();
        browser_names.sort();
        assert_eq!(
            browser_names,
            [
                "browser.close",
                "browser.cua",
                "browser.eval",
                "browser.fetch",
                "browser.find",
                "browser.open",
                "browser.open_profile",
                "browser.run",
                "browser.screenshot",
                "browser.snapshot",
                "browser.wait",
            ]
        );
        // Dropped names are unknown tools now (folded into browser.cua /
        // internal web_browser_* fns).
        for dropped in [
            "browser.click",
            "browser.type",
            "browser.goto",
            "browser.act",
            "browser.tabs",
            "browser.new_tab",
            "browser.switch_tab",
            "browser.close_tab",
        ] {
            assert!(!reg.contains(dropped), "{dropped} must stay unregistered");
            assert!(
                reg.get(dropped).is_none(),
                "{dropped} must refuse as unknown"
            );
        }
        let def = |name: &str| {
            reg.definitions()
                .into_iter()
                .find(|d| d.name == name)
                .expect("browser tool registered")
        };
        let open = def("browser.open");
        assert!(!open.requires_approval && open.mutates, "open: {open:?}");
        let open_profile = def("browser.open_profile");
        assert!(
            open_profile.requires_approval && open_profile.mutates,
            "open_profile: {open_profile:?}"
        );
        let shot = def("browser.screenshot");
        // TOOLS-12: screenshot writes a workspace file, so it mutates.
        assert!(
            !shot.requires_approval && shot.mutates,
            "screenshot: {shot:?}"
        );
        let snapshot = def("browser.snapshot");
        assert!(
            !snapshot.requires_approval && snapshot.mutates,
            "snapshot: {snapshot:?}"
        );
        let close = def("browser.close");
        assert!(
            !close.requires_approval && close.mutates,
            "close: {close:?}"
        );
        let eval = def("browser.eval");
        assert!(eval.requires_approval && eval.mutates, "eval: {eval:?}");
        let cua = def("browser.cua");
        assert!(cua.requires_approval && cua.mutates, "cua: {cua:?}");
        let run = def("browser.run");
        assert!(
            run.requires_approval && run.mutates,
            "run mirrors cua approval: {run:?}"
        );
        let wait = def("browser.wait");
        assert!(
            !wait.requires_approval && !wait.mutates,
            "wait is pure polling: {wait:?}"
        );
        let find = def("browser.find");
        assert!(
            !find.requires_approval && !find.mutates,
            "find is GET-only search: {find:?}"
        );
    }

    #[test]
    fn minimal_profile_keeps_exact_coding_core() {
        let builtins = builtin_registry();
        let minimal = profiled_registry(&builtins, HarnessProfile::Minimal);
        assert_eq!(
            names(&minimal),
            [
                "fs.edit",
                "fs.ls",
                "fs.read",
                "fs.write",
                "git.commit",
                "git.diff",
                "git.status",
                "repo.map",
                "shell.run",
                "web.fetch",
            ],
            "minimal = coding core without memory.recall (no such built-in exists)"
        );
        assert!(!minimal.contains("code.exec"));
        assert!(!minimal.contains("fs.grep"));
    }

    #[test]
    fn bash_only_profile_keeps_only_shell_run() {
        let builtins = builtin_registry();
        let bash = profiled_registry(&builtins, HarnessProfile::BashOnly);
        assert_eq!(names(&bash), ["shell.run"]);
    }

    #[test]
    fn plan_profile_has_zero_mutating_or_gated_tools() {
        // T17A-2 fence: plan mode offers read-only tools only.
        // Every tool in the plan registry must have
        // mutates == false AND requires_approval == false in its
        // real builtin definition; the named mutators/gated
        // tools must be absent entirely.
        let builtins = builtin_registry();
        let plan = profiled_registry(&builtins, HarnessProfile::Plan);
        let defs = plan.definitions();
        assert!(!defs.is_empty(), "plan profile must keep read-only tools");
        for def in &defs {
            assert!(
                !def.mutates && !def.requires_approval,
                "plan profile must contain zero mutating/gated tools, found {:?} \
                 (mutates={}, requires_approval={})",
                def.name,
                def.mutates,
                def.requires_approval
            );
            assert!(
                PLAN_PROFILE_TOOLS.contains(&def.name.as_str()),
                "plan registry leaked non-allowlisted tool {}",
                def.name
            );
        }
        for absent in [
            "shell.run",
            "code.exec",
            "fs.write",
            "fs.edit",
            "fs.delete",
            "fs.move",
            "fs.mkdir",
            "memory.add",
            "codemode.execute",
        ] {
            assert!(!plan.contains(absent), "plan must exclude {absent}");
        }
        assert!(HarnessProfile::Plan.allows("fs.read"));
        assert!(HarnessProfile::Plan.allows("memory.recall"));
        assert!(!HarnessProfile::Plan.allows("shell.run"));
        assert!(!HarnessProfile::Plan.allows("fs.write"));
    }

    /// Minimal named tool for synthetic-registry tests.
    struct NamedTool(&'static str);
    #[async_trait]
    impl Tool for NamedTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.0.to_owned(),
                description: "synthetic".to_owned(),
                parameters: serde_json::json!({}),
                requires_approval: false,
                mutates: false,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<ToolOutput> {
            Ok(ToolOutput::ok(serde_json::json!(self.0)))
        }
    }

    #[test]
    fn minimal_profile_keeps_memory_recall_when_present() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(NamedTool("memory.recall")));
        reg.register(Arc::new(NamedTool("fs.read")));
        reg.register(Arc::new(NamedTool("code.exec")));
        let minimal = profiled_registry(&reg, HarnessProfile::Minimal);
        assert_eq!(names(&minimal), ["fs.read", "memory.recall"]);
        let bash = profiled_registry(&reg, HarnessProfile::BashOnly);
        assert!(bash.definitions().is_empty(), "bash-only drops both");
        // The input registry is untouched (pure function).
        assert_eq!(names(&reg), ["code.exec", "fs.read", "memory.recall"]);
    }

    #[test]
    fn profile_parse_round_trips_and_rejects_unknown() {
        for profile in [
            HarnessProfile::Rich,
            HarnessProfile::Smart,
            HarnessProfile::Minimal,
            HarnessProfile::BashOnly,
            HarnessProfile::Plan,
        ] {
            assert_eq!(HarnessProfile::parse(profile.as_str()), Some(profile));
        }
        assert_eq!(
            HarnessProfile::parse(" MINIMAL "),
            Some(HarnessProfile::Minimal)
        );
        assert_eq!(HarnessProfile::parse("smart"), Some(HarnessProfile::Smart));
        assert_eq!(
            HarnessProfile::parse("bash_only"),
            Some(HarnessProfile::BashOnly)
        );
        assert_eq!(HarnessProfile::parse("bogus"), None);
        assert_eq!(HarnessProfile::parse(""), None);
        assert!(HarnessProfile::Rich.allows("anything.at-all"));
        assert!(HarnessProfile::Smart.allows("anything.at-all"));
        assert!(!HarnessProfile::Minimal.allows("code.exec"));
        assert!(HarnessProfile::Minimal.allows("memory.recall"));
    }

    #[test]
    fn smart_prefetch_activates_browser_family_only_for_url_turns() {
        use crate::mcp_bridge::DeferredEntry;
        let store = DeferredStore::new();
        for name in SMART_BROWSER_PREFETCH_TOOLS {
            store.register(DeferredEntry {
                exposed_name: (*name).to_owned(),
                upstream_name: (*name).to_owned(),
                server_name: "builtin".to_owned(),
                description: "fake".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
            });
        }
        store.register(DeferredEntry {
            exposed_name: "browser.eval".to_owned(),
            upstream_name: "browser.eval".to_owned(),
            server_name: "builtin".to_owned(),
            description: "fake".to_owned(),
            parameters: serde_json::json!({"type": "object"}),
        });
        assert!(!super::text_contains_http_url("open the browser please"));
        assert!(super::text_contains_http_url("see HTTPS://example.com/x"));
        // No URL: nothing activates.
        assert!(!smart_prefetch_browser_if_url(
            "open the browser please",
            &store
        ));
        assert!(!store.is_activated("browser.open"));
        // URL turn: the family activates, eval stays deferred.
        assert!(smart_prefetch_browser_if_url(
            "summarise https://example.com/a",
            &store
        ));
        for name in SMART_BROWSER_PREFETCH_TOOLS {
            assert!(store.is_activated(name), "{name} prefetched");
        }
        assert!(!store.is_activated("browser.eval"), "eval stays deferred");
    }

    #[test]
    fn find_schema_cost_is_bounded_and_documented() {
        // Serialized `browser.find` definition size (chars); the
        // Smart-prefetch token cost of adding it is documented in
        // docs/BROWSER.md from this measurement (~4 chars/token).
        let def = BrowserFindTool.definition();
        let serialized = serde_json::to_string(&def).expect("definition serializes");
        assert!(SMART_BROWSER_PREFETCH_TOOLS.contains(&"browser.find"));
        // Measured 1683 chars at introduction; bound leaves headroom.
        assert!(
            serialized.len() < 2_000,
            "find schema too large: {}",
            serialized.len()
        );
    }

    #[tokio::test]
    async fn smart_deferral_shrinks_definitions_and_activates_on_search() {
        let base = builtin_registry();
        let store = std::sync::Arc::new(DeferredStore::new());
        let smart = apply_smart_deferral(&base, store.clone());
        let full_chars: usize = base
            .definitions()
            .iter()
            .map(|d| d.description.len() + d.parameters.to_string().len())
            .sum();
        let smart_chars: usize = smart
            .definitions()
            .iter()
            .map(|d| d.description.len() + d.parameters.to_string().len())
            .sum();
        assert!(
            smart_chars < full_chars / 2 + 2500,
            "smart ({smart_chars}) should meaningfully shrink prefix vs rich ({full_chars})"
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "smart-test".into(),
        };
        // Calling browser.fetch before activation refuses cleanly.
        let blocked = smart
            .dispatch(
                &ctx,
                &primecortex_types::ToolCall {
                    id: "1".into(),
                    name: "browser.fetch".into(),
                    arguments: serde_json::json!({"url": "https://example.com"}),
                },
            )
            .await
            .expect("returns error output");
        assert!(blocked.is_error);

        // Activating via tool_search restores full schema.
        let search = smart
            .dispatch(
                &ctx,
                &primecortex_types::ToolCall {
                    id: "2".into(),
                    name: "tool_search".into(),
                    arguments: serde_json::json!({"query": "browser", "limit": 20}),
                },
            )
            .await
            .expect("search");
        assert!(!search.is_error);
        assert!(store.is_activated("browser.fetch"));
    }

    #[tokio::test]
    async fn profiled_registry_smart_is_idempotent_and_activates_tools() {
        let base = builtin_registry();
        let once = profiled_registry(&base, HarnessProfile::Smart);
        let twice = profiled_registry(&once, HarnessProfile::Smart);
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "smart-idempotent".into(),
        };
        let search = twice
            .dispatch(
                &ctx,
                &primecortex_types::ToolCall {
                    id: "1".into(),
                    name: "tool_search".into(),
                    arguments: serde_json::json!({"query": "browser", "limit": 20}),
                },
            )
            .await
            .expect("search");
        assert!(!search.is_error, "{search:?}");
        let browser_def = twice
            .definitions()
            .into_iter()
            .find(|d| d.name == "browser.fetch")
            .expect("browser.fetch exists");
        assert!(
            !browser_def.description.contains("Deferred built-in tool"),
            "activated definition must expand full schema: {browser_def:?}"
        );
    }
}

/// Panic-proof cover for the audited truncating/snippeting scanners:
/// multi-byte input at every budget/offset must never split a char.
#[cfg(test)]
mod utf8_smoke_tests {
    use crate::builtins::browser_session::shape::frame_path_of;
    use crate::builtins::shape_tool_output;
    use crate::builtins::shell_verify::filtered_cargo_test_command;
    use crate::builtins::web_html::{html_to_markdown, html_to_text};
    use crate::mcp_bridge::config::expand_dollar_refs;

    #[test]
    fn audited_scanners_survive_multibyte_text() {
        let page = "<html><head><title>Ä♣😀 Test</title></head><body>\
            <h1>Übel ♣</h1><p>Text mit ä♣😀中 → … &amp; &#65;</p>\
            <script>var x = \"♣\";</script></body></html>";
        let _ = html_to_text(page);
        let _ = html_to_markdown(page);
        let _ = frame_path_of("https://ä♣.example/♣/中?x=1");
        for budget in 0..=40 {
            let input = format!("{} ä♣😀中", "w".repeat(budget));
            let (shaped, _) = shape_tool_output(&input);
            assert!(std::str::from_utf8(shaped.as_bytes()).is_ok());
        }
        let big = "ä♣😀中 error: boom\n".repeat(600);
        let (shaped, cut) = shape_tool_output(&big);
        // The cap is 4000+4000 chars; 600 repeats are 600*17 chars.
        // `cut` is true only when the input exceeds the cap.
        assert!(cut, "chars={}", big.chars().count());
        assert!(
            shaped.chars().count() <= crate::builtins::SHAPED_OUTPUT_MAX_CHARS,
            "{}",
            shaped.chars().count()
        );
        let _ = filtered_cargo_test_command("cargo test -pä", false);
        let _ = filtered_cargo_test_command("cargo test -p ä♣", false);
        let _ = expand_dollar_refs("ä♣ ${PCX_NOPE:-dä} $PCX_NOPE2 →…");
    }
}
