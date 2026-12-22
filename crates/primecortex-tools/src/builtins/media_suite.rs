//! Complete Pure-Rust Media Suite (0 Turn-1 tokens — all tools deferred behind `tool_search`):
//! - Video & Omni: `video.generate`, `video.edit`, `video.extend`, `video.upscale`
//!   (`gemini-omni-1.2-flash` on Vertex AI / Gemini API + Google Veo 3.1 `predictLongRunning` polling)
//! - Images: `image.generate`, `image.edit`
//!   (`gemini-nano-banana-3` 1K–8K / 14 refs / RGBA transparency / upscale + legacy Gemini Image + Azure AI Foundry / OpenAI)
//! - Music: `music.generate`
//!   (Vertex AI Lyria: `lyria-3-pro-preview`, `lyria-3-clip-preview`, `lyria-002`)
//! - Cloud TTS & STT helpers invoked by `voice.speak`, `voice.transcribe`, and Web `/api/media/{tts,stt}`:
//!   Google Vertex/Gemini (`gemini-3.8-flash-tts`, `gemini-3.5-transcribe`, ...) + Azure AI Foundry / OpenAI.

use super::browser_session::decode_base64_std_pub;
use super::image::base64_encode;
use super::path::{optional_string, required_string, resolve_confined, resolve_confined_no_git};
use super::web_http::read_body_capped;
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_provider::azure_foundry::DEFAULT_AZURE_API_VERSION;
use primecortex_provider::retry::RetryConfig;
use primecortex_provider::vertex::{
    DEFAULT_VERTEX_API_VERSION, VertexAuth, VertexConfig, VertexProvider, VertexWire,
    vertex_host_for_location,
};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use reqwest::Client;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Re-exported standard base64 encoder for media HTTP APIs.
#[must_use]
pub fn media_b64_encode(bytes: &[u8]) -> String {
    base64_encode(bytes)
}

/// Re-exported standard base64 decoder for media HTTP APIs.
pub fn media_b64_decode(raw: &str) -> Result<Vec<u8>> {
    decode_base64_std_pub(raw)
}

/// Persisted file name under `<data_dir>` for user-configured media & live model overrides (`0o600`).
pub const MEDIA_MODELS_CONFIG_FILE: &str = "media-models.json";

/// Dynamic, freely overridable model IDs for all media & live capabilities.
///
/// Resolution priority for every capability:
/// 1. Explicit tool / API argument (`model`)
/// 2. Environment variable (`PRIMECORTEX_<KIND>_MODEL`)
/// 3. Persisted user override in `<data_dir>/media-models.json`
/// 4. Minimal offline fallback default (only when no dynamic override is set)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct MediaModelsConfig {
    #[serde(default)]
    pub video_model: Option<String>,
    #[serde(default)]
    pub veo_model: Option<String>,
    #[serde(default)]
    pub image_model: Option<String>,
    #[serde(default)]
    pub azure_image_model: Option<String>,
    #[serde(default)]
    pub music_model: Option<String>,
    #[serde(default)]
    pub tts_model: Option<String>,
    #[serde(default)]
    pub azure_tts_model: Option<String>,
    #[serde(default)]
    pub stt_model: Option<String>,
    #[serde(default)]
    pub azure_stt_model: Option<String>,
    #[serde(default)]
    pub live_vertex_model: Option<String>,
    #[serde(default)]
    pub live_gemini_model: Option<String>,
}

impl MediaModelsConfig {
    /// Load `<data_dir>/media-models.json` if present (falls back to empty overrides).
    #[must_use]
    pub fn load(data_dir: &Path) -> Self {
        let p = data_dir.join(MEDIA_MODELS_CONFIG_FILE);
        std::fs::read_to_string(p)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Save `<data_dir>/media-models.json` atomically with `0o600` permissions on Unix.
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(data_dir).map_err(|e| {
            PrimeCortexError::Storage(format!("media config mkdir {}: {e}", data_dir.display()))
        })?;
        let path = data_dir.join(MEDIA_MODELS_CONFIG_FILE);
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| PrimeCortexError::Storage(format!("media config serialize: {e}")))?;
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)
                .map_err(|e| PrimeCortexError::Storage(format!("media config write tmp: {e}")))?;
            f.write_all(json.as_bytes())
                .map_err(|e| PrimeCortexError::Storage(format!("media config write: {e}")))?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, &json)
                .map_err(|e| PrimeCortexError::Storage(format!("media config write: {e}")))?;
        }
        std::fs::rename(&tmp, &path)
            .map_err(|e| PrimeCortexError::Storage(format!("media config rename: {e}")))?;
        Ok(())
    }
}

/// Data directory whose saved provider keys the media tools may use.
static SAVED_KEYS_DIR: std::sync::RwLock<Option<std::path::PathBuf>> = std::sync::RwLock::new(None);

/// Let speech, images and video use the keys saved in the app, not only
/// those in the environment.
pub fn use_saved_provider_keys(data_dir: &Path) {
    if let Ok(mut dir) = SAVED_KEYS_DIR.write() {
        *dir = Some(data_dir.to_path_buf());
    }
}

fn saved_keys_dir() -> Option<std::path::PathBuf> {
    SAVED_KEYS_DIR.read().ok().and_then(|dir| dir.clone())
}

/// Saved key and base URL of a catalog provider.
fn saved_provider(id: &str) -> Option<(String, String)> {
    let cfg = primecortex_provider::catalog::ProvidersConfig::load(&saved_keys_dir()?).ok()?;
    let spec = primecortex_provider::catalog::find_provider(id)?;
    cfg.providers
        .get(spec.id)
        .filter(|p| !p.api_key.trim().is_empty())?;
    Some((cfg.effective_key(spec)?, cfg.effective_base_url(spec)))
}

fn saved_vertex_auth() -> Option<(VertexAuth, Option<String>)> {
    let (key, _) = saved_provider("google-vertex")?;
    let key = key.trim();
    if key.starts_with('{') {
        VertexAuth::from_json_str(key).ok()
    } else if Path::new(key).is_file() {
        VertexAuth::from_file(key).ok()
    } else {
        let token = key.strip_prefix("Bearer ").unwrap_or(key).trim();
        Some((VertexAuth::StaticBearer(token.to_owned()), None))
    }
}

fn load_runtime_media_config() -> MediaModelsConfig {
    if let Some(dir) = saved_keys_dir() {
        return MediaModelsConfig::load(&dir);
    }
    if let Ok(dir) = std::env::var("PRIMECORTEX_DATA_DIR") {
        let t = dir.trim();
        if !t.is_empty() {
            return MediaModelsConfig::load(Path::new(t));
        }
    }
    MediaModelsConfig::default()
}

/// Resolve a media model ID dynamically:
/// explicit arg -> env var -> persisted `media-models.json` override -> minimal offline fallback.
#[must_use]
pub fn resolve_media_model(
    explicit: Option<&str>,
    env_var: &str,
    config_override: Option<&str>,
    offline_fallback: &str,
) -> String {
    if let Some(m) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_owned();
    }
    if let Ok(m) = std::env::var(env_var) {
        let t = m.trim();
        if !t.is_empty() {
            return t.to_owned();
        }
    }
    if let Some(m) = config_override.map(str::trim).filter(|s| !s.is_empty()) {
        return m.to_owned();
    }
    offline_fallback.to_owned()
}

/// Default session-artifact root directory (relative to cwd when `PRIMECORTEX_MEDIA_DIR` is unset).
pub const MEDIA_DIR_ENV: &str = "PRIMECORTEX_MEDIA_DIR";

/// Minimal offline fallback video model (override via `PRIMECORTEX_VIDEO_MODEL` / `media-models.json`).
pub const VIDEO_MODELS: &[&str] = &["gemini-omni-1.2-flash"];

/// Hard cap on one reference-media file read into RAM for inlining
/// (TOOLS-8; same 16 MiB order as `fs.read`), checked by metadata
/// before any read.
pub(crate) const MAX_INLINE_MEDIA_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Hard cap on one media-API JSON response body (TOOLS-8).
const MAX_MEDIA_JSON_BYTES: usize = 16 * 1024 * 1024;
/// Hard cap on one binary media response body (TOOLS-8).
const MAX_MEDIA_BINARY_BYTES: usize = 64 * 1024 * 1024;
/// Hard cap on one media-API error body retained for the message.
const MAX_MEDIA_ERROR_BYTES: usize = 1024 * 1024;

/// Minimal offline fallback Google image model (override via `PRIMECORTEX_IMAGE_MODEL` / `media-models.json`).
pub const GOOGLE_IMAGE_MODELS: &[&str] = &["gemini-nano-banana-3"];

/// Minimal offline fallback Lyria music model (override via `PRIMECORTEX_MUSIC_MODEL` / `media-models.json`).
pub const MUSIC_MODELS: &[&str] = &["lyria-3-pro-preview"];

/// Minimal offline fallback Google TTS model (override via `PRIMECORTEX_TTS_MODEL` / `media-models.json`).
pub const GOOGLE_TTS_MODELS: &[&str] = &["gemini-3.8-flash-tts"];

/// Minimal offline fallback Google STT model (override via `PRIMECORTEX_STT_MODEL` / `media-models.json`).
pub const GOOGLE_STT_MODELS: &[&str] = &["gemini-3.5-transcribe"];

/// Validate a single URL/filesystem path segment for session media artifacts (strict path-traversal guard).
pub fn validate_artifact_segment(seg: &str) -> Result<&str> {
    let trimmed = seg.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains("..")
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "invalid media artifact path segment: {seg:?}"
        )));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "unsafe characters in media artifact segment: {seg:?}"
        )));
    }
    Ok(trimmed)
}

/// Resolve the root directory where generated session media artifacts live.
#[must_use]
pub fn media_artifacts_root(base_dir: &Path) -> PathBuf {
    if let Ok(env_dir) = std::env::var(MEDIA_DIR_ENV)
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir.trim());
    }
    base_dir.join("media-artifacts")
}

/// Safely resolve an existing media artifact path for serving via `GET /api/media/artifacts/{session_id}/{filename}`.
pub fn resolve_media_artifact(
    root: &Path,
    session_id: &str,
    filename: &str,
) -> Result<(PathBuf, &'static str)> {
    let sid = validate_artifact_segment(session_id)?;
    let fname = validate_artifact_segment(filename)?;
    let path = root.join(sid).join(fname);
    if !path.is_file() {
        return Err(PrimeCortexError::NotFound(format!(
            "media artifact not found: {sid}/{fname}"
        )));
    }
    let mime = mime_from_filename(fname);
    Ok((path, mime))
}

/// Save generated binary media safely into `<root>/<session_id>/<uuid>.<ext>` (and optional workspace copy).
pub fn save_media_artifact(
    ctx: &ToolContext,
    ext: &str,
    bytes: &[u8],
    explicit_rel_path: Option<&str>,
) -> Result<(PathBuf, String)> {
    let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let safe_ext = if clean_ext.is_empty() || !clean_ext.chars().all(|c| c.is_ascii_alphanumeric())
    {
        "bin"
    } else {
        clean_ext.as_str()
    };
    let safe_sid = sanitize_session_segment(&ctx.session_id);
    let root = media_artifacts_root(Path::new(&ctx.cwd));
    let session_dir = root.join(&safe_sid);
    std::fs::create_dir_all(&session_dir)
        .map_err(|e| PrimeCortexError::Tool(format!("create media artifact dir: {e}")))?;
    let filename = format!("{}.{safe_ext}", uuid::Uuid::new_v4());
    let artifact_path = session_dir.join(&filename);
    std::fs::write(&artifact_path, bytes)
        .map_err(|e| PrimeCortexError::Tool(format!("write media artifact: {e}")))?;

    if let Some(rel) = explicit_rel_path.map(str::trim).filter(|s| !s.is_empty()) {
        let out = resolve_confined_no_git(&ctx.cwd, rel)?;
        if let Some(p) = out.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        std::fs::write(&out, bytes)
            .map_err(|e| PrimeCortexError::Tool(format!("write workspace media copy: {e}")))?;
    }

    let url = format!("/api/media/artifacts/{safe_sid}/{filename}");
    Ok((artifact_path, url))
}

fn sanitize_session_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "default".to_owned()
    } else {
        cleaned
    }
}

/// Infer HTTP MIME type from a media artifact filename.
#[must_use]
pub fn mime_from_filename(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".mp4") {
        "video/mp4"
    } else if lower.ends_with(".webm") {
        "video/webm"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".wav") {
        "audio/wav"
    } else if lower.ends_with(".mp3") {
        "audio/mpeg"
    } else if lower.ends_with(".ogg") {
        "audio/ogg"
    } else {
        "application/octet-stream"
    }
}

fn ext_from_mime(mime: &str) -> &'static str {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("mp4") {
        "mp4"
    } else if lower.contains("webm") {
        "webm"
    } else if lower.contains("png") {
        "png"
    } else if lower.contains("jpeg") || lower.contains("jpg") {
        "jpg"
    } else if lower.contains("webp") {
        "webp"
    } else if lower.contains("mpeg") || lower.contains("mp3") {
        "mp3"
    } else if lower.contains("wav") || lower.contains("pcm") {
        "wav"
    } else {
        "bin"
    }
}

/// Wrap raw 16-bit little-endian PCM bytes in a standard 44-byte RIFF/WAVE header (pure Rust).
#[must_use]
pub fn pcm16_to_wav(pcm_le: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let byte_rate = sample_rate
        .saturating_mul(u32::from(channels))
        .saturating_mul(2);
    let block_align = channels.saturating_mul(2);
    let data_len = u32::try_from(pcm_le.len()).unwrap_or(u32::MAX);
    let riff_len = data_len.saturating_add(36);
    let mut wav = Vec::with_capacity(44 + pcm_le.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm_le);
    wav
}

/// Resolved cloud backend for media operations.
#[derive(Debug, Clone)]
pub enum GoogleMediaEndpoint {
    Vertex {
        base_url: String,
        project_id: String,
        location: String,
        bearer_token: String,
    },
    GeminiApi {
        base_url: String,
        api_key: String,
    },
}

/// Resolved Azure AI Foundry / OpenAI media backend.
#[derive(Debug, Clone)]
pub struct AzureMediaEndpoint {
    pub base_url: String,
    pub api_key: String,
    pub is_bearer: bool,
    pub api_version: String,
    pub is_azure: bool,
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Resolve Google Vertex AI (preferred) or Gemini Developer API credentials from env/ADC.
pub async fn resolve_google_media(
    preferred_backend: Option<&str>,
    location_override: Option<&str>,
) -> Result<GoogleMediaEndpoint> {
    let want_gemini_api = preferred_backend
        .map(str::trim)
        .is_some_and(|b| b.eq_ignore_ascii_case("gemini") || b.eq_ignore_ascii_case("gemini_api"));

    if !want_gemini_api {
        // 1. Test / custom Vertex override
        if let Some(ov) = env_nonempty("PRIMECORTEX_MEDIA_VERTEX_BASE") {
            let proj = env_nonempty("GOOGLE_CLOUD_PROJECT")
                .or_else(|| env_nonempty("VERTEX_PROJECT_ID"))
                .unwrap_or_else(|| "test-project".to_owned());
            let loc = location_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| env_nonempty("GOOGLE_CLOUD_LOCATION"))
                .unwrap_or_else(|| "global".to_owned());
            let tok = env_nonempty("GOOGLE_VERTEX_API_KEY")
                .unwrap_or_else(|| "test-vertex-token".to_owned());
            return Ok(GoogleMediaEndpoint::Vertex {
                base_url: ov.trim_end_matches('/').to_owned(),
                project_id: proj,
                location: loc,
                bearer_token: tok,
            });
        }
        // 2. Real Vertex AI via ADC / Service Account JSON / static bearer
        let auth_pair = if let Ok(pair) = VertexAuth::from_adc() {
            Some(pair)
        } else {
            env_nonempty("GOOGLE_VERTEX_API_KEY")
                .map(|t| (VertexAuth::StaticBearer(t), None))
                .or_else(saved_vertex_auth)
        };
        if let Some((auth, sa_proj)) = auth_pair
            && let Some(project_id) = env_nonempty("GOOGLE_CLOUD_PROJECT")
                .or_else(|| env_nonempty("VERTEX_PROJECT_ID"))
                .or(sa_proj)
        {
            let location = location_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| env_nonempty("GOOGLE_CLOUD_LOCATION"))
                .unwrap_or_else(|| "global".to_owned());
            let vp = VertexProvider::new(VertexConfig {
                project_id: project_id.clone(),
                location: location.clone(),
                // Token minting is model-independent; no guessed
                // model name is baked in (B18 residual).
                model: String::new(),
                wire: VertexWire::Gemini,
                auth,
                api_version: DEFAULT_VERTEX_API_VERSION.to_owned(),
                endpoint_override: None,
                labels: BTreeMap::new(),
                retry: RetryConfig::default(),
            });
            let bearer_token = vp.bearer_token().await?;
            let base_url = format!("https://{}", vertex_host_for_location(&location));
            return Ok(GoogleMediaEndpoint::Vertex {
                base_url,
                project_id,
                location,
                bearer_token,
            });
        }
    }

    // 3. Gemini API (AI Studio)
    if let Some(key) = env_nonempty("GEMINI_API_KEY")
        .or_else(|| env_nonempty("GOOGLE_GENERATIVE_AI_API_KEY"))
        .or_else(|| env_nonempty("PRIMECORTEX_GEMINI_API_KEY"))
    {
        let base_url = env_nonempty("PRIMECORTEX_MEDIA_GEMINI_BASE")
            .or_else(|| env_nonempty("GEMINI_BASE_URL"))
            .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".to_owned());
        return Ok(GoogleMediaEndpoint::GeminiApi {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: key,
        });
    }

    if let Some((api_key, base_url)) = saved_provider("google") {
        return Ok(GoogleMediaEndpoint::GeminiApi {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
        });
    }

    Err(PrimeCortexError::Unsupported(
        "Google media backend not configured: set GOOGLE_APPLICATION_CREDENTIALS + GOOGLE_CLOUD_PROJECT (Vertex AI) or GEMINI_API_KEY (Gemini API)".into(),
    ))
}

/// Resolve Azure AI Foundry or OpenAI media credentials from environment.
pub fn resolve_azure_or_openai_media() -> Result<AzureMediaEndpoint> {
    if let Some(endpoint) = env_nonempty("PRIMECORTEX_MEDIA_AZURE_BASE")
        .or_else(|| env_nonempty("AZURE_AI_FOUNDRY_ENDPOINT"))
        .or_else(|| env_nonempty("AZURE_OPENAI_ENDPOINT"))
    {
        let (key, is_bearer) = if let Some(tok) = env_nonempty("AZURE_FOUNDRY_ENTRA_TOKEN") {
            (tok, true)
        } else if let Some(k) = env_nonempty("AZURE_AI_FOUNDRY_API_KEY")
            .or_else(|| env_nonempty("AZURE_OPENAI_API_KEY"))
        {
            let bearer = k.starts_with("eyJ") || k.starts_with("Bearer ");
            (
                k.strip_prefix("Bearer ").unwrap_or(&k).trim().to_owned(),
                bearer,
            )
        } else {
            return Err(PrimeCortexError::Unsupported(
                "Azure media key missing: set AZURE_AI_FOUNDRY_API_KEY or AZURE_FOUNDRY_ENTRA_TOKEN".into(),
            ));
        };
        let ver = env_nonempty("AZURE_OPENAI_API_VERSION")
            .unwrap_or_else(|| DEFAULT_AZURE_API_VERSION.to_owned());
        return Ok(AzureMediaEndpoint {
            base_url: endpoint.trim_end_matches('/').to_owned(),
            api_key: key,
            is_bearer,
            api_version: ver,
            is_azure: true,
        });
    }
    if let Some(key) = env_nonempty("OPENAI_API_KEY")
        .or_else(|| env_nonempty("PRIMECORTEX_IMAGE_API_KEY"))
        .or_else(|| env_nonempty("PRIMECORTEX_AUDIO_API_KEY"))
    {
        let base_url = env_nonempty("OPENAI_BASE_URL")
            .or_else(|| env_nonempty("PRIMECORTEX_IMAGE_BASE_URL"))
            .or_else(|| env_nonempty("PRIMECORTEX_AUDIO_BASE_URL"))
            .unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
        return Ok(AzureMediaEndpoint {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key: key,
            is_bearer: true,
            api_version: String::new(),
            is_azure: false,
        });
    }
    if let Some((api_key, base_url)) = saved_provider("openai") {
        return Ok(AzureMediaEndpoint {
            base_url: base_url.trim_end_matches('/').to_owned(),
            api_key,
            is_bearer: true,
            api_version: String::new(),
            is_azure: false,
        });
    }
    Err(PrimeCortexError::Unsupported(
        "Azure AI Foundry / OpenAI media backend not configured".into(),
    ))
}

fn http_client(timeout_secs: u64) -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .map_err(|e| PrimeCortexError::Tool(format!("media HTTP client build failed: {e}")))
}

fn google_generate_url(ep: &GoogleMediaEndpoint, model: &str) -> String {
    let short = model
        .trim()
        .strip_prefix("publishers/google/models/")
        .or_else(|| model.trim().strip_prefix("google/"))
        .or_else(|| model.trim().strip_prefix("models/"))
        .unwrap_or_else(|| model.trim());
    match ep {
        GoogleMediaEndpoint::Vertex {
            base_url,
            project_id,
            location,
            ..
        } => format!(
            "{base_url}/{DEFAULT_VERTEX_API_VERSION}/projects/{project_id}/locations/{location}/publishers/google/models/{short}:generateContent"
        ),
        GoogleMediaEndpoint::GeminiApi { base_url, .. } => {
            format!("{base_url}/models/{short}:generateContent")
        }
    }
}

async fn post_google_json(
    client: &Client,
    ep: &GoogleMediaEndpoint,
    url: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value> {
    let mut req = client.post(url).json(body);
    match ep {
        GoogleMediaEndpoint::Vertex { bearer_token, .. } => {
            req = req.bearer_auth(bearer_token);
        }
        GoogleMediaEndpoint::GeminiApi { api_key, .. } => {
            req = req.header("x-goog-api-key", api_key);
        }
    }
    let resp = req
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("Google media request failed: {e}")))?;
    let status = resp.status();
    let txt = String::from_utf8_lossy(
        &read_body_capped(resp, MAX_MEDIA_JSON_BYTES, "Google media").await?,
    )
    .into_owned();
    if !status.is_success() {
        return Err(PrimeCortexError::Tool(format!(
            "Google media HTTP {}: {}",
            status.as_u16(),
            txt.chars().take(400).collect::<String>()
        )));
    }
    serde_json::from_str(&txt)
        .map_err(|e| PrimeCortexError::Tool(format!("Google media JSON parse: {e}")))
}

/// Extract the first `inlineData` binary payload `(mime_type, raw_bytes)` from a Gemini `generateContent` response.
fn extract_inline_media(resp: &serde_json::Value) -> Option<(String, Vec<u8>)> {
    let candidates = resp.get("candidates").and_then(|v| v.as_array())?;
    for cand in candidates {
        let Some(parts) = cand.pointer("/content/parts").and_then(|v| v.as_array()) else {
            continue;
        };
        for p in parts {
            if let Some(inline) = p.get("inlineData").or_else(|| p.get("inline_data"))
                && let Some(b64) = inline.get("data").and_then(|v| v.as_str())
                && !b64.is_empty()
                && let Ok(bytes) = decode_base64_std_pub(b64)
            {
                let mime = inline
                    .get("mimeType")
                    .or_else(|| inline.get("mime_type"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                return Some((mime, bytes));
            }
        }
    }
    None
}

/// Read one workspace media file into RAM with the inline-media
/// size cap checked by metadata first (TOOLS-8).
fn read_media_file_capped(abs: &Path, display: &str) -> Result<Vec<u8>> {
    let meta = std::fs::metadata(abs)
        .map_err(|e| PrimeCortexError::Tool(format!("read {display}: {e}")))?;
    if meta.len() > MAX_INLINE_MEDIA_FILE_BYTES {
        return Err(PrimeCortexError::InvalidInput(format!(
            "{display}: file is {} bytes, over the {MAX_INLINE_MEDIA_FILE_BYTES}-byte cap; \
             refusing to read it into memory",
            meta.len()
        )));
    }
    std::fs::read(abs).map_err(|e| PrimeCortexError::Tool(format!("read {display}: {e}")))
}

fn load_inline_part(cwd: &str, rel: &str) -> Result<serde_json::Value> {
    let abs = resolve_confined(cwd, rel)?;
    let bytes = read_media_file_capped(&abs, &format!("reference media {rel}"))?;
    let mime = mime_from_filename(&abs.to_string_lossy());
    Ok(serde_json::json!({
        "inlineData": {
            "mimeType": mime,
            "data": base64_encode(&bytes),
        }
    }))
}

fn load_reference_parts(
    cwd: &str,
    args: &serde_json::Value,
    max_refs: usize,
) -> Result<Vec<serde_json::Value>> {
    let mut out = Vec::new();
    if let Some(arr) = args.get("reference_images").and_then(|v| v.as_array()) {
        if arr.len() > max_refs {
            return Err(PrimeCortexError::InvalidInput(format!(
                "too many reference_images ({}, max {max_refs})",
                arr.len()
            )));
        }
        for item in arr {
            if let Some(p) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(load_inline_part(cwd, p)?);
            }
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// 1. Video & Omni Tools (`video.generate`, `video.edit`, `video.extend`, `video.upscale`)
// ---------------------------------------------------------------------------

async fn run_veo_long_running(
    client: &Client,
    ep: &GoogleMediaEndpoint,
    model: &str,
    prompt: &str,
    image_part: Option<&serde_json::Value>,
    aspect_ratio: Option<&str>,
    duration_secs: Option<u64>,
) -> Result<(String, Vec<u8>)> {
    let (predict_url, fetch_op_url, bearer_opt, api_key_opt) = match ep {
        GoogleMediaEndpoint::Vertex {
            base_url,
            project_id,
            location,
            bearer_token,
        } => {
            let short = model
                .strip_prefix("publishers/google/models/")
                .unwrap_or(model);
            let p_url = format!(
                "{base_url}/{DEFAULT_VERTEX_API_VERSION}/projects/{project_id}/locations/{location}/publishers/google/models/{short}:predictLongRunning"
            );
            let f_url = format!(
                "{base_url}/{DEFAULT_VERTEX_API_VERSION}/projects/{project_id}/locations/{location}/publishers/google/models/{short}:fetchPredictOperation"
            );
            (p_url, Some(f_url), Some(bearer_token.as_str()), None)
        }
        GoogleMediaEndpoint::GeminiApi { base_url, api_key } => {
            let p_url = format!("{base_url}/models/{model}:predictLongRunning");
            (p_url, None, None, Some(api_key.as_str()))
        }
    };

    let mut instance = serde_json::json!({ "prompt": prompt });
    if let Some(img) = image_part
        && let Some(inline) = img.get("inlineData")
    {
        instance["image"] = serde_json::json!({
            "bytesBase64Encoded": inline["data"],
            "mimeType": inline["mimeType"],
        });
    }
    let mut params = serde_json::Map::new();
    if let Some(ar) = aspect_ratio {
        params.insert("aspectRatio".into(), serde_json::json!(ar));
    }
    if let Some(dur) = duration_secs {
        params.insert(
            "durationSeconds".into(),
            serde_json::json!(dur.clamp(4, 15)),
        );
    }
    params.insert("sampleCount".into(), serde_json::json!(1));

    let body = serde_json::json!({
        "instances": [instance],
        "parameters": serde_json::Value::Object(params),
    });
    let op_resp = post_google_json(client, ep, &predict_url, &body).await?;
    let op_name = op_resp
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            PrimeCortexError::Tool("Veo predictLongRunning missing operation name".into())
        })?
        .to_owned();

    // Poll operation until done (fast poll for local mock tests, bounded for real cloud jobs).
    let poll_interval_ms: u64 = env_nonempty("PRIMECORTEX_MEDIA_POLL_MS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(2000)
        .clamp(10, 10_000);

    for _ in 0..90 {
        let status_json = if let Some(ref f_url) = fetch_op_url {
            post_google_json(
                client,
                ep,
                f_url,
                &serde_json::json!({ "operationName": op_name }),
            )
            .await?
        } else {
            let base = match ep {
                GoogleMediaEndpoint::GeminiApi { base_url, .. } => base_url.as_str(),
                GoogleMediaEndpoint::Vertex { base_url, .. } => base_url.as_str(),
            };
            let poll_url = format!("{base}/{op_name}");
            let mut req = client.get(&poll_url);
            if let Some(b) = bearer_opt {
                req = req.bearer_auth(b);
            }
            if let Some(k) = api_key_opt {
                req = req.header("x-goog-api-key", k);
            }
            let r = req
                .send()
                .await
                .map_err(|e| PrimeCortexError::Tool(format!("Veo poll failed: {e}")))?;
            let poll_body = read_body_capped(r, MAX_MEDIA_JSON_BYTES, "Veo poll").await?;
            serde_json::from_slice::<serde_json::Value>(&poll_body)
                .map_err(|e| PrimeCortexError::Tool(format!("Veo poll JSON: {e}")))?
        };

        if status_json.get("done").and_then(|v| v.as_bool()) == Some(true) {
            if let Some(err) = status_json.get("error") {
                return Err(PrimeCortexError::Tool(format!(
                    "Veo operation error: {err}"
                )));
            }
            let video_b64 = status_json
                .pointer("/response/videos/0/bytesBase64Encoded")
                .or_else(|| {
                    status_json.pointer(
                        "/response/generateVideoResponse/generatedSamples/0/video/bytesBase64Encoded",
                    )
                })
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    PrimeCortexError::Tool("Veo completed without bytesBase64Encoded video".into())
                })?;
            let mime = status_json
                .pointer("/response/videos/0/mimeType")
                .and_then(|v| v.as_str())
                .unwrap_or("video/mp4")
                .to_owned();
            let bytes = decode_base64_std_pub(video_b64)?;
            return Ok((mime, bytes));
        }
        tokio::time::sleep(Duration::from_millis(poll_interval_ms)).await;
    }

    Err(PrimeCortexError::Tool(
        "Veo video generation timed out waiting for operation completion".into(),
    ))
}

/// `video.generate` — Google `gemini-omni-1.2-flash` (with synced audio up to 15s, 360p..4K, up to 6 ref images)
/// and Veo 3.1 (`predictLongRunning` + polling).
pub struct VideoGenerateTool;

#[async_trait]
impl Tool for VideoGenerateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "video.generate".to_owned(),
            description: "Generate video with synchronized audio via Google `gemini-omni-1.2-flash` \
                (up to 15s, 360p/720p/1080p/4K, up to 6 reference images for subject consistency) \
                or Google Veo 3.1 (`veo-3.1-lite-generate-001`, fast, full) over Vertex AI or Gemini API."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Video prompt (scene, motion, audio/dialogue)." },
                    "model": { "type": "string", "description": "Model ID (default: gemini-omni-1.2-flash; or veo-3.1-lite-generate-001 / veo-3.1-fast-generate-001 / veo-3.1-generate-001)." },
                    "resolution": { "type": "string", "enum": ["360p", "720p", "1080p", "4K"], "description": "Output resolution (default 720p)." },
                    "duration_secs": { "type": "integer", "description": "Target duration in seconds (1..=15)." },
                    "aspect_ratio": { "type": "string", "description": "Aspect ratio, e.g. 16:9, 9:16, 1:1." },
                    "reference_images": { "type": "array", "items": { "type": "string" }, "description": "Up to 6 workspace image paths for object/character consistency or image-to-video." },
                    "backend": { "type": "string", "enum": ["vertex", "gemini_api"] },
                    "output_path": { "type": "string", "description": "Optional workspace path to also write a copy." }
                },
                "required": ["prompt"]
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let prompt = required_string(&arguments, "prompt")?;
        let mcfg = load_runtime_media_config();
        let model = resolve_media_model(
            optional_string(&arguments, "model")?.as_deref(),
            "PRIMECORTEX_VIDEO_MODEL",
            mcfg.video_model.as_deref(),
            "gemini-omni-1.2-flash",
        );
        let resolution =
            optional_string(&arguments, "resolution")?.unwrap_or_else(|| "720p".to_owned());
        let aspect_ratio = optional_string(&arguments, "aspect_ratio")?;
        let duration = arguments
            .get("duration_secs")
            .and_then(|v| v.as_u64())
            .map(|d| d.clamp(1, 15));
        let backend = optional_string(&arguments, "backend")?;
        let out_copy = optional_string(&arguments, "output_path")?;
        let ref_parts = load_reference_parts(&ctx.cwd, &arguments, 6)?;

        let ep = resolve_google_media(backend.as_deref(), None).await?;
        let client = http_client(300)?;

        let (mime, bytes) = if model.to_ascii_lowercase().starts_with("veo-") {
            run_veo_long_running(
                &client,
                &ep,
                &model,
                &prompt,
                ref_parts.first(),
                aspect_ratio.as_deref(),
                duration,
            )
            .await?
        } else {
            let mut parts = vec![serde_json::json!({ "text": prompt })];
            parts.extend(ref_parts);
            let mut video_cfg = serde_json::json!({
                "resolution": resolution,
                "generateAudio": true,
            });
            if let Some(d) = duration {
                video_cfg["durationSeconds"] = serde_json::json!(d);
            }
            if let Some(ar) = aspect_ratio {
                video_cfg["aspectRatio"] = serde_json::json!(ar);
            }
            let body = serde_json::json!({
                "contents": [{ "role": "user", "parts": parts }],
                "generationConfig": {
                    "responseModalities": ["VIDEO", "AUDIO"],
                    "videoConfig": video_cfg,
                }
            });
            let url = google_generate_url(&ep, &model);
            let resp = post_google_json(&client, &ep, &url, &body).await?;
            extract_inline_media(&resp).ok_or_else(|| {
                PrimeCortexError::Tool(
                    "video.generate: response contained no inline video data".into(),
                )
            })?
        };

        let (saved_path, artifact_url) =
            save_media_artifact(ctx, ext_from_mime(&mime), &bytes, out_copy.as_deref())?;
        Ok(ToolOutput::ok(serde_json::json!({
            "artifact_url": artifact_url,
            "path": saved_path.to_string_lossy(),
            "mime_type": mime,
            "bytes": bytes.len(),
            "model": model,
            "resolution": resolution,
            "prompt": prompt,
            "media_kind": "video",
        })))
    }
}

/// `video.edit` — Multi-turn conversational video editing via `gemini-omni-1.2-flash`.
pub struct VideoEditTool;

#[async_trait]
impl Tool for VideoEditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "video.edit".to_owned(),
            description: "Multi-turn conversational video editing via Google `gemini-omni-1.2-flash` \
                (edit lighting, objects, camera, or audio of an existing video with up to 6 reference images)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "Workspace path to the source video." },
                    "prompt": { "type": "string", "description": "Edit instruction for this conversational turn." },
                    "model": { "type": "string", "description": "Model ID (default: gemini-omni-1.2-flash)." },
                    "reference_images": { "type": "array", "items": { "type": "string" }, "description": "Up to 6 reference images." },
                    "resolution": { "type": "string", "enum": ["360p", "720p", "1080p", "4K"] },
                    "backend": { "type": "string", "enum": ["vertex", "gemini_api"] },
                    "output_path": { "type": "string" }
                },
                "required": ["video_path", "prompt"]
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let video_path = required_string(&arguments, "video_path")?;
        let prompt = required_string(&arguments, "prompt")?;
        let mcfg = load_runtime_media_config();
        let model = resolve_media_model(
            optional_string(&arguments, "model")?.as_deref(),
            "PRIMECORTEX_VIDEO_MODEL",
            mcfg.video_model.as_deref(),
            "gemini-omni-1.2-flash",
        );
        let resolution =
            optional_string(&arguments, "resolution")?.unwrap_or_else(|| "720p".to_owned());
        let backend = optional_string(&arguments, "backend")?;
        let out_copy = optional_string(&arguments, "output_path")?;

        let mut parts = vec![
            load_inline_part(&ctx.cwd, &video_path)?,
            serde_json::json!({ "text": prompt }),
        ];
        parts.extend(load_reference_parts(&ctx.cwd, &arguments, 6)?);

        let ep = resolve_google_media(backend.as_deref(), None).await?;
        let client = http_client(300)?;
        let body = serde_json::json!({
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": {
                "responseModalities": ["VIDEO", "AUDIO"],
                "videoConfig": {
                    "mode": "edit",
                    "resolution": resolution,
                    "generateAudio": true,
                }
            }
        });
        let resp = post_google_json(&client, &ep, &google_generate_url(&ep, &model), &body).await?;
        let (mime, bytes) = extract_inline_media(&resp).ok_or_else(|| {
            PrimeCortexError::Tool("video.edit: response contained no inline video data".into())
        })?;
        let (saved_path, artifact_url) =
            save_media_artifact(ctx, ext_from_mime(&mime), &bytes, out_copy.as_deref())?;
        Ok(ToolOutput::ok(serde_json::json!({
            "artifact_url": artifact_url,
            "path": saved_path.to_string_lossy(),
            "mime_type": mime,
            "bytes": bytes.len(),
            "model": model,
            "prompt": prompt,
            "media_kind": "video",
        })))
    }
}

/// `video.extend` — Extend a video by 3–10s per turn (up to 30s) or interpolate between first & last frames.
pub struct VideoExtendTool;

#[async_trait]
impl Tool for VideoExtendTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "video.extend".to_owned(),
            description: "Extend a video by 3–10 seconds per turn (up to 30s total) or perform \
                first-/last-frame interpolation using Google `gemini-omni-1.2-flash`."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "Optional source video path to extend." },
                    "first_frame": { "type": "string", "description": "Optional first-frame image path for frame interpolation." },
                    "last_frame": { "type": "string", "description": "Optional last-frame image path for frame interpolation." },
                    "prompt": { "type": "string", "description": "Continuation or interpolation motion prompt." },
                    "extend_secs": { "type": "integer", "description": "Seconds to extend (3..=10, default 5)." },
                    "model": { "type": "string", "description": "Model ID (default: gemini-omni-1.2-flash)." },
                    "backend": { "type": "string", "enum": ["vertex", "gemini_api"] },
                    "output_path": { "type": "string" }
                },
                "required": ["prompt"]
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let prompt = required_string(&arguments, "prompt")?;
        let mcfg = load_runtime_media_config();
        let model = resolve_media_model(
            optional_string(&arguments, "model")?.as_deref(),
            "PRIMECORTEX_VIDEO_MODEL",
            mcfg.video_model.as_deref(),
            "gemini-omni-1.2-flash",
        );
        let extend_secs = arguments
            .get("extend_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(5)
            .clamp(3, 10);
        let backend = optional_string(&arguments, "backend")?;
        let out_copy = optional_string(&arguments, "output_path")?;

        let mut parts = Vec::new();
        if let Some(vp) = optional_string(&arguments, "video_path")? {
            parts.push(load_inline_part(&ctx.cwd, &vp)?);
        }
        if let Some(ff) = optional_string(&arguments, "first_frame")? {
            parts.push(load_inline_part(&ctx.cwd, &ff)?);
        }
        if let Some(lf) = optional_string(&arguments, "last_frame")? {
            parts.push(load_inline_part(&ctx.cwd, &lf)?);
        }
        if parts.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "video.extend requires `video_path` or `first_frame`/`last_frame`".into(),
            ));
        }
        parts.push(serde_json::json!({ "text": prompt }));

        let ep = resolve_google_media(backend.as_deref(), None).await?;
        let client = http_client(300)?;
        let body = serde_json::json!({
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": {
                "responseModalities": ["VIDEO", "AUDIO"],
                "videoConfig": {
                    "mode": "extend",
                    "durationSeconds": extend_secs,
                    "generateAudio": true,
                }
            }
        });
        let resp = post_google_json(&client, &ep, &google_generate_url(&ep, &model), &body).await?;
        let (mime, bytes) = extract_inline_media(&resp).ok_or_else(|| {
            PrimeCortexError::Tool("video.extend: response contained no inline video data".into())
        })?;
        let (saved_path, artifact_url) =
            save_media_artifact(ctx, ext_from_mime(&mime), &bytes, out_copy.as_deref())?;
        Ok(ToolOutput::ok(serde_json::json!({
            "artifact_url": artifact_url,
            "path": saved_path.to_string_lossy(),
            "mime_type": mime,
            "bytes": bytes.len(),
            "model": model,
            "extend_secs": extend_secs,
            "prompt": prompt,
            "media_kind": "video",
        })))
    }
}

/// `video.upscale` — Standalone video upscaling (720p / 1080p / 4K) via `gemini-omni-1.2-flash`.
pub struct VideoUpscaleTool;

#[async_trait]
impl Tool for VideoUpscaleTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "video.upscale".to_owned(),
            description: "Standalone video upscaling to 720p, 1080p, or 4K via Google `gemini-omni-1.2-flash`."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "video_path": { "type": "string", "description": "Workspace path to the video to upscale." },
                    "target_resolution": { "type": "string", "enum": ["720p", "1080p", "4K"], "description": "Target output resolution (default 4K)." },
                    "model": { "type": "string", "description": "Model ID (default: gemini-omni-1.2-flash)." },
                    "backend": { "type": "string", "enum": ["vertex", "gemini_api"] },
                    "output_path": { "type": "string" }
                },
                "required": ["video_path"]
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let video_path = required_string(&arguments, "video_path")?;
        let target =
            optional_string(&arguments, "target_resolution")?.unwrap_or_else(|| "4K".to_owned());
        let mcfg = load_runtime_media_config();
        let model = resolve_media_model(
            optional_string(&arguments, "model")?.as_deref(),
            "PRIMECORTEX_VIDEO_MODEL",
            mcfg.video_model.as_deref(),
            "gemini-omni-1.2-flash",
        );
        let backend = optional_string(&arguments, "backend")?;
        let out_copy = optional_string(&arguments, "output_path")?;

        let parts = vec![
            load_inline_part(&ctx.cwd, &video_path)?,
            serde_json::json!({ "text": format!("Upscale this video cleanly to {target} preserving motion and audio.") }),
        ];
        let ep = resolve_google_media(backend.as_deref(), None).await?;
        let client = http_client(300)?;
        let body = serde_json::json!({
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": {
                "responseModalities": ["VIDEO", "AUDIO"],
                "videoConfig": {
                    "mode": "upscale",
                    "resolution": target,
                }
            }
        });
        let resp = post_google_json(&client, &ep, &google_generate_url(&ep, &model), &body).await?;
        let (mime, bytes) = extract_inline_media(&resp).ok_or_else(|| {
            PrimeCortexError::Tool("video.upscale: response contained no inline video data".into())
        })?;
        let (saved_path, artifact_url) =
            save_media_artifact(ctx, ext_from_mime(&mime), &bytes, out_copy.as_deref())?;
        Ok(ToolOutput::ok(serde_json::json!({
            "artifact_url": artifact_url,
            "path": saved_path.to_string_lossy(),
            "mime_type": mime,
            "bytes": bytes.len(),
            "model": model,
            "target_resolution": target,
            "media_kind": "video",
        })))
    }
}

// ---------------------------------------------------------------------------
// 2. Cloud Image Generation & Editing (`image.generate` cloud + `image.edit`)
// ---------------------------------------------------------------------------

/// Execute cloud image generation/editing on Google (`gemini-nano-banana-3` et al.) or Azure AI Foundry / OpenAI.
pub async fn run_cloud_image(
    ctx: &ToolContext,
    arguments: &serde_json::Value,
    is_edit: bool,
) -> Result<ToolOutput> {
    let prompt = required_string(arguments, "prompt")?;
    let backend_pref = optional_string(arguments, "backend")?;
    let is_az_pref = backend_pref
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case("azure") || b.eq_ignore_ascii_case("openai"));
    let mcfg = load_runtime_media_config();
    let explicit_model = optional_string(arguments, "model")?;
    let model = if is_az_pref {
        resolve_media_model(
            explicit_model.as_deref(),
            "PRIMECORTEX_AZURE_IMAGE_MODEL",
            mcfg.azure_image_model.as_deref(),
            "gpt-image-1",
        )
    } else {
        resolve_media_model(
            explicit_model.as_deref(),
            "PRIMECORTEX_IMAGE_MODEL",
            mcfg.image_model.as_deref(),
            "gemini-nano-banana-3",
        )
    };
    let resolution = optional_string(arguments, "resolution")?.unwrap_or_else(|| "2K".to_owned());
    let aspect_ratio = optional_string(arguments, "aspect_ratio")?;
    let transparent = arguments
        .get("transparent_background")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let upscale = arguments
        .get("upscale")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let out_copy =
        optional_string(arguments, "output_path")?.or(optional_string(arguments, "path")?);

    let use_azure = is_az_pref
        || model.to_ascii_lowercase().starts_with("gpt-image")
        || model.to_ascii_lowercase().starts_with("dall-e");

    let client = http_client(180)?;
    let (mime, bytes, used_backend) = if use_azure {
        let az = resolve_azure_or_openai_media()?;
        let url = if az.is_azure {
            let route = if is_edit {
                "images/edits"
            } else {
                "images/generations"
            };
            format!(
                "{}/openai/deployments/{model}/{route}?api-version={}",
                az.base_url, az.api_version
            )
        } else {
            let route = if is_edit {
                "images/edits"
            } else {
                "images/generations"
            };
            format!("{}/{route}", az.base_url)
        };
        let mut body = serde_json::json!({
            "model": model,
            "prompt": prompt,
            "n": 1,
            "response_format": "b64_json",
        });
        if transparent {
            body["background"] = serde_json::json!("transparent");
        }
        if let Some(src) = optional_string(arguments, "image_path")? {
            let abs = resolve_confined(&ctx.cwd, &src)?;
            let raw = read_media_file_capped(&abs, &format!("image_path {src}"))?;
            body["image"] = serde_json::json!(base64_encode(&raw));
        }
        let mut req = client.post(&url).json(&body);
        if az.is_bearer {
            req = req.bearer_auth(&az.api_key);
        } else {
            req = req.header("api-key", &az.api_key);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| PrimeCortexError::Tool(format!("Azure/OpenAI image request: {e}")))?;
        let status = resp.status();
        let txt = String::from_utf8_lossy(
            &read_body_capped(resp, MAX_MEDIA_JSON_BYTES, "Azure/OpenAI image").await?,
        )
        .into_owned();
        if !status.is_success() {
            return Err(PrimeCortexError::Tool(format!(
                "Azure/OpenAI image HTTP {}: {}",
                status.as_u16(),
                txt.chars().take(400).collect::<String>()
            )));
        }
        let v: serde_json::Value = serde_json::from_str(&txt)
            .map_err(|e| PrimeCortexError::Tool(format!("Azure/OpenAI image JSON: {e}")))?;
        let b64 = v
            .pointer("/data/0/b64_json")
            .and_then(|x| x.as_str())
            .ok_or_else(|| {
                PrimeCortexError::Tool("image response missing data[0].b64_json".into())
            })?;
        (
            "image/png".to_owned(),
            decode_base64_std_pub(b64)?,
            if az.is_azure {
                "azure_foundry"
            } else {
                "openai"
            },
        )
    } else {
        let ep = resolve_google_media(backend_pref.as_deref(), None).await?;
        let mut parts = Vec::new();
        if let Some(src) = optional_string(arguments, "image_path")? {
            parts.push(load_inline_part(&ctx.cwd, &src)?);
        }
        if let Some(mask) = optional_string(arguments, "mask_path")? {
            parts.push(load_inline_part(&ctx.cwd, &mask)?);
        }
        parts.extend(load_reference_parts(&ctx.cwd, arguments, 14)?);
        parts.push(serde_json::json!({ "text": prompt }));

        let mut img_cfg = serde_json::json!({
            "imageSize": resolution,
        });
        if let Some(ar) = aspect_ratio {
            img_cfg["aspectRatio"] = serde_json::json!(ar);
        }
        if transparent {
            img_cfg["outputMimeType"] = serde_json::json!("image/png");
            img_cfg["transparentBackground"] = serde_json::json!(true);
        }
        if upscale {
            img_cfg["upscale"] = serde_json::json!(true);
        }
        let body = serde_json::json!({
            "contents": [{ "role": "user", "parts": parts }],
            "generationConfig": {
                "responseModalities": ["IMAGE"],
                "imageConfig": img_cfg,
            }
        });
        let resp = post_google_json(&client, &ep, &google_generate_url(&ep, &model), &body).await?;
        let (mime, bytes) = extract_inline_media(&resp).ok_or_else(|| {
            PrimeCortexError::Tool("Google image generation returned no inline image data".into())
        })?;
        let b_name = match ep {
            GoogleMediaEndpoint::Vertex { .. } => "google_vertex",
            GoogleMediaEndpoint::GeminiApi { .. } => "gemini_api",
        };
        (mime, bytes, b_name)
    };

    let (saved_path, artifact_url) =
        save_media_artifact(ctx, ext_from_mime(&mime), &bytes, out_copy.as_deref())?;
    Ok(ToolOutput::ok(serde_json::json!({
        "artifact_url": artifact_url,
        "path": saved_path.to_string_lossy(),
        "mime_type": mime,
        "bytes": bytes.len(),
        "model": model,
        "backend": used_backend,
        "resolution": resolution,
        "transparent_background": transparent,
        "prompt": prompt,
        "media_kind": "image",
    })))
}

/// `image.edit` — High-res image editing / inpainting / RGBA transparency / upscaling
/// via `gemini-nano-banana-3` (up to 14 reference images) or Azure AI Foundry / OpenAI.
pub struct ImageEditTool;

#[async_trait]
impl Tool for ImageEditTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "image.edit".to_owned(),
            description: "Edit, inpaint, restyle, or upscale images using Google `gemini-nano-banana-3` \
                (1K/2K/4K/8K, custom aspect ratios, up to 14 reference images, native RGBA transparency) \
                or Azure AI Foundry / OpenAI Image."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Edit / inpainting instruction." },
                    "image_path": { "type": "string", "description": "Workspace path to the primary image to edit." },
                    "mask_path": { "type": "string", "description": "Optional mask image path for inpainting." },
                    "reference_images": { "type": "array", "items": { "type": "string" }, "description": "Up to 14 reference image paths." },
                    "model": { "type": "string", "description": "Model ID (default: gemini-nano-banana-3; or gpt-image-1)." },
                    "resolution": { "type": "string", "enum": ["1K", "2K", "4K", "8K"] },
                    "aspect_ratio": { "type": "string" },
                    "transparent_background": { "type": "boolean" },
                    "upscale": { "type": "boolean" },
                    "backend": { "type": "string", "enum": ["vertex", "gemini_api", "azure", "openai"] },
                    "output_path": { "type": "string" }
                },
                "required": ["prompt"]
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        run_cloud_image(ctx, &arguments, true).await
    }
}

// ---------------------------------------------------------------------------
// 3. Music & Audio (`music.generate` via Vertex AI Lyria 3 / Lyria 002)
// ---------------------------------------------------------------------------

/// `music.generate` — Vertex AI Lyria (`lyria-3-pro-preview`, `lyria-3-clip-preview`, `lyria-002`).
pub struct MusicGenerateTool;

#[async_trait]
impl Tool for MusicGenerateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "music.generate".to_owned(),
            description: "Generate music via Google Vertex AI Lyria (`lyria-3-pro-preview` up to ~3 min with vocals/lyrics, \
                `lyria-3-clip-preview` 30s, or `lyria-002` instrumental 48 kHz WAV)."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Musical style, mood, tempo, and instrumentation." },
                    "lyrics": { "type": "string", "description": "Optional vocal lyrics (supported on lyria-3-pro-preview / lyria-3-clip-preview)." },
                    "negative_prompt": { "type": "string", "description": "Elements to exclude from the track." },
                    "model": { "type": "string", "description": "Model ID (default: lyria-3-pro-preview; or lyria-3-clip-preview, lyria-002)." },
                    "seed": { "type": "integer", "description": "Optional deterministic seed." },
                    "output_path": { "type": "string" }
                },
                "required": ["prompt"]
            }),
            requires_approval: true,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let prompt = required_string(&arguments, "prompt")?;
        let mcfg = load_runtime_media_config();
        let model = resolve_media_model(
            optional_string(&arguments, "model")?.as_deref(),
            "PRIMECORTEX_MUSIC_MODEL",
            mcfg.music_model.as_deref(),
            "lyria-3-pro-preview",
        );
        let lyrics = optional_string(&arguments, "lyrics")?;
        let negative = optional_string(&arguments, "negative_prompt")?;
        let seed = arguments.get("seed").and_then(|v| v.as_u64());
        let out_copy = optional_string(&arguments, "output_path")?;

        let ep = resolve_google_media(Some("vertex"), None).await?;
        let client = http_client(240)?;

        let url = match &ep {
            GoogleMediaEndpoint::Vertex {
                base_url,
                project_id,
                location,
                ..
            } => format!(
                "{base_url}/{DEFAULT_VERTEX_API_VERSION}/projects/{project_id}/locations/{location}/publishers/google/models/{model}:predict"
            ),
            GoogleMediaEndpoint::GeminiApi { base_url, .. } => {
                format!("{base_url}/models/{model}:predict")
            }
        };

        let mut instance = serde_json::json!({ "prompt": prompt });
        if let Some(l) = lyrics {
            instance["lyrics"] = serde_json::json!(l);
        }
        if let Some(neg) = negative {
            instance["negative_prompt"] = serde_json::json!(neg);
        }
        if let Some(s) = seed {
            instance["seed"] = serde_json::json!(s);
        }
        let body = serde_json::json!({
            "instances": [instance],
            "parameters": { "sample_count": 1 }
        });
        let resp = post_google_json(&client, &ep, &url, &body).await?;
        let audio_b64 = resp
            .pointer("/predictions/0/bytesBase64Encoded")
            .or_else(|| resp.pointer("/predictions/0/audioContent"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                PrimeCortexError::Tool(
                    "music.generate: Lyria response missing audio payload".into(),
                )
            })?;
        let mime = resp
            .pointer("/predictions/0/mimeType")
            .and_then(|v| v.as_str())
            .unwrap_or("audio/wav")
            .to_owned();
        let bytes = decode_base64_std_pub(audio_b64)?;
        let (saved_path, artifact_url) =
            save_media_artifact(ctx, ext_from_mime(&mime), &bytes, out_copy.as_deref())?;

        Ok(ToolOutput::ok(serde_json::json!({
            "artifact_url": artifact_url,
            "path": saved_path.to_string_lossy(),
            "mime_type": mime,
            "bytes": bytes.len(),
            "model": model,
            "prompt": prompt,
            "media_kind": "audio",
        })))
    }
}

// ---------------------------------------------------------------------------
// 4. Cloud TTS & STT (`synthesize_cloud_tts`, `transcribe_cloud_stt`)
// ---------------------------------------------------------------------------

/// Synthesize speech via Google Vertex/Gemini TTS (`gemini-3.8-flash-tts`, ...) or Azure AI Foundry / OpenAI TTS.
/// Returns `(mime_type, audio_bytes, model_used, backend_used)`.
pub async fn synthesize_cloud_tts(
    text: &str,
    voice: Option<&str>,
    model: Option<&str>,
    preferred_backend: Option<&str>,
) -> Result<(String, Vec<u8>, String, &'static str)> {
    let want_azure = preferred_backend
        .is_some_and(|b| b.eq_ignore_ascii_case("azure") || b.eq_ignore_ascii_case("openai"));
    let client = http_client(120)?;

    // Try Google Vertex / Gemini TTS first unless Azure/OpenAI explicitly selected
    let mcfg = load_runtime_media_config();
    if !want_azure && let Ok(ep) = resolve_google_media(preferred_backend, None).await {
        let chosen_model = resolve_media_model(
            model,
            "PRIMECORTEX_TTS_MODEL",
            mcfg.tts_model.as_deref(),
            "gemini-3.8-flash-tts",
        );
        let chosen_voice = voice.unwrap_or("Puck");
        let body = serde_json::json!({
            "contents": [{ "role": "user", "parts": [{ "text": text }] }],
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "speechConfig": {
                    "voiceConfig": {
                        "prebuiltVoiceConfig": {
                            "voiceName": chosen_voice
                        }
                    }
                }
            }
        });
        let resp = post_google_json(
            &client,
            &ep,
            &google_generate_url(&ep, &chosen_model),
            &body,
        )
        .await?;
        let (mime, raw) = extract_inline_media(&resp).ok_or_else(|| {
            PrimeCortexError::Tool("Google TTS response contained no inline audio".into())
        })?;
        let (final_mime, final_bytes) = if mime.to_ascii_lowercase().contains("pcm") {
            ("audio/wav".to_owned(), pcm16_to_wav(&raw, 24_000, 1))
        } else {
            (mime, raw)
        };
        let b_name = match ep {
            GoogleMediaEndpoint::Vertex { .. } => "google_vertex",
            GoogleMediaEndpoint::GeminiApi { .. } => "gemini_api",
        };
        return Ok((final_mime, final_bytes, chosen_model, b_name));
    }

    // Azure AI Foundry / OpenAI TTS
    let az = resolve_azure_or_openai_media()?;
    let chosen_model = resolve_media_model(
        model,
        "PRIMECORTEX_AZURE_TTS_MODEL",
        mcfg.azure_tts_model.as_deref(),
        "gpt-4o-mini-tts",
    );
    let chosen_voice = voice.unwrap_or("alloy");
    let url = if az.is_azure {
        format!(
            "{}/openai/deployments/{chosen_model}/audio/speech?api-version={}",
            az.base_url, az.api_version
        )
    } else {
        format!("{}/audio/speech", az.base_url)
    };
    let mut req = client.post(&url).json(&serde_json::json!({
        "model": chosen_model,
        "input": text,
        "voice": chosen_voice,
        "response_format": "mp3",
    }));
    if az.is_bearer {
        req = req.bearer_auth(&az.api_key);
    } else {
        req = req.header("api-key", &az.api_key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("Azure/OpenAI TTS request: {e}")))?;
    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        let body = String::from_utf8_lossy(
            &read_body_capped(resp, MAX_MEDIA_ERROR_BYTES, "Azure/OpenAI TTS").await?,
        )
        .into_owned();
        return Err(PrimeCortexError::Tool(format!(
            "Azure/OpenAI TTS HTTP {code}: {}",
            body.chars().take(300).collect::<String>()
        )));
    }
    let bytes = read_body_capped(resp, MAX_MEDIA_BINARY_BYTES, "Azure/OpenAI TTS").await?;
    Ok((
        "audio/mpeg".to_owned(),
        bytes,
        chosen_model,
        if az.is_azure {
            "azure_foundry"
        } else {
            "openai"
        },
    ))
}

/// Transcribe audio bytes via Google Vertex/Gemini STT (`gemini-3.5-transcribe`, ...) or Azure AI Foundry / OpenAI Whisper.
/// Returns `(transcript_text, model_used, backend_used)`.
pub async fn transcribe_cloud_stt(
    audio_bytes: &[u8],
    mime_type: &str,
    model: Option<&str>,
    preferred_backend: Option<&str>,
) -> Result<(String, String, &'static str)> {
    let want_azure = preferred_backend
        .is_some_and(|b| b.eq_ignore_ascii_case("azure") || b.eq_ignore_ascii_case("openai"));
    let client = http_client(120)?;

    let mcfg = load_runtime_media_config();
    if !want_azure && let Ok(ep) = resolve_google_media(preferred_backend, None).await {
        let chosen_model = resolve_media_model(
            model,
            "PRIMECORTEX_STT_MODEL",
            mcfg.stt_model.as_deref(),
            "gemini-3.5-transcribe",
        );
        let body = serde_json::json!({
            "contents": [{
                "role": "user",
                "parts": [
                    { "inlineData": { "mimeType": mime_type, "data": base64_encode(audio_bytes) } },
                    { "text": "Transcribe this audio verbatim. Return only the transcript text without extra commentary." }
                ]
            }]
        });
        let resp = post_google_json(
            &client,
            &ep,
            &google_generate_url(&ep, &chosen_model),
            &body,
        )
        .await?;
        let text = resp
            .pointer("/candidates/0/content/parts")
            .and_then(|v| v.as_array())
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect::<String>()
            })
            .unwrap_or_default()
            .trim()
            .to_owned();
        let b_name = match ep {
            GoogleMediaEndpoint::Vertex { .. } => "google_vertex",
            GoogleMediaEndpoint::GeminiApi { .. } => "gemini_api",
        };
        return Ok((text, chosen_model, b_name));
    }

    // Azure AI Foundry / OpenAI Transcribe (JSON/multipart fallback via base64 JSON for pure-Rust without multipart feature)
    let az = resolve_azure_or_openai_media()?;
    let chosen_model = resolve_media_model(
        model,
        "PRIMECORTEX_AZURE_STT_MODEL",
        mcfg.azure_stt_model.as_deref(),
        "whisper-1",
    );
    let url = if az.is_azure {
        format!(
            "{}/openai/deployments/{chosen_model}/audio/transcriptions?api-version={}",
            az.base_url, az.api_version
        )
    } else {
        format!("{}/audio/transcriptions", az.base_url)
    };
    // Build standards-compliant RFC 7578 multipart/form-data body in pure Rust (zero extra crates).
    let boundary = format!("----PrimeCortexStt{}", uuid::Uuid::new_v4().simple());
    let ext = ext_from_mime(mime_type);
    let mut mp = Vec::with_capacity(audio_bytes.len() + 512);
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{chosen_model}\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.{ext}\"\r\nContent-Type: {mime_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(audio_bytes);
    mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mut req = client
        .post(&url)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(mp);
    if az.is_bearer {
        req = req.bearer_auth(&az.api_key);
    } else {
        req = req.header("api-key", &az.api_key);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("Azure/OpenAI STT request: {e}")))?;
    let status = resp.status();
    let txt = String::from_utf8_lossy(
        &read_body_capped(resp, MAX_MEDIA_JSON_BYTES, "Azure/OpenAI STT").await?,
    )
    .into_owned();
    if !status.is_success() {
        return Err(PrimeCortexError::Tool(format!(
            "Azure/OpenAI STT HTTP {}: {}",
            status.as_u16(),
            txt.chars().take(300).collect::<String>()
        )));
    }
    let transcript = serde_json::from_str::<serde_json::Value>(&txt)
        .ok()
        .and_then(|v| {
            v.get("text")
                .and_then(|t| t.as_str())
                .map(ToOwned::to_owned)
        })
        .unwrap_or(txt)
        .trim()
        .to_owned();
    Ok((
        transcript,
        chosen_model,
        if az.is_azure {
            "azure_foundry"
        } else {
            "openai"
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    static MEDIA_ENV_LOCK: Mutex<()> = Mutex::const_new(());

    #[test]
    fn artifact_segment_validator_blocks_path_traversal() {
        assert!(validate_artifact_segment("sess-123_abc").is_ok());
        assert!(validate_artifact_segment("clip.mp4").is_ok());
        assert!(validate_artifact_segment("..").is_err());
        assert!(validate_artifact_segment("../etc/passwd").is_err());
        assert!(validate_artifact_segment("a/b.png").is_err());
        assert!(validate_artifact_segment("a\\b.png").is_err());
        assert!(validate_artifact_segment("").is_err());
    }

    #[test]
    fn pcm16_to_wav_produces_valid_riff_header() {
        let wav = pcm16_to_wav(&[0u8; 480], 24_000, 1);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + 480);
    }

    #[tokio::test]
    async fn media_suite_exercises_omni_veo_nano_banana_lyria_tts_stt_and_azure_over_local_mock() {
        let _guard = MEDIA_ENV_LOCK.lock().await;
        let app = Router::new()
            // Gemini Omni 1.2 Flash + Nano Banana 3 + Google TTS + Google STT
            .route(
                "/v1beta1/projects/test-project/locations/global/publishers/google/models/{model_action}",
                post(|axum::extract::Path(ma): axum::extract::Path<String>, Json(body): Json<serde_json::Value>| async move {
                    if ma.ends_with(":predictLongRunning") {
                        return Json(serde_json::json!({ "name": "operations/veo-op-1" }));
                    }
                    if ma.ends_with(":fetchPredictOperation") {
                        return Json(serde_json::json!({
                            "done": true,
                            "response": {
                                "videos": [{
                                    "mimeType": "video/mp4",
                                    "bytesBase64Encoded": base64_encode(b"FAKE_VEO_MP4")
                                }]
                            }
                        }));
                    }
                    if ma.starts_with("lyria-") && ma.ends_with(":predict") {
                        return Json(serde_json::json!({
                            "predictions": [{
                                "mimeType": "audio/wav",
                                "bytesBase64Encoded": base64_encode(b"RIFF_LYRIA_WAV")
                            }]
                        }));
                    }
                    if ma.contains("transcribe") {
                        return Json(serde_json::json!({
                            "candidates": [{ "content": { "parts": [{ "text": "Hallo PrimeCortex" }] } }]
                        }));
                    }
                    if ma.contains("-tts") {
                        return Json(serde_json::json!({
                            "candidates": [{ "content": { "parts": [{ "inlineData": { "mimeType": "audio/pcm;rate=24000", "data": base64_encode(&[0u8; 64]) } }] } }]
                        }));
                    }
                    if ma.contains("nano-banana") {
                        assert_eq!(body["generationConfig"]["imageConfig"]["imageSize"], "4K");
                        return Json(serde_json::json!({
                            "candidates": [{ "content": { "parts": [{ "inlineData": { "mimeType": "image/png", "data": base64_encode(b"\x89PNGFAKE") } }] } }]
                        }));
                    }
                    // gemini-omni-1.2-flash video generate/edit/extend/upscale
                    Json(serde_json::json!({
                        "candidates": [{ "content": { "parts": [{ "inlineData": { "mimeType": "video/mp4", "data": base64_encode(b"FAKE_OMNI_MP4") } }] } }]
                    }))
                }),
            )
            // Azure AI Foundry Image + TTS + STT
            .route(
                "/openai/deployments/{dep}/images/generations",
                post(|| async {
                    Json(serde_json::json!({
                        "data": [{ "b64_json": base64_encode(b"\x89PNG_AZURE") }]
                    }))
                }),
            )
            .route(
                "/openai/deployments/{dep}/audio/speech",
                post(|| async { b"ID3_FAKE_MP3".to_vec() }),
            )
            .route(
                "/openai/deployments/{dep}/audio/transcriptions",
                post(|| async { Json(serde_json::json!({ "text": "Azure Whisper OK" })) }),
            )
            .route("/health", get(|| async { "ok" }));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = std::env::temp_dir().join(format!("pc-media-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        std::fs::write(tmp.join("src.mp4"), b"SOURCE_MP4").expect("write");
        std::fs::write(tmp.join("ref.png"), b"\x89PNGREF").expect("write");

        unsafe {
            std::env::set_var("PRIMECORTEX_MEDIA_VERTEX_BASE", format!("http://{addr}"));
            std::env::set_var("PRIMECORTEX_MEDIA_AZURE_BASE", format!("http://{addr}"));
            std::env::set_var("AZURE_AI_FOUNDRY_API_KEY", "test-az-key");
            std::env::set_var("PRIMECORTEX_MEDIA_POLL_MS", "15");
            std::env::set_var("GOOGLE_CLOUD_PROJECT", "test-project");
            std::env::set_var("GOOGLE_CLOUD_LOCATION", "global");
        }

        let ctx = ToolContext {
            cwd: tmp.to_string_lossy().into_owned(),
            session_id: "sess-media-1".into(),
        };

        // 1. gemini-omni-1.2-flash video.generate + edit + extend + upscale
        let v1 = VideoGenerateTool
            .run(
                &ctx,
                serde_json::json!({
                    "prompt": "A sunset timelapse",
                    "resolution": "1080p",
                    "duration_secs": 10,
                    "reference_images": ["ref.png"]
                }),
            )
            .await
            .expect("omni generate");
        assert!(!v1.is_error);
        assert!(
            v1.content["artifact_url"]
                .as_str()
                .expect("url")
                .ends_with(".mp4")
        );

        // 2. Veo 3.1 predictLongRunning + operation polling
        let v_veo = VideoGenerateTool
            .run(
                &ctx,
                serde_json::json!({
                    "prompt": "Ocean waves",
                    "model": "veo-3.1-lite-generate-001"
                }),
            )
            .await
            .expect("veo generate");
        assert_eq!(v_veo.content["model"], "veo-3.1-lite-generate-001");

        let v_edit = VideoEditTool
            .run(
                &ctx,
                serde_json::json!({ "video_path": "src.mp4", "prompt": "Add rain" }),
            )
            .await
            .expect("video edit");
        assert_eq!(v_edit.content["media_kind"], "video");

        let v_ext = VideoExtendTool
            .run(
                &ctx,
                serde_json::json!({ "video_path": "src.mp4", "prompt": "Continue pan", "extend_secs": 8 }),
            )
            .await
            .expect("video extend");
        assert_eq!(v_ext.content["extend_secs"], 8);

        let v_up = VideoUpscaleTool
            .run(
                &ctx,
                serde_json::json!({ "video_path": "src.mp4", "target_resolution": "4K" }),
            )
            .await
            .expect("video upscale");
        assert_eq!(v_up.content["target_resolution"], "4K");

        // 3. Nano Banana 3 image.edit (4K, RGBA transparency) + Azure gpt-image-1
        let img_g = ImageEditTool
            .run(
                &ctx,
                serde_json::json!({
                    "prompt": "Make background transparent",
                    "image_path": "ref.png",
                    "resolution": "4K",
                    "transparent_background": true
                }),
            )
            .await
            .expect("nano banana");
        assert_eq!(img_g.content["backend"], "google_vertex");
        assert_eq!(img_g.content["transparent_background"], true);

        let img_az = run_cloud_image(
            &ctx,
            &serde_json::json!({
                "prompt": "Minimalist icon",
                "model": "gpt-image-1",
                "backend": "azure"
            }),
            false,
        )
        .await
        .expect("azure image");
        assert_eq!(img_az.content["backend"], "azure_foundry");

        // 4. Lyria 3 music.generate
        let mus = MusicGenerateTool
            .run(
                &ctx,
                serde_json::json!({
                    "prompt": "Upbeat synthwave",
                    "lyrics": "Riding into the neon night"
                }),
            )
            .await
            .expect("lyria");
        assert_eq!(mus.content["media_kind"], "audio");

        // 5. Google TTS (PCM->WAV) + STT + Azure TTS + STT
        let (mime_g, wav_g, _, b_g) =
            synthesize_cloud_tts("Hallo Welt", Some("Kore"), None, Some("vertex"))
                .await
                .expect("google tts");
        assert_eq!(mime_g, "audio/wav");
        assert_eq!(&wav_g[0..4], b"RIFF");
        assert_eq!(b_g, "google_vertex");

        let (stt_g, _, _) = transcribe_cloud_stt(&wav_g, "audio/wav", None, Some("vertex"))
            .await
            .expect("google stt");
        assert_eq!(stt_g, "Hallo PrimeCortex");

        let (mime_az, mp3_az, _, b_az) =
            synthesize_cloud_tts("Hello Azure", Some("alloy"), None, Some("azure"))
                .await
                .expect("azure tts");
        assert_eq!(mime_az, "audio/mpeg");
        assert!(!mp3_az.is_empty());
        assert_eq!(b_az, "azure_foundry");

        let (stt_az, _, _) = transcribe_cloud_stt(&mp3_az, "audio/mpeg", None, Some("azure"))
            .await
            .expect("azure stt");
        assert_eq!(stt_az, "Azure Whisper OK");

        unsafe {
            std::env::remove_var("PRIMECORTEX_MEDIA_VERTEX_BASE");
            std::env::remove_var("PRIMECORTEX_MEDIA_AZURE_BASE");
            std::env::remove_var("AZURE_AI_FOUNDRY_API_KEY");
            std::env::remove_var("PRIMECORTEX_MEDIA_POLL_MS");
        }
        let _ = std::fs::remove_dir_all(&tmp);
        srv.abort();
    }

    #[test]
    fn media_models_config_roundtrip_and_dynamic_override_resolution() {
        let tmp = std::env::temp_dir().join(format!("pc-media-cfg-{}", uuid::Uuid::new_v4()));
        let cfg = MediaModelsConfig {
            video_model: Some("future-omni-2.0".into()),
            image_model: Some("future-banana-4".into()),
            tts_model: Some("future-tts-5".into()),
            ..MediaModelsConfig::default()
        };
        cfg.save(&tmp).expect("save media config");
        let loaded = MediaModelsConfig::load(&tmp);
        assert_eq!(loaded, cfg);
        assert_eq!(
            resolve_media_model(
                None,
                "PRIMECORTEX_TEST_UNSET_MEDIA_MODEL_XYZ",
                loaded.video_model.as_deref(),
                "fallback-model"
            ),
            "future-omni-2.0"
        );
        assert_eq!(
            resolve_media_model(
                Some("explicit-override"),
                "PRIMECORTEX_TEST_UNSET_MEDIA_MODEL_XYZ",
                loaded.video_model.as_deref(),
                "fallback-model"
            ),
            "explicit-override"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn paid_media_tools_are_approval_gated() {
        use crate::Tool;
        let defs = [
            VideoGenerateTool.definition(),
            VideoEditTool.definition(),
            VideoExtendTool.definition(),
            VideoUpscaleTool.definition(),
            ImageEditTool.definition(),
            MusicGenerateTool.definition(),
        ];
        for def in &defs {
            assert!(def.requires_approval, "{} must require approval", def.name);
            assert!(def.mutates, "{} must mutate", def.name);
        }
    }

    #[test]
    fn load_inline_part_refuses_oversized_reference_before_reading() {
        let tmp = std::env::temp_dir().join(format!("pc-media-big-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let big = std::fs::File::create(tmp.join("big.png")).expect("big file");
        big.set_len(17 * 1024 * 1024).expect("sparse len");
        drop(big);
        let err = load_inline_part(tmp.to_string_lossy().as_ref(), "big.png")
            .expect_err("over-cap reference media must be refused");
        assert!(err.to_string().contains("cap"), "got: {err}");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn save_media_artifact_refuses_workspace_copy_inside_dot_git() {
        let tmp = std::env::temp_dir().join(format!("pc-media-git-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let ctx = ToolContext {
            cwd: tmp.to_string_lossy().into_owned(),
            session_id: "s-media".into(),
        };
        let err = save_media_artifact(&ctx, "png", b"x", Some(".git/evil.png"))
            .expect_err("workspace copy inside .git must be refused");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "got: {err:?}"
        );
        assert!(!tmp.join(".git/evil.png").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn read_body_capped_refuses_oversized_responses() {
        let app = Router::new()
            .route("/big", get(|| async { vec![0u8; 4096] }))
            .route("/small", get(|| async { b"ok".to_vec() }));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/big"))
            .send()
            .await
            .expect("big response");
        let err = read_body_capped(resp, 1024, "test media")
            .await
            .expect_err("over-cap body must be refused");
        assert!(err.to_string().contains("cap"), "got: {err}");
        let resp = client
            .get(format!("http://{addr}/small"))
            .send()
            .await
            .expect("small response");
        assert_eq!(
            read_body_capped(resp, 1024, "test media")
                .await
                .expect("small body within cap"),
            b"ok"
        );
        srv.abort();
    }
}
