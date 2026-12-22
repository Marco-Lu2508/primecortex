//! `computer.screenshot` / `computer.click` / `computer.type` —
//! honest computer-use hooks. Nothing here fakes GUI automation:
//!
//! - `computer.screenshot` resolution order: first the
//!   operator-configured `PRIMECORTEX_SCREENSHOT_CMD` template
//!   (shell-free argv, `{output}` placeholder or appended), then
//!   auto-detection of locally installed tools — `grim` under
//!   Wayland (`WAYLAND_DISPLAY` set), else `scrot` under X11
//!   (`DISPLAY` set), else ImageMagick `import` under X11. The tool
//!   writes a PNG into the workspace cwd; the output is verified by
//!   magic bytes. Without any of these it honestly returns
//!   `Unsupported` naming exactly what is missing.
//! - `computer.click` / `computer.type` run the real `xdotool`
//!   binary when `DISPLAY` is set and `xdotool` is in `PATH`
//!   (click: `xdotool mousemove X Y click BUTTON`, default button
//!   1; type: `xdotool type --clearmodifiers -- TEXT`, length-capped
//!   like before). Without that backend they honestly return
//!   `Unsupported` naming `xdotool`/`DISPLAY`. Honest boundary:
//!   when they run, they drive the operator's real desktop session
//!   — clicks/typing land in whatever window has focus, including
//!   destructive UI buttons. They are approval-gated for exactly
//!   that reason; `mutates` stays `false` only in the registry
//!   sense (no workspace files are changed), never as a claim that
//!   the desktop is untouched.

use super::image::detect_image;
use super::path::{
    optional_string, optional_usize, relative_display, required_string, resolve_confined,
    truncate_middle,
};
use super::scrubbed_env;
use super::voice::find_on_path_in;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// Env var naming the local screenshot command template.
pub(crate) const SCREENSHOT_CMD_ENV: &str = "PRIMECORTEX_SCREENSHOT_CMD";
/// Default screenshot / xdotool timeout (seconds).
const DEFAULT_TIMEOUT_SECS: u64 = 30;
/// Hard cap on the screenshot timeout (seconds).
const MAX_TIMEOUT_SECS: u64 = 120;
/// Output cap per stream (characters), same order as `shell.run`.
const MAX_OUTPUT_CHARS: usize = 30_000;
/// Hard cap on the produced screenshot (bytes, 32 MiB).
const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// Largest picture sent to the model (providers accept 5 MB of base64).
const MAX_VISION_BYTES: usize = 3_700_000;
/// Cap on typed text (characters).
const MAX_TYPE_CHARS: usize = 10_000;
/// Default xdotool mouse button (1 = left).
const DEFAULT_CLICK_BUTTON: usize = 1;

/// Nonempty env value (trimmed-empty counts as unset).
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Whether an optional display-ish value counts as set
/// (whitespace-only counts as unset).
fn display_set(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.trim().is_empty())
}

// ---------------------------------------------------------------------------
// Screenshot backend resolution
// ---------------------------------------------------------------------------

/// A resolved screenshot backend (found on this machine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotBackend {
    /// Operator template from `PRIMECORTEX_SCREENSHOT_CMD`.
    Template(String),
    /// `grim <out>` under Wayland (`WAYLAND_DISPLAY` set).
    Grim {
        /// Binary path/name that was found.
        bin: String,
    },
    /// `scrot <out>` under X11 (`DISPLAY` set).
    Scrot {
        /// Binary path/name that was found.
        bin: String,
    },
    /// `import -window root <out>` (ImageMagick) under X11.
    Import {
        /// Binary path/name that was found.
        bin: String,
    },
    /// Native Windows screenshot via PowerShell/.NET `System.Drawing`.
    WinPowerShell,
}

impl ScreenshotBackend {
    /// Stable backend label.
    #[must_use]
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Template(_) => "template",
            Self::Grim { .. } => "grim",
            Self::Scrot { .. } => "scrot",
            Self::Import { .. } => "import",
            Self::WinPowerShell => "win-powershell",
        }
    }

    /// The binary that will be spawned (first template token or the
    /// detected tool path).
    #[must_use]
    pub fn bin(&self) -> String {
        match self {
            Self::Template(template) => template
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_owned(),
            Self::Grim { bin } | Self::Scrot { bin } | Self::Import { bin } => bin.clone(),
            Self::WinPowerShell => "powershell.exe".to_owned(),
        }
    }

    /// Argv for one capture run (pure; unit-tested).
    #[must_use]
    pub fn argv(&self, output: &str) -> Vec<String> {
        match self {
            Self::Template(template) => build_screenshot_command(template, output),
            Self::Grim { bin } => vec![bin.clone(), output.to_owned()],
            Self::Scrot { bin } => vec![bin.clone(), output.to_owned()],
            Self::Import { bin } => vec![
                bin.clone(),
                "-window".to_owned(),
                "root".to_owned(),
                output.to_owned(),
            ],
            Self::WinPowerShell => super::computer_win::win_screenshot_argv(output),
        }
    }
}

/// Injectable auto-detection core (tests pass explicit display env
/// values + PATH instead of mutating the process-global ones,
/// mirroring `voice::detect_tts_backend_with`):
/// `WAYLAND_DISPLAY` set + `grim` in PATH → grim; else `DISPLAY`
/// set + `scrot` in PATH → scrot; else `DISPLAY` set + `import`
/// (ImageMagick) in PATH → import. `None` = no auto backend.
#[must_use]
#[cfg(any(not(windows), test))]
pub(crate) fn detect_screenshot_backend_with(
    wayland_display: Option<&str>,
    display: Option<&str>,
    path_var: Option<&str>,
) -> Option<ScreenshotBackend> {
    if display_set(wayland_display)
        && let Some(bin) = path_var.and_then(|p| find_on_path_in("grim", p.as_ref()))
    {
        return Some(ScreenshotBackend::Grim { bin });
    }
    if display_set(display)
        && let Some(bin) = path_var.and_then(|p| find_on_path_in("scrot", p.as_ref()))
    {
        return Some(ScreenshotBackend::Scrot { bin });
    }
    if display_set(display)
        && let Some(bin) = path_var.and_then(|p| find_on_path_in("import", p.as_ref()))
    {
        return Some(ScreenshotBackend::Import { bin });
    }
    None
}

/// Auto-detect a screenshot backend from the process environment.
#[must_use]
pub(crate) fn detect_screenshot_backend() -> Option<ScreenshotBackend> {
    #[cfg(windows)]
    {
        return Some(ScreenshotBackend::WinPowerShell);
    }
    #[cfg(not(windows))]
    {
        let wayland = env_nonempty("WAYLAND_DISPLAY");
        let display = env_nonempty("DISPLAY");
        let path_var = std::env::var("PATH").ok();
        detect_screenshot_backend_with(wayland.as_deref(), display.as_deref(), path_var.as_deref())
    }
}

/// Honest `Unsupported` when no screenshot backend exists at all:
/// names the env var, the auto-detected tools and the display
/// variables that were looked for.
fn no_screenshot_backend() -> PrimeCortexError {
    PrimeCortexError::Unsupported(format!(
        "computer.screenshot has no backend on this machine: {SCREENSHOT_CMD_ENV} is unset \
         and auto-detection found nothing (grim needs WAYLAND_DISPLAY set + grim in PATH; \
         scrot/import need DISPLAY set + scrot/import in PATH) — set {SCREENSHOT_CMD_ENV} \
         to a locally installed screenshot tool command template (e.g. \
         \"my-shot --out {{output}}\") or install grim/scrot/ImageMagick. Without a backend \
         computer.screenshot stays disabled; PrimeCortex fakes no GUI automation."
    ))
}

/// Resolve the screenshot backend: operator template first
/// (validated to name an existing binary, as before), then
/// auto-detection. Honest `Unsupported` naming what is missing
/// when neither exists.
pub(crate) fn resolve_screenshot_backend() -> Result<ScreenshotBackend> {
    if let Some(template) = env_nonempty(SCREENSHOT_CMD_ENV) {
        let first = template
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned();
        if first.is_empty() || !Path::new(&first).is_file() {
            return Err(PrimeCortexError::Unsupported(format!(
                "computer.screenshot: {SCREENSHOT_CMD_ENV} binary {first:?} does not exist; point \
                 it at an installed screenshot CLI or computer.screenshot stays disabled"
            )));
        }
        return Ok(ScreenshotBackend::Template(template));
    }
    detect_screenshot_backend().ok_or_else(no_screenshot_backend)
}

/// Build the screenshot argv from a template (pure; unit-tested):
/// whitespace-split template, `{output}` substituted (appended when
/// no placeholder exists).
pub(crate) fn build_screenshot_command(template: &str, output: &str) -> Vec<String> {
    let mut argv: Vec<String> = template
        .split_whitespace()
        .map(|tok| tok.replace("{output}", output))
        .collect();
    if !template.contains("{output}") {
        argv.push(output.to_owned());
    }
    argv
}

// ---------------------------------------------------------------------------
// xdotool backend (computer.click / computer.type)
// ---------------------------------------------------------------------------

/// Injectable xdotool detection core: `DISPLAY` set + `xdotool`
/// executable in `path_var` → its full path. Pure scanning — no
/// process is spawned.
#[must_use]
pub(crate) fn detect_xdotool_with(display: Option<&str>, path_var: Option<&str>) -> Option<String> {
    if !display_set(display) {
        return None;
    }
    path_var.and_then(|p| find_on_path_in("xdotool", p.as_ref()))
}

/// Detect `xdotool` from the process environment.
#[must_use]
pub(crate) fn detect_xdotool() -> Option<String> {
    let display = env_nonempty("DISPLAY");
    let path_var = std::env::var("PATH").ok();
    detect_xdotool_with(display.as_deref(), path_var.as_deref())
}

/// Honest `Unsupported` when no xdotool backend exists: names
/// `xdotool` and `DISPLAY` explicitly. The "fakes none" / "will
/// not pretend" wording is pinned by tests.
fn no_xdotool_backend(tool: &str) -> PrimeCortexError {
    PrimeCortexError::Unsupported(format!(
        "{tool} has no GUI-automation backend on this machine: it needs DISPLAY set \
         and xdotool in PATH (looked for both: DISPLAY={} xdotool={}) — install xdotool \
         and run inside an X11 session, or use computer.screenshot for capture. \
         PrimeCortex ships no mouse/keyboard automation of its own and fakes none; \
         {tool} will not pretend to click/type.",
        if display_set(env_nonempty("DISPLAY").as_deref()) {
            "set"
        } else {
            "unset"
        },
        if detect_xdotool_with(
            env_nonempty("DISPLAY").as_deref(),
            std::env::var("PATH").ok().as_deref(),
        )
        .is_some()
        {
            "found"
        } else {
            "not found"
        },
    ))
}

/// Argv for one click (pure; unit-tested):
/// `<bin> mousemove <x> <y> click <button>`.
pub(crate) fn click_argv(bin: &str, x: i64, y: i64, button: usize) -> Vec<String> {
    vec![
        bin.to_owned(),
        "mousemove".to_owned(),
        x.to_string(),
        y.to_string(),
        "click".to_owned(),
        button.to_string(),
    ]
}

/// Argv for typing text (pure; unit-tested):
/// `<bin> type --clearmodifiers -- <text>` — text as a single argv
/// element after `--`, so leading dashes are treated as text.
pub(crate) fn type_argv(bin: &str, text: &str) -> Vec<String> {
    vec![
        bin.to_owned(),
        "type".to_owned(),
        "--clearmodifiers".to_owned(),
        "--".to_owned(),
        text.to_owned(),
    ]
}

/// Required integer argument accepting a JSON number or a numeric
/// string (same leniency the click hook always had).
fn required_i64(arguments: &serde_json::Value, name: &str) -> Result<i64> {
    if let Some(v) = arguments.get(name).and_then(serde_json::Value::as_i64) {
        return Ok(v);
    }
    required_string(arguments, name)?
        .trim()
        .parse::<i64>()
        .map_err(|_| PrimeCortexError::InvalidInput(format!("requires integer argument `{name}`")))
}

// ---------------------------------------------------------------------------
// Shared local-command runner (scrubbed env, process group, timeout)
// ---------------------------------------------------------------------------

/// Outcome of one local backend invocation.
#[derive(Debug)]
struct CommandRun {
    success: bool,
    timed_out: bool,
    stdout: String,
    stderr: String,
    truncated: bool,
}

/// Run `argv[0]` with scrubbed env (DISPLAY/PATH pass through —
/// secret-bearing keys are filtered by `scrubbed_env`), own process
/// group on unix, killed on timeout. Never uses a shell.
async fn run_local_command(
    tool: &str,
    argv: &[String],
    cwd: &str,
    timeout_secs: u64,
) -> Result<CommandRun> {
    let Some((bin, args)) = argv.split_first() else {
        return Err(PrimeCortexError::Unsupported(format!(
            "{tool}: backend command is empty"
        )));
    };
    let mut command = tokio::process::Command::new(bin);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .kill_on_drop(true);
    for (key, value) in scrubbed_env() {
        command.env(key, value);
    }
    // Capped concurrent drain: timeout kills the whole tree;
    // dropping the future (cancel) does the same via proc guard.
    let capped = match super::proc::run_capped(
        command,
        super::proc::CapConfig::new(Duration::from_secs(timeout_secs)),
    )
    .await
    {
        Ok(capped) => capped,
        Err(super::proc::ProcError::Spawn(e)) => {
            return Err(PrimeCortexError::Tool(format!(
                "{tool}: cannot run {bin:?}: {e}"
            )));
        }
        Err(super::proc::ProcError::Wait(e)) => {
            return Err(PrimeCortexError::Tool(format!(
                "{tool}: backend failed: {e}"
            )));
        }
    };
    let stdout_text = String::from_utf8_lossy(&capped.stdout).into_owned();
    let stderr_text = String::from_utf8_lossy(&capped.stderr).into_owned();
    let (stdout, stdout_cut) = truncate_middle(&stdout_text, MAX_OUTPUT_CHARS);
    let (stderr, stderr_cut) = truncate_middle(&stderr_text, MAX_OUTPUT_CHARS);
    if capped.timed_out {
        return Ok(CommandRun {
            success: false,
            timed_out: true,
            stdout,
            stderr: if stderr.is_empty() {
                format!("backend timed out after {timeout_secs}s and was killed")
            } else {
                stderr
            },
            truncated: stdout_cut || stderr_cut || capped.truncated(),
        });
    }
    Ok(CommandRun {
        success: capped.status.success(),
        timed_out: false,
        stdout,
        stderr,
        truncated: stdout_cut || stderr_cut || capped.truncated(),
    })
}

// ---------------------------------------------------------------------------
// computer.screenshot
// ---------------------------------------------------------------------------

/// `computer.screenshot` — capture a PNG through the operator
/// template (`PRIMECORTEX_SCREENSHOT_CMD`, first priority) or an
/// auto-detected local tool (grim/scrot/import; approval-gated: it
/// spawns a local binary and captures the screen).
///
/// The unit value is the production tool (env/PATH detection).
/// `with_backend` pins an explicit backend for tests so they never
/// depend on a real display/tool (mirrors `VoiceSpeakTool`).
pub struct ComputerScreenshotTool {
    forced_backend: Option<ScreenshotBackend>,
    /// Test seam: force the honest `Unsupported` path.
    force_none: bool,
}

impl Default for ComputerScreenshotTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ComputerScreenshotTool {
    /// Production tool: resolve the backend from env/PATH per run.
    #[must_use]
    pub fn new() -> Self {
        Self {
            forced_backend: None,
            force_none: false,
        }
    }

    /// Test seam: always use `backend` (e.g. a stub binary in a temp
    /// dir) instead of environment detection.
    #[must_use]
    pub fn with_backend(backend: ScreenshotBackend) -> Self {
        Self {
            forced_backend: Some(backend),
            force_none: false,
        }
    }

    /// Force "no backend" for tests (honest-`Unsupported` path
    /// without touching env/PATH).
    #[must_use]
    pub fn without_backend() -> Self {
        Self {
            forced_backend: None,
            force_none: true,
        }
    }

    /// Backend for this run: forced none → honest `Unsupported`;
    /// forced backend → it; otherwise template → auto-detection.
    fn backend(&self) -> Result<ScreenshotBackend> {
        if self.force_none {
            return Err(no_screenshot_backend());
        }
        match &self.forced_backend {
            Some(b) => Ok(b.clone()),
            None => resolve_screenshot_backend(),
        }
    }
}

#[async_trait]
impl Tool for ComputerScreenshotTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "computer.screenshot".to_owned(),
            description: "Capture a PNG screenshot through a locally installed tool: first \
                 the operator-configured PRIMECORTEX_SCREENSHOT_CMD (shell-free argv \
                 template with an {output} placeholder, or the output path appended), \
                 otherwise auto-detected — grim under Wayland (WAYLAND_DISPLAY set), \
                 scrot under X11 (DISPLAY set), or ImageMagick import under X11. \
                 Requires approval. Without any backend this honestly returns \
                 Unsupported naming what is missing (env var, display, tool) and \
                 captures nothing — PrimeCortex fakes no GUI automation. Output is \
                 verified by magic bytes and capped at 32 MiB. You see the picture."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "output_path": {"type": "string", "description": "PNG output path inside the workspace (default: screenshot.png)."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 30, max 120)."}
                },
                "required": [],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let output_arg = optional_string(&arguments, "output_path")?
            .unwrap_or_else(|| "screenshot.png".to_owned());
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, MAX_TIMEOUT_SECS as usize) as u64;

        // Fail closed before touching the filesystem or any process.
        let backend = self.backend()?;

        let out_path = resolve_confined(&ctx.cwd, &output_arg)?;
        if let Some(parent) = out_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                PrimeCortexError::Tool(format!("computer.screenshot: create output dir: {e}"))
            })?;
        }
        let _ = tokio::fs::remove_file(&out_path).await;

        let output_str = out_path.to_string_lossy().into_owned();
        let argv = backend.argv(&output_str);
        let run = run_local_command("computer.screenshot", &argv, &ctx.cwd, timeout_secs).await?;
        if run.timed_out {
            let _ = tokio::fs::remove_file(&out_path).await;
            // Timeout is an error, never a success-shaped payload.
            return Err(PrimeCortexError::Tool(format!(
                "computer.screenshot: backend timed out after {timeout_secs}s and was killed; \
                 no screenshot was produced at {}: {}",
                out_path.display(),
                run.stderr.trim()
            )));
        }
        if !run.success {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "computer.screenshot: backend exited non-zero: {}",
                run.stderr.trim()
            )));
        }
        let meta = tokio::fs::metadata(&out_path).await.map_err(|e| {
            PrimeCortexError::Tool(format!(
                "computer.screenshot: backend exited 0 but wrote no image at {}: {e}",
                out_path.display()
            ))
        })?;
        if meta.len() > MAX_IMAGE_BYTES {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "computer.screenshot: image is {} bytes, over the {MAX_IMAGE_BYTES}-byte cap; removed",
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&out_path).await.unwrap_or_default();
        let Some(info) = detect_image(&bytes) else {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(
                "computer.screenshot: backend output is not a recognized image \
                 (magic bytes match no PNG/JPEG/GIF/WebP/BMP signature); removed"
                    .to_owned(),
            ));
        };
        let base = Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        let mut result = serde_json::json!({
            "backend": backend.kind_label(),
            "bin": backend.bin(),
            "output_path": relative_display(&base, &out_path),
            "format": info.format,
            "media_type": info.media_type,
            "width": info.width,
            "height": info.height,
            "bytes": bytes.len(),
            "timed_out": false,
            "stdout": run.stdout,
            "stderr": run.stderr,
            "truncated": run.truncated,
        });
        // Without this the model only learns a file name.
        if bytes.len() <= MAX_VISION_BYTES
            && ["image/png", "image/jpeg", "image/webp"].contains(&info.media_type)
        {
            result["_vision_image_data_url"] = serde_json::json!(format!(
                "data:{};base64,{}",
                info.media_type,
                super::image::base64_encode(&bytes)
            ));
        }
        Ok(ToolOutput::ok(result))
    }
}

// ---------------------------------------------------------------------------
// computer.click / computer.type (real xdotool when present)
// ---------------------------------------------------------------------------

/// `computer.click` — real `xdotool mousemove X Y click BUTTON`
/// when `DISPLAY` is set and `xdotool` is in `PATH`; otherwise
/// honest `Unsupported` naming `xdotool`/`DISPLAY`. Approval-gated:
/// a real click can hit any destructive button in the focused
/// desktop session. The unit value is the production tool;
/// `with_xdotool`/`without_backend` are the test seams (mirrors
/// `VoiceSpeakTool::with_backend`).
pub struct ComputerClickTool {
    forced_bin: Option<String>,
    /// Test seam: force the honest `Unsupported` path.
    force_none: bool,
}

impl Default for ComputerClickTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ComputerClickTool {
    /// Production tool: resolve xdotool from env/PATH per run.
    #[must_use]
    pub fn new() -> Self {
        Self {
            forced_bin: None,
            force_none: false,
        }
    }

    /// Test seam: always run `bin` (e.g. a stub xdotool in a temp
    /// dir) instead of environment detection.
    #[must_use]
    pub fn with_xdotool(bin: impl Into<String>) -> Self {
        Self {
            forced_bin: Some(bin.into()),
            force_none: false,
        }
    }

    /// Force "no backend" for tests (honest-`Unsupported` path
    /// without touching env/PATH).
    #[must_use]
    pub fn without_backend() -> Self {
        Self {
            forced_bin: None,
            force_none: true,
        }
    }

    /// xdotool binary for this run, or the honest error.
    fn xdotool_bin(&self) -> Result<String> {
        if self.force_none {
            return Err(no_xdotool_backend("computer.click"));
        }
        match &self.forced_bin {
            Some(b) => Ok(b.clone()),
            None => detect_xdotool().ok_or_else(|| no_xdotool_backend("computer.click")),
        }
    }
}

#[async_trait]
impl Tool for ComputerClickTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "computer.click".to_owned(),
            description: "Click at (x, y) with the real local xdotool binary \
                 (`xdotool mousemove X Y click BUTTON`, default button 1) when \
                 DISPLAY is set and xdotool is in PATH; otherwise honestly \
                 Unsupported naming xdotool/DISPLAY — it never fakes a click. \
                 Requires approval: a real click drives the operator's actual \
                 desktop and can hit any visible (including destructive) button. \
                 mutates=true: the desktop action is an external effect \
                 (checkpoint/ledger treat the call as mutating)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "x": {"type": "integer", "description": "Horizontal pixel coordinate."},
                    "y": {"type": "integer", "description": "Vertical pixel coordinate."},
                    "button": {"type": "integer", "description": "Mouse button (default 1 = left)."}
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let x = required_i64(&arguments, "x")?;
        let y = required_i64(&arguments, "y")?;
        let button = optional_usize(&arguments, "button")?.unwrap_or(DEFAULT_CLICK_BUTTON);
        if button == 0 {
            return Err(PrimeCortexError::InvalidInput(
                "computer.click `button` must be >= 1".to_owned(),
            ));
        }
        // Fail closed before spawning anything.
        #[cfg(windows)]
        let (backend_name, bin, argv) = if self.forced_bin.is_none() && !self.force_none {
            let x_i = i32::try_from(x).map_err(|_| {
                PrimeCortexError::InvalidInput("computer.click `x` out of i32 range".to_owned())
            })?;
            let y_i = i32::try_from(y).map_err(|_| {
                PrimeCortexError::InvalidInput("computer.click `y` out of i32 range".to_owned())
            })?;
            if button > 3 {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "computer.click on Windows supports buttons 1..=3 (got {button})"
                )));
            }
            let b_u = button as u8;
            (
                "win-powershell",
                "powershell.exe".to_owned(),
                super::computer_win::win_click_argv(x_i, y_i, b_u),
            )
        } else {
            let bin = self.xdotool_bin()?;
            let argv = click_argv(&bin, x, y, button);
            ("xdotool", bin, argv)
        };
        #[cfg(not(windows))]
        let (backend_name, bin, argv) = {
            let bin = self.xdotool_bin()?;
            let argv = click_argv(&bin, x, y, button);
            ("xdotool", bin, argv)
        };
        let run =
            run_local_command("computer.click", &argv, &ctx.cwd, DEFAULT_TIMEOUT_SECS).await?;
        if run.timed_out {
            // Timeout is an error: whether the click landed before
            // the kill is unknowable, so success must never be claimed.
            return Err(PrimeCortexError::Tool(format!(
                "computer.click: {backend_name} timed out after {DEFAULT_TIMEOUT_SECS}s and was killed \
                 (the click may or may not have landed): {}",
                run.stderr.trim()
            )));
        }
        if !run.success {
            return Err(PrimeCortexError::Tool(format!(
                "computer.click: {backend_name} exited non-zero: {}",
                run.stderr.trim()
            )));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "backend": backend_name,
            "bin": bin,
            "x": x,
            "y": y,
            "button": button,
            "argv": argv,
            "timed_out": false,
            "stdout": run.stdout,
            "stderr": run.stderr,
            "truncated": run.truncated,
        })))
    }
}

/// `computer.type` — real `xdotool type --clearmodifiers -- TEXT`
/// when `DISPLAY` is set and `xdotool` is in `PATH` (text capped at
/// `MAX_TYPE_CHARS`, as before); otherwise honest `Unsupported`
/// naming `xdotool`/`DISPLAY`. Approval-gated: typed text lands in
/// whatever window has focus on the real desktop.
pub struct ComputerTypeTool {
    forced_bin: Option<String>,
    /// Test seam: force the honest `Unsupported` path.
    force_none: bool,
}

impl Default for ComputerTypeTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ComputerTypeTool {
    /// Production tool: resolve xdotool from env/PATH per run.
    #[must_use]
    pub fn new() -> Self {
        Self {
            forced_bin: None,
            force_none: false,
        }
    }

    /// Test seam: always run `bin` (e.g. a stub xdotool in a temp
    /// dir) instead of environment detection.
    #[must_use]
    pub fn with_xdotool(bin: impl Into<String>) -> Self {
        Self {
            forced_bin: Some(bin.into()),
            force_none: false,
        }
    }

    /// Force "no backend" for tests (honest-`Unsupported` path
    /// without touching env/PATH).
    #[must_use]
    pub fn without_backend() -> Self {
        Self {
            forced_bin: None,
            force_none: true,
        }
    }

    /// xdotool binary for this run, or the honest error.
    fn xdotool_bin(&self) -> Result<String> {
        if self.force_none {
            return Err(no_xdotool_backend("computer.type"));
        }
        match &self.forced_bin {
            Some(b) => Ok(b.clone()),
            None => detect_xdotool().ok_or_else(|| no_xdotool_backend("computer.type")),
        }
    }
}

#[async_trait]
impl Tool for ComputerTypeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "computer.type".to_owned(),
            description: "Type text into the focused window with the real local xdotool \
                 binary (`xdotool type --clearmodifiers -- TEXT`) when DISPLAY is \
                 set and xdotool is in PATH; otherwise honestly Unsupported naming \
                 xdotool/DISPLAY — it never fakes typing. Text is capped at 10000 \
                 characters. Requires approval: typed text goes to whatever window \
                 has focus on the operator's real desktop. mutates=true: \
                 typing is an external effect (checkpoint/ledger treat \
                 the call as mutating)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Text to type into the focused window."}
                },
                "required": ["text"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = required_string(&arguments, "text")?;
        if text.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "computer.type `text` must not be empty".to_owned(),
            ));
        }
        if text.chars().count() > MAX_TYPE_CHARS {
            return Err(PrimeCortexError::InvalidInput(format!(
                "computer.type `text` exceeds the {MAX_TYPE_CHARS}-character cap"
            )));
        }
        // Fail closed before spawning anything.
        #[cfg(windows)]
        let (backend_name, bin, argv) = if self.forced_bin.is_none() && !self.force_none {
            (
                "win-powershell",
                "powershell.exe".to_owned(),
                super::computer_win::win_type_argv(&text),
            )
        } else {
            let bin = self.xdotool_bin()?;
            let argv = type_argv(&bin, &text);
            ("xdotool", bin, argv)
        };
        #[cfg(not(windows))]
        let (backend_name, bin, argv) = {
            let bin = self.xdotool_bin()?;
            let argv = type_argv(&bin, &text);
            ("xdotool", bin, argv)
        };
        let run = run_local_command("computer.type", &argv, &ctx.cwd, DEFAULT_TIMEOUT_SECS).await?;
        if run.timed_out {
            // Timeout is an error: whether (part of) the text landed
            // before the kill is unknowable, so success must never
            // be claimed.
            return Err(PrimeCortexError::Tool(format!(
                "computer.type: {backend_name} timed out after {DEFAULT_TIMEOUT_SECS}s and was killed \
                 (typed text may be incomplete): {}",
                run.stderr.trim()
            )));
        }
        if !run.success {
            return Err(PrimeCortexError::Tool(format!(
                "computer.type: {backend_name} exited non-zero: {}",
                run.stderr.trim()
            )));
        }
        Ok(ToolOutput::ok(serde_json::json!({
            "backend": backend_name,
            "bin": bin,
            "chars": text.chars().count(),
            "argv_tail": if backend_name == "win-powershell" {
                vec!["<redacted>".to_owned()]
            } else {
                argv.iter().skip(1).cloned().collect::<Vec<_>>()
            },
            "timed_out": false,
            "stdout": run.stdout,
            "stderr": run.stderr,
            "truncated": run.truncated,
        })))
    }
}

#[cfg(test)]
#[path = "computer_tests.rs"]
mod tests;
