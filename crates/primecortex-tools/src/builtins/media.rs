//! `image.generate` and `vision.analyze` — honest media hooks that
//! only run with an operator-configured backend.
//!
//! - `image.generate`: runs the command template named by
//!   `PRIMECORTEX_IMAGE_CMD` (shell-free argv split on whitespace;
//!   the prompt is passed as a single argv element after the
//!   `{prompt}` placeholder, or appended when no placeholder is
//!   present; the output path is substituted for `{output}`).
//!   Writes its PNG/WebP/JPEG into the workspace cwd. Without the
//!   env var (or a missing binary) the tool honestly returns
//!   `Unsupported` — no image is ever fabricated.
//! - `vision.analyze`: sends a local image (base64 data URL, the
//!   OpenAI chat-completions vision shape) to the endpoint named by
//!   `PRIMECORTEX_VISION_BASE_URL` with `PRIMECORTEX_VISION_API_KEY`
//!   and `PRIMECORTEX_VISION_MODEL`. Without a configured endpoint
//!   it honestly returns `Unsupported`. `image.read` (local header
//!   inspection, no upload) already exists and is unaffected.

use super::image::{base64_encode, detect_image};
use super::path::{
    optional_string, optional_usize, relative_display, required_string, resolve_confined,
    truncate_middle,
};
use super::scrubbed_env;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// Env var naming the image-generation command template.
pub(crate) const IMAGE_CMD_ENV: &str = "PRIMECORTEX_IMAGE_CMD";
/// Env var naming an OpenAI-compatible `/images/generations` base URL.
pub(crate) const IMAGE_BASE_URL_ENV: &str = "PRIMECORTEX_IMAGE_BASE_URL";
/// Env var naming the API key for `PRIMECORTEX_IMAGE_BASE_URL`.
pub(crate) const IMAGE_API_KEY_ENV: &str = "PRIMECORTEX_IMAGE_API_KEY";
/// Env var naming the image model id (default `gpt-image-1`).
pub(crate) const IMAGE_MODEL_ENV: &str = "PRIMECORTEX_IMAGE_MODEL";
/// Env var naming the OpenAI-compatible vision endpoint base URL.
pub(crate) const VISION_BASE_URL_ENV: &str = "PRIMECORTEX_VISION_BASE_URL";
/// Env var naming the vision endpoint API key.
pub(crate) const VISION_API_KEY_ENV: &str = "PRIMECORTEX_VISION_API_KEY";
/// Env var naming the vision model id.
pub(crate) const VISION_MODEL_ENV: &str = "PRIMECORTEX_VISION_MODEL";

/// Default generation timeout (seconds).
const GEN_DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Hard cap on the generation timeout (seconds).
const GEN_MAX_TIMEOUT_SECS: u64 = 600;
/// Output cap per stream (characters), same order as `shell.run`.
const GEN_MAX_OUTPUT_CHARS: usize = 30_000;
/// Hard cap on the prompt (characters).
const GEN_MAX_PROMPT_CHARS: usize = 10_000;
/// Hard cap on the produced image (bytes, 32 MiB).
const GEN_MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
/// Hard cap on the vision image read (bytes, 16 MiB like `image.read`).
const VISION_MAX_IMAGE_BYTES: u64 = 16 * 1024 * 1024;
/// Vision request timeout (seconds).
const VISION_TIMEOUT_SECS: u64 = 120;
/// Cap on the vision reply text returned to the model (characters).
const VISION_MAX_REPLY_CHARS: usize = 20_000;

/// Nonempty env value (trimmed-empty counts as unset).
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Split a command template into argv on whitespace (no shell, no
/// quoting rules — prompts travel as single argv elements, so quotes
/// and shell metacharacters in the prompt are inert).
fn split_template(template: &str) -> Vec<String> {
    template.split_whitespace().map(ToOwned::to_owned).collect()
}

/// Substitute the prompt/output placeholders into a template argv.
///
/// - `{prompt}` in an element is replaced by the prompt (the whole
///   element or the substring when embedded).
/// - `{output}` likewise with the absolute output path.
/// - When no `{prompt}` placeholder exists anywhere, the prompt is
///   appended as the last argv element (the common simple-template
///   convention: `my-gen --prompt`-less CLIs that take it last).
pub(crate) fn build_command(template: &str, prompt: &str, output: &str) -> Vec<String> {
    let mut argv: Vec<String> = split_template(template)
        .into_iter()
        .map(|tok| tok.replace("{output}", output).replace("{prompt}", prompt))
        .collect();
    if !template.contains("{prompt}") {
        argv.push(prompt.to_owned());
    }
    argv
}

/// Configured image command template, honestly `Unsupported` when
/// unset or pointing at a missing binary.
pub(crate) fn configured_image_cmd() -> Result<String> {
    let template = env_nonempty(IMAGE_CMD_ENV).ok_or_else(|| {
        PrimeCortexError::Unsupported(format!(
            "image.generate is not configured: {IMAGE_CMD_ENV} is unset — set it to a \
             command template (e.g. \"my-image-gen --out {{output}} {{prompt}}\") whose \
             binary writes a PNG/WebP/JPEG into the workspace. Without it image.generate \
             stays disabled instead of faking an image."
        ))
    })?;
    let first = split_template(&template)
        .first()
        .cloned()
        .unwrap_or_default();
    if first.is_empty() || !Path::new(&first).is_file() {
        return Err(PrimeCortexError::Unsupported(format!(
            "image.generate: {IMAGE_CMD_ENV} binary {first:?} does not exist; point it at \
             an installed image-generation CLI or image.generate stays disabled"
        )));
    }
    Ok(template)
}

/// `image.generate` — generate an image with an operator-configured
/// local CLI (approval-gated: it spawns an arbitrary operator binary).
pub struct ImageGenerateTool;

#[async_trait]
impl Tool for ImageGenerateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "image.generate".to_owned(),
            description: "Generate an image from a text prompt by running the operator-configured \
                 command template from PRIMECORTEX_IMAGE_CMD (shell-free argv; {prompt} and \
                 {output} placeholders, prompt appended when no placeholder exists). Requires \
                 approval. Without a configured backend this honestly returns Unsupported \
                 and creates nothing — images are never fabricated. The output image is \
                 verified by magic bytes and capped at 32 MiB."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "Text prompt describing the image."},
                    "output_path": {"type": "string", "description": "Image output path inside the workspace (default: generated.png)."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 120, max 600)."}
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let prompt = required_string(&arguments, "prompt")?;
        if prompt.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "image.generate `prompt` must not be empty".to_owned(),
            ));
        }
        if prompt.chars().count() > GEN_MAX_PROMPT_CHARS {
            return Err(PrimeCortexError::InvalidInput(format!(
                "image.generate `prompt` exceeds the {GEN_MAX_PROMPT_CHARS}-character cap"
            )));
        }
        let output_arg = optional_string(&arguments, "output_path")?
            .unwrap_or_else(|| "generated.png".to_owned());
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(GEN_DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, GEN_MAX_TIMEOUT_SECS as usize) as u64;

        // Fail closed before touching the filesystem or any process.
        if let Some(base_url) = env_nonempty(IMAGE_BASE_URL_ENV)
            && env_nonempty(IMAGE_CMD_ENV).is_none()
        {
            let api_key = env_nonempty(IMAGE_API_KEY_ENV).ok_or_else(|| {
                PrimeCortexError::Unsupported(format!(
                    "image.generate: {IMAGE_BASE_URL_ENV} is set but {IMAGE_API_KEY_ENV} is unset"
                ))
            })?;
            let model = env_nonempty(IMAGE_MODEL_ENV).unwrap_or_else(|| "gpt-image-1".to_owned());
            let out_path = resolve_confined(&ctx.cwd, &output_arg)?;
            if let Some(parent) = out_path.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    PrimeCortexError::Tool(format!("image.generate: create output dir: {e}"))
                })?;
            }
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(timeout_secs))
                .build()
                .map_err(|e| PrimeCortexError::Tool(format!("image.generate client: {e}")))?;
            let endpoint = format!("{}/images/generations", base_url.trim_end_matches('/'));
            let resp = client
                .post(&endpoint)
                .bearer_auth(&api_key)
                .json(&serde_json::json!({
                    "model": model,
                    "prompt": prompt,
                    "response_format": "b64_json",
                }))
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("image.generate HTTP: {e}")))?;
            if !resp.status().is_success() {
                let code = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(PrimeCortexError::Tool(format!(
                    "image.generate HTTP {code}: {body}"
                )));
            }
            let body: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("image.generate JSON: {e}")))?;
            let b64 = body
                .pointer("/data/0/b64_json")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    PrimeCortexError::Tool("image.generate: missing data[0].b64_json".into())
                })?;
            let bytes = super::browser_dom::decode_base64(b64)?;
            let info = detect_image(&bytes).ok_or_else(|| {
                PrimeCortexError::Tool("image.generate: endpoint returned non-image bytes".into())
            })?;
            tokio::fs::write(&out_path, &bytes)
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("image.generate write: {e}")))?;
            let base = Path::new(&ctx.cwd)
                .canonicalize()
                .unwrap_or_else(|_| ctx.cwd.clone().into());
            return Ok(ToolOutput::ok(serde_json::json!({
                "path": relative_display(&base, &out_path),
                "format": info.format,
                "width": info.width,
                "height": info.height,
                "bytes": bytes.len(),
                "engine": "openai-images-http",
            })));
        }

        if env_nonempty(IMAGE_CMD_ENV).is_none()
            && let Ok(out) = super::media_suite::run_cloud_image(ctx, &arguments, false).await
        {
            return Ok(out);
        }

        let template = configured_image_cmd()?;

        let out_path = resolve_confined(&ctx.cwd, &output_arg)?;
        if let Some(parent) = out_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                PrimeCortexError::Tool(format!("image.generate: create output dir: {e}"))
            })?;
        }
        let _ = tokio::fs::remove_file(&out_path).await;

        let output_str = out_path.to_string_lossy().into_owned();
        let argv = build_command(&template, &prompt, &output_str);
        let Some((bin, args)) = argv.split_first() else {
            return Err(PrimeCortexError::Unsupported(
                "image.generate: configured command template is empty".to_owned(),
            ));
        };
        let mut command = tokio::process::Command::new(bin);
        command
            .args(args)
            .current_dir(&ctx.cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear()
            .kill_on_drop(true);
        for (key, value) in scrubbed_env() {
            command.env(key, value);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY (process-group): `pre_exec` only calls `setpgid`,
            // which is async-signal-safe; no Rust object state is touched.
            unsafe {
                command.as_std_mut().pre_exec(|| {
                    if libc_setpgid() != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = command.spawn().map_err(|e| {
            PrimeCortexError::Tool(format!("image.generate: cannot run {bin:?}: {e}"))
        })?;
        let pid = child.id().map(|v| v as i32);
        let output = match tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return Err(PrimeCortexError::Tool(format!(
                    "image.generate: backend failed: {e}"
                )));
            }
            Err(_) => {
                if let Some(pid) = pid {
                    kill_process_tree(pid);
                }
                let _ = tokio::fs::remove_file(&out_path).await;
                // A timeout is a failure, never a success-shaped
                // payload: the caller (and CLI exit code) must see
                // an error, and no partial file is left behind.
                return Err(PrimeCortexError::Tool(format!(
                    "image.generate: generation timed out after {timeout_secs}s and was killed; \
                     no image was produced at {}",
                    out_path.display()
                )));
            }
        };
        let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
        let (stdout, stdout_cut) = truncate_middle(&stdout_text, GEN_MAX_OUTPUT_CHARS);
        let (stderr, stderr_cut) = truncate_middle(&stderr_text, GEN_MAX_OUTPUT_CHARS);
        if !output.status.success() {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "image.generate: backend exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        let meta = tokio::fs::metadata(&out_path).await.map_err(|e| {
            PrimeCortexError::Tool(format!(
                "image.generate: backend exited 0 but wrote no image at {}: {e}",
                out_path.display()
            ))
        })?;
        if meta.len() > GEN_MAX_IMAGE_BYTES {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "image.generate: image is {} bytes, over the {GEN_MAX_IMAGE_BYTES}-byte cap; removed",
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&out_path).await.unwrap_or_default();
        let Some(info) = detect_image(&bytes) else {
            let _ = tokio::fs::remove_file(&out_path).await;
            return Err(PrimeCortexError::Tool(
                "image.generate: backend output is not a recognized image \
                 (magic bytes match no PNG/JPEG/GIF/WebP/BMP signature); removed"
                    .to_owned(),
            ));
        };
        let base = Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        Ok(ToolOutput::ok(serde_json::json!({
            "output_path": relative_display(&base, &out_path),
            "format": info.format,
            "media_type": info.media_type,
            "width": info.width,
            "height": info.height,
            "bytes": bytes.len(),
            "prompt_chars": prompt.chars().count(),
            "timed_out": false,
            "stdout": stdout,
            "stderr": stderr,
            "truncated": stdout_cut || stderr_cut,
        })))
    }
}

/// Vision endpoint configuration from env (honest `Unsupported`
/// naming every missing piece when unconfigured).
pub(crate) struct VisionConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

pub(crate) fn configured_vision() -> Result<VisionConfig> {
    let mut missing: Vec<String> = Vec::new();
    let base_url = env_nonempty(VISION_BASE_URL_ENV);
    if base_url.is_none() {
        missing.push(format!("{VISION_BASE_URL_ENV} is unset"));
    }
    let api_key = env_nonempty(VISION_API_KEY_ENV);
    if api_key.is_none() {
        missing.push(format!("{VISION_API_KEY_ENV} is unset"));
    }
    let model = env_nonempty(VISION_MODEL_ENV);
    if model.is_none() {
        missing.push(format!("{VISION_MODEL_ENV} is unset"));
    }
    if !missing.is_empty() {
        return Err(PrimeCortexError::Unsupported(format!(
            "vision.analyze has no configured vision endpoint ({}); set the env vars to an \
             OpenAI-compatible chat-completions endpoint with a vision model. For local \
             header inspection without upload use image.read instead.",
            missing.join("; ")
        )));
    }
    match (base_url, api_key, model) {
        (Some(b), Some(k), Some(m)) => Ok(VisionConfig {
            base_url: b.trim_end_matches('/').to_owned(),
            api_key: k,
            model: m,
        }),
        _ => Err(PrimeCortexError::Unsupported(
            "vision.analyze: incomplete vision configuration".to_owned(),
        )),
    }
}

/// Build the OpenAI-compatible vision chat request body (pure;
/// unit-tested so the wire shape is pinned without any endpoint).
pub(crate) fn vision_request_body(
    cfg: &VisionConfig,
    prompt: &str,
    data_url: &str,
) -> serde_json::Value {
    serde_json::json!({
        "model": cfg.model,
        "messages": [{
            "role": "user",
            "content": [
                {"type": "text", "text": prompt},
                {"type": "image_url", "image_url": {"url": data_url}},
            ],
        }],
        "max_tokens": 1024,
    })
}

/// Extract the assistant text from a chat-completions response body
/// (pure; `None` on any unexpected shape — never fabricated).
pub(crate) fn extract_vision_text(body: &serde_json::Value) -> Option<String> {
    body.get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// `vision.analyze` — ask a configured OpenAI-compatible vision
/// endpoint about a local image file (base64 data URL).
pub struct VisionAnalyzeTool;

#[async_trait]
impl Tool for VisionAnalyzeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "vision.analyze".to_owned(),
            description: "Analyze a local image file with a configured OpenAI-compatible vision \
                 endpoint (PRIMECORTEX_VISION_BASE_URL + PRIMECORTEX_VISION_API_KEY + \
                 PRIMECORTEX_VISION_MODEL): the image is sent as a base64 data URL in a \
                 chat-completions request. Without a configured endpoint this honestly \
                 returns Unsupported and uploads nothing — use image.read for local header \
                 inspection instead. The image must be a real image by magic bytes (16 MiB cap)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative local image path."},
                    "prompt": {"type": "string", "description": "Question/instruction for the vision model."}
                },
                "required": ["path", "prompt"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let path = required_string(&arguments, "path")?;
        let prompt = required_string(&arguments, "prompt")?;
        if prompt.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "vision.analyze `prompt` must not be empty".to_owned(),
            ));
        }
        // Fail closed before reading/uploading anything.
        let cfg = configured_vision()?;

        let full = resolve_confined(&ctx.cwd, &path)?;
        let meta = tokio::fs::metadata(&full).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                PrimeCortexError::NotFound(format!("vision.analyze path not found: {path}"))
            } else {
                PrimeCortexError::Tool(format!("vision.analyze {path}: {e}"))
            }
        })?;
        if !meta.is_file() {
            return Err(PrimeCortexError::InvalidInput(format!(
                "vision.analyze: {path} is not a file"
            )));
        }
        if meta.len() > VISION_MAX_IMAGE_BYTES {
            return Err(PrimeCortexError::InvalidInput(format!(
                "vision.analyze: {path} is {} bytes, over the {VISION_MAX_IMAGE_BYTES}-byte cap",
                meta.len()
            )));
        }
        let bytes = tokio::fs::read(&full)
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("vision.analyze {path}: {e}")))?;
        let Some(info) = detect_image(&bytes) else {
            return Err(PrimeCortexError::Tool(format!(
                "vision.analyze: {path} is not a recognized image (magic bytes match no \
                 PNG/JPEG/GIF/WebP/BMP signature); nothing was uploaded"
            )));
        };
        let data_url = format!("data:{};base64,{}", info.media_type, base64_encode(&bytes));
        let body = vision_request_body(&cfg, &prompt, &data_url);
        let url = format!("{}/chat/completions", cfg.base_url);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(VISION_TIMEOUT_SECS))
            .build()
            .map_err(|e| PrimeCortexError::Tool(format!("vision.analyze: client build: {e}")))?;
        let response = client
            .post(&url)
            .bearer_auth(&cfg.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                PrimeCortexError::Tool(format!(
                    "vision.analyze: POST {url} failed (endpoint unreachable?): {e}"
                ))
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            let (excerpt, _) = truncate_middle(&text, 500);
            return Err(PrimeCortexError::Tool(format!(
                "vision.analyze: endpoint returned {status}: {excerpt}"
            )));
        }
        let parsed: serde_json::Value = response.json().await.map_err(|e| {
            PrimeCortexError::Tool(format!("vision.analyze: invalid JSON reply: {e}"))
        })?;
        let Some(reply) = extract_vision_text(&parsed) else {
            return Err(PrimeCortexError::Tool(
                "vision.analyze: endpoint reply carried no assistant text \
                 (unexpected chat-completions shape)"
                    .to_owned(),
            ));
        };
        let (text, cut) = truncate_middle(&reply, VISION_MAX_REPLY_CHARS);
        Ok(ToolOutput::ok(serde_json::json!({
            "path": path,
            "format": info.format,
            "media_type": info.media_type,
            "width": info.width,
            "height": info.height,
            "bytes": bytes.len(),
            "model": cfg.model,
            "analysis": text,
            "truncated": cut,
        })))
    }
}

#[cfg(unix)]
fn libc_setpgid() -> i32 {
    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
    }
    // SAFETY: plain FFI call with constant args; no Rust state touched.
    unsafe { setpgid(0, 0) }
}

#[cfg(unix)]
fn kill_process_tree(pid: i32) {
    if pid <= 1 {
        return;
    }
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    // SAFETY: FFI kill with constant signal numbers; ESRCH tolerated.
    unsafe {
        let _ = kill(-pid, 9);
        let _ = kill(pid, 9);
    }
}

#[cfg(not(unix))]
fn kill_process_tree(pid: i32) {
    let _ = pid;
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
