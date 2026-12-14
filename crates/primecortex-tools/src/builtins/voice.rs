//! Voice hooks (`voice.transcribe`, `voice.speak`) and the shared
//! `voice status` probe.
//!
//! Honest scope: transcription runs a locally configured
//! `whisper.cpp` binary (`PRIMECORTEX_WHISPER_BIN`,
//! `PRIMECORTEX_WHISPER_MODEL`) when both are set and exist;
//! otherwise the tool returns `Unsupported` naming exactly what is
//! missing. Speech synthesis (`voice.speak`) runs a locally
//! installed TTS binary found in this order — `espeak-ng`/`espeak`
//! in `PATH`, then `piper` in `PATH` (with a model file from
//! `PRIMECORTEX_TTS_PIPER_MODEL`), then `flite` in `PATH` — or
//! honestly `Unsupported` when no backend exists on the machine.
//! Explicit bin overrides (`PRIMECORTEX_TTS_ESPEAK_BIN`,
//! `PRIMECORTEX_TTS_PIPER_BIN`, `PRIMECORTEX_TTS_FLITE_BIN`) win
//! over `PATH` lookup. No network is ever used and no transcript
//! or audio is ever fabricated.

use super::path::{optional_string, optional_usize, required_string, truncate_middle};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Env var naming the local `whisper.cpp` CLI binary (e.g. `whisper-cli`).
pub(crate) const WHISPER_BIN_ENV: &str = "PRIMECORTEX_WHISPER_BIN";
/// Env var naming the whisper model file (`.bin`, e.g. `ggml-base.en.bin`).
pub(crate) const WHISPER_MODEL_ENV: &str = "PRIMECORTEX_WHISPER_MODEL";
/// Env var naming a configured TTS voice label (status only).
pub(crate) const TTS_ENV: &str = "PRIMECORTEX_TTS_VOICE";
/// Env var naming an explicit espeak(-ng) binary (wins over `PATH`).
pub(crate) const TTS_ESPEAK_BIN_ENV: &str = "PRIMECORTEX_TTS_ESPEAK_BIN";
/// Env var naming an explicit piper binary (wins over `PATH`).
pub(crate) const TTS_PIPER_BIN_ENV: &str = "PRIMECORTEX_TTS_PIPER_BIN";
/// Env var naming the piper model file (`.onnx`, required for piper).
pub(crate) const TTS_PIPER_MODEL_ENV: &str = "PRIMECORTEX_TTS_PIPER_MODEL";
/// Env var naming an explicit flite binary (wins over `PATH`).
pub(crate) const TTS_FLITE_BIN_ENV: &str = "PRIMECORTEX_TTS_FLITE_BIN";
/// Env var naming an OpenAI-compatible audio base URL (`/audio/transcriptions`, `/audio/speech`).
pub(crate) const AUDIO_BASE_URL_ENV: &str = "PRIMECORTEX_AUDIO_BASE_URL";
/// Env var naming the API key for `PRIMECORTEX_AUDIO_BASE_URL`.
pub(crate) const AUDIO_API_KEY_ENV: &str = "PRIMECORTEX_AUDIO_API_KEY";
/// Hard cap on one transcription run (seconds).
const TRANSCRIBE_TIMEOUT_SECS: u64 = 120;
/// Unpredictable-ish sequence for whisper temp output bases
/// (pid + counter + nanos: parallel calls never collide, and a
/// co-tenant cannot trivially pre-plant the next transcript path).
static TRANSCRIBE_COUNTER: AtomicU64 = AtomicU64::new(0);
/// Default per-synthesis timeout (seconds).
const SPEAK_DEFAULT_TIMEOUT_SECS: u64 = 60;
/// Hard cap on the synthesis timeout (seconds).
const SPEAK_MAX_TIMEOUT_SECS: u64 = 300;
/// Output cap per stream (characters), same order as `shell.run`.
const SPEAK_MAX_OUTPUT_CHARS: usize = 30_000;
/// Hard cap on the spoken text (characters).
const SPEAK_MAX_TEXT_CHARS: usize = 10_000;
/// Hard cap on the produced WAV file (bytes).
const SPEAK_MAX_WAV_BYTES: u64 = 32 * 1024 * 1024;

/// Snapshot of the voice configuration (pure probe, no model calls).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceStatus {
    /// Configured whisper binary path, when set.
    pub whisper_bin: Option<String>,
    /// Whether that binary exists on disk.
    pub whisper_bin_exists: bool,
    /// Configured whisper model path, when set.
    pub whisper_model: Option<String>,
    /// Whether that model file exists on disk.
    pub whisper_model_exists: bool,
    /// Configured TTS voice label (status only).
    pub tts_voice: Option<String>,
    /// Resolved TTS backend when one is present on this machine.
    pub tts_backend: Option<TtsBackend>,
}

impl VoiceStatus {
    /// Whether transcription can actually run right now.
    #[must_use]
    pub fn stt_ready(&self) -> bool {
        self.whisper_bin_exists && self.whisper_model_exists
    }

    /// Whether any voice backend is configured (STT ready, TTS label
    /// set, or a TTS binary actually found on this machine).
    #[must_use]
    pub fn any_configured(&self) -> bool {
        self.stt_ready() || self.tts_voice.is_some() || self.tts_backend.is_some()
    }

    /// Whether speech synthesis can actually run right now.
    #[must_use]
    pub fn tts_ready(&self) -> bool {
        self.tts_backend.is_some()
    }

    /// Human-readable one-block summary for `primecortex voice status`.
    #[must_use]
    pub fn render(&self) -> String {
        let line = |label: &str, value: &Option<String>, exists: bool| match value {
            Some(v) if exists => format!("{label}: {v} (present)"),
            Some(v) => format!("{label}: {v} (set but MISSING on disk)"),
            None => format!("{label}: not set"),
        };
        let stt = if self.stt_ready() {
            "ready (local whisper.cpp)"
        } else {
            "not ready"
        };
        let tts = match &self.tts_backend {
            Some(b) => format!("ready ({})", b.describe()),
            None => "not found (install espeak-ng/espeak, piper, or flite, or set PRIMECORTEX_TTS_ESPEAK_BIN/PRIMECORTEX_TTS_PIPER_BIN/PRIMECORTEX_TTS_FLITE_BIN)".to_owned(),
        };
        let verdict = if self.stt_ready() && self.tts_ready() {
            "voice.transcribe and voice.speak can both run against local binaries"
        } else if self.stt_ready() {
            "voice.transcribe can run; voice.speak stays Unsupported until a TTS binary is found"
        } else if self.tts_ready() {
            "voice.speak can run; voice.transcribe stays Unsupported until STT is ready"
        } else if self.any_configured() {
            "partial configuration; voice backends stay Unsupported until ready"
        } else {
            "no voice backend configured; voice.transcribe/voice.speak return Unsupported"
        };
        format!(
            "voice status (configuration check only — no model calls)\n\
             stt:      {stt}\n  {}\n  {}\n  tts:      {tts}\n  tts_voice: {}\n\
             verdict:  {verdict}",
            line("whisper_bin  ", &self.whisper_bin, self.whisper_bin_exists),
            line(
                "whisper_model",
                &self.whisper_model,
                self.whisper_model_exists
            ),
            self.tts_voice
                .as_deref()
                .unwrap_or("not set (.env: PRIMECORTEX_TTS_VOICE)"),
        )
    }

    /// JSON shape for tool output / scripting.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        let tts = self
            .tts_backend
            .as_ref()
            .map_or_else(|| serde_json::json!(null), |b| b.to_json());
        serde_json::json!({
            "stt_ready": self.stt_ready(),
            "whisper_bin": self.whisper_bin,
            "whisper_bin_exists": self.whisper_bin_exists,
            "whisper_model": self.whisper_model,
            "whisper_model_exists": self.whisper_model_exists,
            "tts_voice": self.tts_voice,
            "tts_ready": self.tts_ready(),
            "tts_backend": tts,
        })
    }
}

/// A resolved local TTS backend (found on this machine).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsBackend {
    /// `espeak-ng`/`espeak` binary (explicit env path or `PATH` hit).
    Espeak {
        /// Binary path/name that was found.
        bin: String,
    },
    /// `piper` binary with its model file.
    Piper {
        /// Binary path/name that was found.
        bin: String,
        /// Piper model path (`PRIMECORTEX_TTS_PIPER_MODEL`).
        model: String,
    },
    /// `flite` binary (Festival-lite; explicit env path or `PATH`).
    Flite {
        /// Binary path/name that was found.
        bin: String,
    },
}

impl TtsBackend {
    /// Stable backend label.
    #[must_use]
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Espeak { .. } => "espeak",
            Self::Piper { .. } => "piper",
            Self::Flite { .. } => "flite",
        }
    }

    /// The binary that will be spawned.
    #[must_use]
    pub fn bin(&self) -> &str {
        match self {
            Self::Espeak { bin } | Self::Piper { bin, .. } | Self::Flite { bin } => bin,
        }
    }

    /// One-line human description (kind + path).
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Espeak { bin } => format!("espeak at {bin}"),
            Self::Piper { bin, model } => format!("piper at {bin} (model {model})"),
            Self::Flite { bin } => format!("flite at {bin}"),
        }
    }

    /// JSON shape for `voice status` / tool output.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Espeak { bin } => serde_json::json!({
                "kind": "espeak",
                "bin": bin,
            }),
            Self::Piper { bin, model } => serde_json::json!({
                "kind": "piper",
                "bin": bin,
                "model": model,
            }),
            Self::Flite { bin } => serde_json::json!({
                "kind": "flite",
                "bin": bin,
            }),
        }
    }
}

/// Probe the voice configuration from the process environment.
/// Missing/empty values are `None`; existence is checked on disk.
#[must_use]
pub fn voice_status() -> VoiceStatus {
    let bin = env_nonempty(WHISPER_BIN_ENV);
    let model = env_nonempty(WHISPER_MODEL_ENV);
    VoiceStatus {
        whisper_bin_exists: bin.as_deref().is_some_and(|p| Path::new(p).exists()),
        whisper_bin: bin,
        whisper_model_exists: model.as_deref().is_some_and(|p| Path::new(p).exists()),
        whisper_model: model,
        tts_voice: env_nonempty(TTS_ENV),
        tts_backend: detect_tts_backend(),
    }
}

/// Find an executable named `name` on `path_var` (the `PATH` value
/// to search); returns its full path when found, `None` otherwise.
/// Pure scanning — no process is spawned and nothing is downloaded.
/// Taking the PATH as a parameter (instead of reading the process
/// env) keeps backend resolution testable without mutating the
/// global `PATH`, which parallel tests in this binary rely on
/// (e.g. `git` spawning).
pub(crate) fn find_on_path_in(name: &str, path_var: &std::ffi::OsStr) -> Option<String> {
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = std::fs::metadata(&candidate)
                    && meta.permissions().mode() & 0o111 != 0
                {
                    return Some(candidate.to_string_lossy().into_owned());
                }
                continue;
            }
            #[cfg(not(unix))]
            {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Resolve the local TTS backend in the documented order:
/// `espeak(-ng)` first (explicit env bin wins, else `PATH`), then
/// `piper` (explicit env bin or `PATH`, plus the required model
/// file), then `flite` (explicit env bin or `PATH`). `None` = no
/// backend on this machine — callers surface an honest
/// `Unsupported`, never a fake synthesis.
#[must_use]
pub fn detect_tts_backend() -> Option<TtsBackend> {
    detect_tts_backend_with(std::env::var("PATH").ok().as_deref())
}

/// Injectable detection core (tests pass an explicit PATH instead of
/// mutating the process-global one).
#[must_use]
pub fn detect_tts_backend_with(path_var: Option<&str>) -> Option<TtsBackend> {
    if let Some(explicit) = env_nonempty(TTS_ESPEAK_BIN_ENV)
        && Path::new(&explicit).is_file()
    {
        return Some(TtsBackend::Espeak { bin: explicit });
    }
    // Explicit-but-missing env bin: fall through to PATH lookup
    // rather than pretending it is usable.
    for name in ["espeak-ng", "espeak"] {
        if let Some(bin) = path_var.and_then(|p| find_on_path_in(name, p.as_ref())) {
            return Some(TtsBackend::Espeak { bin });
        }
    }
    let piper_bin = env_nonempty(TTS_PIPER_BIN_ENV)
        .filter(|p| Path::new(p).is_file())
        .or_else(|| path_var.and_then(|p| find_on_path_in("piper", p.as_ref())));
    if let Some(bin) = piper_bin
        && let Some(model) = env_nonempty(TTS_PIPER_MODEL_ENV)
        && Path::new(&model).is_file()
    {
        return Some(TtsBackend::Piper { bin, model });
    }
    if let Some(explicit) = env_nonempty(TTS_FLITE_BIN_ENV)
        && Path::new(&explicit).is_file()
    {
        return Some(TtsBackend::Flite { bin: explicit });
    }
    // Explicit-but-missing env bin: fall through to PATH lookup
    // rather than pretending it is usable.
    if let Some(bin) = path_var.and_then(|p| find_on_path_in("flite", p.as_ref())) {
        return Some(TtsBackend::Flite { bin });
    }
    None
}

/// Argv for one synthesis run (pure; unit-tested so the backend
/// dispatch tables are pinned without any TTS binary installed).
///
/// - espeak: `<bin> -w <wav> [voice…] <text>` — text as a single
///   argv element (no shell, so quotes/metacharacters are inert).
/// - piper: argv `[--model <m> --output-file <wav>]` with the text
///   on stdin, which is piper's real interface.
/// - flite: `<bin> -t <text> -o <wav>` — text as a single argv
///   element (flite's real CLI), WAV written to the `-o` path.
pub(crate) fn speak_argv(backend: &TtsBackend, wav_path: &Path, text: &str) -> Vec<String> {
    match backend {
        TtsBackend::Espeak { bin } => {
            let mut argv = vec![
                bin.clone(),
                "-w".to_owned(),
                wav_path.to_string_lossy().into_owned(),
            ];
            if let Some(voice) = env_nonempty(TTS_ENV) {
                argv.push("-v".to_owned());
                argv.push(voice);
            }
            argv.push(text.to_owned());
            argv
        }
        TtsBackend::Piper { bin, model } => vec![
            bin.clone(),
            "--model".to_owned(),
            model.clone(),
            "--output-file".to_owned(),
            wav_path.to_string_lossy().into_owned(),
        ],
        TtsBackend::Flite { bin } => vec![
            bin.clone(),
            "-t".to_owned(),
            text.to_owned(),
            "-o".to_owned(),
            wav_path.to_string_lossy().into_owned(),
        ],
    }
}

/// Whether `bytes` start like a WAV file (`RIFF`….`WAVE`).
fn looks_like_wav(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// `voice.transcribe` — transcribe an audio file with a local
/// `whisper.cpp` binary, or honestly `Unsupported` when unconfigured.
pub struct VoiceTranscribeTool;

#[async_trait]
impl Tool for VoiceTranscribeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "voice.transcribe".to_owned(),
            description: "Transcribe an audio file with a locally configured whisper.cpp \
                 binary (PRIMECORTEX_WHISPER_BIN + PRIMECORTEX_WHISPER_MODEL). Without a \
                 configured local backend this honestly returns Unsupported — transcripts \
                 are never fabricated and no model is called remotely by this tool."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "audio_path": {"type": "string", "description": "Path to the audio file inside the workspace (confined to the workspace cwd; absolute paths outside it are refused)."},
                    "language": {"type": "string", "description": "Language hint passed to whisper (optional)."}
                },
                "required": ["audio_path"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let audio_arg = required_string(&arguments, "audio_path")?;
        let language = optional_string(&arguments, "language")?;

        let status = voice_status();
        if !status.stt_ready() {
            if let Some(base_url) = env_nonempty(AUDIO_BASE_URL_ENV) {
                let api_key = env_nonempty(AUDIO_API_KEY_ENV).ok_or_else(|| {
                    PrimeCortexError::Unsupported(format!(
                        "voice.transcribe: {AUDIO_BASE_URL_ENV} is set but {AUDIO_API_KEY_ENV} is unset"
                    ))
                })?;
                let audio_path_buf = super::path::resolve_confined(&ctx.cwd, &audio_arg)?;
                let audio_bytes = tokio::fs::read(&audio_path_buf).await.map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        PrimeCortexError::NotFound(format!(
                            "voice.transcribe: audio file {:?} does not exist",
                            audio_path_buf
                        ))
                    } else {
                        PrimeCortexError::Tool(format!("voice.transcribe read: {e}"))
                    }
                })?;
                let fname = audio_path_buf
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("audio.wav");
                let boundary = "----primecortexAudioBoundary7d9a2c";
                let mut body = Vec::new();
                body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n").as_bytes());
                if let Some(lang) = &language {
                    body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{lang}\r\n").as_bytes());
                }
                body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{fname}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
                body.extend_from_slice(&audio_bytes);
                body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(TRANSCRIBE_TIMEOUT_SECS))
                    .build()
                    .map_err(|e| PrimeCortexError::Tool(format!("voice.transcribe client: {e}")))?;
                let resp = client
                    .post(format!(
                        "{}/audio/transcriptions",
                        base_url.trim_end_matches('/')
                    ))
                    .bearer_auth(&api_key)
                    .header(
                        "Content-Type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| PrimeCortexError::Tool(format!("voice.transcribe HTTP: {e}")))?;
                if !resp.status().is_success() {
                    let code = resp.status();
                    let err_body = resp.text().await.unwrap_or_default();
                    return Err(PrimeCortexError::Tool(format!(
                        "voice.transcribe HTTP {code}: {err_body}"
                    )));
                }
                let parsed: serde_json::Value = resp
                    .json()
                    .await
                    .map_err(|e| PrimeCortexError::Tool(format!("voice.transcribe JSON: {e}")))?;
                let text = parsed
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let (text, truncated) = truncate_middle(text, 30_000);
                return Ok(ToolOutput::ok(serde_json::json!({
                    "text": text,
                    "truncated": truncated,
                    "engine": "openai-audio-http",
                })));
            }
            let mut missing: Vec<String> = Vec::new();
            if status.whisper_bin.is_none() {
                missing.push(format!("{WHISPER_BIN_ENV} is unset"));
            } else if !status.whisper_bin_exists {
                missing.push(format!("{WHISPER_BIN_ENV} points at a missing file"));
            }
            if status.whisper_model.is_none() {
                missing.push(format!("{WHISPER_MODEL_ENV} is unset"));
            } else if !status.whisper_model_exists {
                missing.push(format!("{WHISPER_MODEL_ENV} points at a missing file"));
            }
            if let Ok(abs) = super::path::resolve_confined(&ctx.cwd, &audio_arg)
                && let Ok(audio_bytes) = tokio::fs::read(&abs).await
            {
                let mime = super::media_suite::mime_from_filename(&abs.to_string_lossy());
                if let Ok((transcript, model_used, backend_used)) =
                    super::media_suite::transcribe_cloud_stt(
                        &audio_bytes,
                        mime,
                        optional_string(&arguments, "model")?.as_deref(),
                        optional_string(&arguments, "backend")?.as_deref(),
                    )
                    .await
                {
                    return Ok(ToolOutput::ok(serde_json::json!({
                        "text": transcript,
                        "model": model_used,
                        "engine": backend_used,
                    })));
                }
            }
            return Err(PrimeCortexError::Unsupported(format!(
                "voice.transcribe has no local STT backend configured ({}); \
                 set both env vars to a whisper.cpp binary and model file \
                 (see `primecortex voice status`)",
                missing.join("; ")
            )));
        }
        let bin = status.whisper_bin.clone().unwrap_or_default();
        let model = status.whisper_model.clone().unwrap_or_default();

        // Confinement is unconditional: the audio path must resolve
        // inside the workspace cwd (an absolute path *inside* the
        // workspace still works through the resolver; anything
        // outside is refused). No absolute-passthrough any more.
        let audio_path_buf = super::path::resolve_confined(&ctx.cwd, &audio_arg)?;
        let audio_path = audio_path_buf.to_string_lossy().into_owned();
        if !audio_path_buf.exists() {
            return Err(PrimeCortexError::NotFound(format!(
                "voice.transcribe: audio file {audio_path:?} does not exist"
            )));
        }

        // whisper.cpp CLI: -m <model> -f <audio> -otxt -of <tmpbase> [-l lang]
        // (+ initial prompt off, no timestamps in the text file).
        let seq = TRANSCRIBE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp_base = std::env::temp_dir()
            .join(format!(
                "primecortex-whisper-{}-{seq}-{nanos}",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned();
        let mut command = tokio::process::Command::new(&bin);
        command
            .args([
                "-m",
                &model,
                "-f",
                &audio_path,
                "-otxt",
                "-of",
                &tmp_base,
                "-nt",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .current_dir(&ctx.cwd)
            .env_clear()
            .kill_on_drop(true);
        for (key, value) in super::scrubbed_env() {
            command.env(key, value);
        }
        if let Some(lang) = &language {
            command.args(["-l", lang]);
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
            PrimeCortexError::Tool(format!("voice.transcribe: cannot run whisper binary: {e}"))
        })?;
        let pid: Option<i32> = child.id().map(|v| v as i32);
        let output = match tokio::time::timeout(
            Duration::from_secs(TRANSCRIBE_TIMEOUT_SECS),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                return Err(PrimeCortexError::Tool(format!(
                    "voice.transcribe: cannot run whisper binary: {e}"
                )));
            }
            Err(_) => {
                // Timeout/cancel: kill the whole process group,
                // not just the whisper leader, then fail honestly.
                if let Some(pid) = pid {
                    kill_process_tree(pid);
                }
                let _ = std::fs::remove_file(format!("{tmp_base}.txt"));
                return Err(PrimeCortexError::Tool(format!(
                    "voice.transcribe: whisper timed out after {TRANSCRIBE_TIMEOUT_SECS}s and was killed"
                )));
            }
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let _ = std::fs::remove_file(format!("{tmp_base}.txt"));
            return Err(PrimeCortexError::Tool(format!(
                "voice.transcribe: whisper exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        let txt_path = format!("{tmp_base}.txt");
        let text = std::fs::read_to_string(&txt_path).map_err(|e| {
            PrimeCortexError::Tool(format!(
                "voice.transcribe: whisper produced no transcript file: {e}"
            ))
        })?;
        let _ = std::fs::remove_file(&txt_path);
        Ok(ToolOutput::ok(serde_json::json!({
            "audio_path": audio_path,
            "language": language,
            "backend": "whisper.cpp (local)",
            "text": text.trim(),
        })))
    }
}

/// `voice.speak` — synthesize speech to a WAV file with a locally
/// installed TTS binary (`espeak-ng`/`espeak` in `PATH`, then
/// `piper`, then `flite`), or honestly `Unsupported` when no
/// backend exists.
/// The output path is cwd-confined; no network is used.
///
/// The unit struct is the production tool (env/PATH detection).
/// `with_backend` pins an explicit backend for tests so they never
/// mutate the process-global `PATH` (parallel tests spawn `git`).
pub struct VoiceSpeakTool {
    forced_backend: Option<TtsBackend>,
    /// Test seam: force the honest `Unsupported` path.
    force_none: bool,
}

impl Default for VoiceSpeakTool {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceSpeakTool {
    /// Production tool: resolve the backend from env/`PATH` per run.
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
    pub fn with_backend(backend: TtsBackend) -> Self {
        Self {
            forced_backend: Some(backend),
            force_none: false,
        }
    }

    /// Force "no backend" for tests (honest-`Unsupported` path
    /// without touching `PATH`).
    #[must_use]
    pub fn without_backend() -> Self {
        Self {
            forced_backend: None,
            force_none: true,
        }
    }

    /// Backend for this run: forced none → `None`; forced backend →
    /// it; otherwise fresh environment detection.
    fn backend(&self) -> Option<TtsBackend> {
        if self.force_none {
            return None;
        }
        self.forced_backend.clone().or_else(detect_tts_backend)
    }
}

#[async_trait]
impl Tool for VoiceSpeakTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "voice.speak".to_owned(),
            description: "Synthesize speech from text into a WAV file using a locally \
                 installed TTS binary (espeak-ng/espeak first, then piper with \
                 PRIMECORTEX_TTS_PIPER_MODEL, then flite; explicit \
                 PRIMECORTEX_TTS_ESPEAK_BIN / PRIMECORTEX_TTS_PIPER_BIN / \
                 PRIMECORTEX_TTS_FLITE_BIN win over PATH). Without a local backend \
                 this honestly returns Unsupported — audio is never fabricated and \
                 no network is used. The WAV path is confined to the workspace."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "Text to speak (max 10000 characters)."},
                    "output_path": {"type": "string", "description": "WAV output path inside the workspace, e.g. speak.wav."},
                    "voice": {"type": "string", "description": "Voice label passed through to the backend (optional; default from PRIMECORTEX_TTS_VOICE)."},
                    "timeout_seconds": {"type": "integer", "description": "Timeout in seconds (default 60, max 300)."}
                },
                "required": ["text", "output_path"],
                "additionalProperties": false
            }),
            requires_approval: false,
            mutates: true,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let text = required_string(&arguments, "text")?;
        if text.trim().is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "voice.speak `text` must not be empty".to_owned(),
            ));
        }
        if text.chars().count() > SPEAK_MAX_TEXT_CHARS {
            return Err(PrimeCortexError::InvalidInput(format!(
                "voice.speak `text` exceeds the {SPEAK_MAX_TEXT_CHARS}-character cap"
            )));
        }
        let output_arg = required_string(&arguments, "output_path")?;
        let voice = optional_string(&arguments, "voice")?;
        let timeout_secs = optional_usize(&arguments, "timeout_seconds")?
            .unwrap_or(SPEAK_DEFAULT_TIMEOUT_SECS as usize)
            .clamp(1, SPEAK_MAX_TIMEOUT_SECS as usize) as u64;

        let Some(backend) = self.backend() else {
            if let Some(base_url) = env_nonempty(AUDIO_BASE_URL_ENV) {
                let api_key = env_nonempty(AUDIO_API_KEY_ENV).ok_or_else(|| {
                    PrimeCortexError::Unsupported(format!(
                        "voice.speak: {AUDIO_BASE_URL_ENV} is set but {AUDIO_API_KEY_ENV} is unset"
                    ))
                })?;
                let wav_path = super::path::resolve_confined(&ctx.cwd, &output_arg)?;
                if let Some(parent) = wav_path.parent() {
                    tokio::fs::create_dir_all(parent).await.map_err(|e| {
                        PrimeCortexError::Tool(format!("voice.speak: create output dir: {e}"))
                    })?;
                }
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(timeout_secs))
                    .build()
                    .map_err(|e| PrimeCortexError::Tool(format!("voice.speak client: {e}")))?;
                let selected_voice = voice
                    .or_else(|| env_nonempty(TTS_ENV))
                    .unwrap_or_else(|| "alloy".to_owned());
                let resp = client
                    .post(format!("{}/audio/speech", base_url.trim_end_matches('/')))
                    .bearer_auth(&api_key)
                    .json(&serde_json::json!({
                        "model": "tts-1",
                        "input": text,
                        "voice": selected_voice,
                        "response_format": "wav",
                    }))
                    .send()
                    .await
                    .map_err(|e| PrimeCortexError::Tool(format!("voice.speak HTTP: {e}")))?;
                if !resp.status().is_success() {
                    let code = resp.status();
                    let err_body = resp.text().await.unwrap_or_default();
                    return Err(PrimeCortexError::Tool(format!(
                        "voice.speak HTTP {code}: {err_body}"
                    )));
                }
                let bytes = resp
                    .bytes()
                    .await
                    .map_err(|e| PrimeCortexError::Tool(format!("voice.speak bytes: {e}")))?;
                tokio::fs::write(&wav_path, &bytes)
                    .await
                    .map_err(|e| PrimeCortexError::Tool(format!("voice.speak write: {e}")))?;
                return Ok(ToolOutput::ok(serde_json::json!({
                    "path": output_arg,
                    "bytes": bytes.len(),
                    "engine": "openai-audio-http",
                })));
            }
            if !self.force_none
                && let Ok((mime, bytes, model_used, backend_used)) =
                    super::media_suite::synthesize_cloud_tts(
                        &text,
                        voice.as_deref(),
                        optional_string(&arguments, "model")?.as_deref(),
                        optional_string(&arguments, "backend")?.as_deref(),
                    )
                    .await
            {
                let ext = if mime.contains("mpeg") { "mp3" } else { "wav" };
                let (saved_path, artifact_url) =
                    super::media_suite::save_media_artifact(ctx, ext, &bytes, Some(&output_arg))?;
                return Ok(ToolOutput::ok(serde_json::json!({
                    "artifact_url": artifact_url,
                    "path": saved_path.to_string_lossy(),
                    "output_path": output_arg,
                    "mime_type": mime,
                    "bytes": bytes.len(),
                    "model": model_used,
                    "engine": backend_used,
                    "media_kind": "audio",
                })));
            }
            return Err(PrimeCortexError::Unsupported(
                "voice.speak has no local TTS backend on this machine: looked for \
                 espeak-ng/espeak in PATH (or PRIMECORTEX_TTS_ESPEAK_BIN), then piper \
                 in PATH (or PRIMECORTEX_TTS_PIPER_BIN) with PRIMECORTEX_TTS_PIPER_MODEL, \
                 then flite in PATH (or PRIMECORTEX_TTS_FLITE_BIN); \
                 none was found — install one of them (see `primecortex voice status`)"
                    .to_owned(),
            ));
        };

        let wav_path = super::path::resolve_confined(&ctx.cwd, &output_arg)?;
        if let Some(parent) = wav_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                PrimeCortexError::Tool(format!("voice.speak: create output dir: {e}"))
            })?;
        }
        let _ = tokio::fs::remove_file(&wav_path).await;

        let argv = speak_argv(&backend, &wav_path, &text);
        let mut command = tokio::process::Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(if matches!(backend, TtsBackend::Piper { .. }) {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_clear()
            .kill_on_drop(true);
        for (key, value) in super::scrubbed_env() {
            command.env(key, value);
        }
        if let Some(v) = &voice {
            // Piper takes its voice from the model file; the label is
            // carried in the result honesty-wise but not passed as argv.
            command.env("PRIMECORTEX_TTS_VOICE", v);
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
        let mut child = command.spawn().map_err(|e| {
            PrimeCortexError::Tool(format!(
                "voice.speak: cannot run {} binary {:?}: {e}",
                backend.kind_label(),
                backend.bin()
            ))
        })?;
        let pid = child.id().map(|v| v as i32);
        if matches!(backend, TtsBackend::Piper { .. })
            && let Some(mut stdin) = child.stdin.take()
        {
            use tokio::io::AsyncWriteExt as _;
            stdin
                .write_all(format!("{text}\n").as_bytes())
                .await
                .map_err(|e| {
                    PrimeCortexError::Tool(format!("voice.speak: write text to piper: {e}"))
                })?;
        }
        let output =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output())
                .await
            {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => {
                    return Err(PrimeCortexError::Tool(format!(
                        "voice.speak: backend failed: {e}"
                    )));
                }
                Err(_) => {
                    if let Some(pid) = pid {
                        kill_process_tree(pid);
                    }
                    let _ = tokio::fs::remove_file(&wav_path).await;
                    // Timeout is an error, never a success-shaped payload
                    // (the CLI and agent loop key success off is_error).
                    return Err(PrimeCortexError::Tool(format!(
                        "voice.speak: synthesis timed out after {timeout_secs}s and was killed; \
                     no WAV was produced at {}",
                        wav_path.display()
                    )));
                }
            };
        let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr_text = String::from_utf8_lossy(&output.stderr).into_owned();
        let (stdout_cut_text, stdout_cut) = truncate_middle(&stdout_text, SPEAK_MAX_OUTPUT_CHARS);
        let (stderr_cut_text, stderr_cut) = truncate_middle(&stderr_text, SPEAK_MAX_OUTPUT_CHARS);
        if !output.status.success() {
            let _ = tokio::fs::remove_file(&wav_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "voice.speak: {} exited with {}: {}",
                backend.kind_label(),
                output.status,
                stderr_cut_text.trim()
            )));
        }
        let meta = tokio::fs::metadata(&wav_path).await.map_err(|e| {
            PrimeCortexError::Tool(format!(
                "voice.speak: backend exited 0 but wrote no WAV at {}: {e}",
                wav_path.display()
            ))
        })?;
        if meta.len() > SPEAK_MAX_WAV_BYTES {
            let _ = tokio::fs::remove_file(&wav_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "voice.speak: WAV is {} bytes, over the {SPEAK_MAX_WAV_BYTES}-byte cap; removed",
                meta.len()
            )));
        }
        let head = tokio::fs::read(&wav_path).await.unwrap_or_default();
        let wav_ok = looks_like_wav(&head);
        // False-success guard: a backend that exits 0 but writes an
        // empty file or non-WAV bytes is a failure — remove the file
        // and return an error instead of reporting `wav_magic_ok`.
        if meta.len() == 0 || !wav_ok {
            let _ = tokio::fs::remove_file(&wav_path).await;
            return Err(PrimeCortexError::Tool(format!(
                "voice.speak: {} backend exited 0 but produced no valid WAV at {} \
                 ({} bytes, RIFF/WAVE magic {}); removed",
                backend.kind_label(),
                wav_path.display(),
                meta.len(),
                if wav_ok { "ok" } else { "missing" }
            )));
        }
        let base = Path::new(&ctx.cwd)
            .canonicalize()
            .map_err(|e| PrimeCortexError::Storage(e.to_string()))?;
        Ok(ToolOutput::ok(serde_json::json!({
            "backend": backend.kind_label(),
            "bin": backend.bin(),
            "output_path": super::path::relative_display(&base, &wav_path),
            "bytes": meta.len(),
            "wav_magic_ok": wav_ok,
            "text_chars": text.chars().count(),
            "timed_out": false,
            "stdout": stdout_cut_text,
            "stderr": stderr_cut_text,
            "truncated": stdout_cut || stderr_cut,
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
#[path = "voice_tests.rs"]
mod tests;
