//! Voice hooks (`voice.transcribe`) and the shared `voice status` probe.
//!
//! Honest scope: this module only *checks configuration* — it never
//! calls a model and never fabricates a transcript. Transcription runs
//! a locally configured `whisper.cpp` binary
//! (`PRIMECORTEX_WHISPER_BIN`, optional `PRIMECORTEX_WHISPER_MODEL`)
//! when both are set and exist; otherwise the tool returns
//! `Unsupported` naming exactly what is missing. TTS has no local
//! backend wired yet, so its status is reported as configured-or-not
//! only (env presence), never synthesized.

use super::path::{optional_string, required_string};
use crate::{Tool, ToolContext};
use async_trait::async_trait;
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::path::Path;
use std::time::Duration;

/// Env var naming the local `whisper.cpp` CLI binary (e.g. `whisper-cli`).
pub(crate) const WHISPER_BIN_ENV: &str = "PRIMECORTEX_WHISPER_BIN";
/// Env var naming the whisper model file (`.bin`, e.g. `ggml-base.en.bin`).
pub(crate) const WHISPER_MODEL_ENV: &str = "PRIMECORTEX_WHISPER_MODEL";
/// Env var naming a configured TTS voice/engine label (status only).
pub(crate) const TTS_ENV: &str = "PRIMECORTEX_TTS_VOICE";
/// Hard cap on one transcription run (seconds).
const TRANSCRIBE_TIMEOUT_SECS: u64 = 120;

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
    /// Configured TTS voice label (status only; no backend wired).
    pub tts_voice: Option<String>,
}

impl VoiceStatus {
    /// Whether transcription can actually run right now.
    #[must_use]
    pub fn stt_ready(&self) -> bool {
        self.whisper_bin_exists && self.whisper_model_exists
    }

    /// Whether any voice backend is configured (STT ready or TTS set).
    #[must_use]
    pub fn any_configured(&self) -> bool {
        self.stt_ready() || self.tts_voice.is_some()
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
        format!(
            "voice status (configuration check only — no model calls)\n\
             stt:      {stt}\n  {}\n  {}\n  tts:      {} (status only; no TTS backend wired)\n\
             verdict:  {}",
            line("whisper_bin  ", &self.whisper_bin, self.whisper_bin_exists),
            line(
                "whisper_model",
                &self.whisper_model,
                self.whisper_model_exists
            ),
            self.tts_voice
                .as_deref()
                .unwrap_or("not set (.env: PRIMECORTEX_TTS_VOICE)"),
            if self.stt_ready() {
                "voice.transcribe can run against the local binary"
            } else if self.any_configured() {
                "partial configuration; voice.transcribe stays Unsupported until STT is ready"
            } else {
                "no voice backend configured; voice.transcribe returns Unsupported"
            }
        )
    }

    /// JSON shape for tool output / scripting.
    #[must_use]
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "stt_ready": self.stt_ready(),
            "whisper_bin": self.whisper_bin,
            "whisper_bin_exists": self.whisper_bin_exists,
            "whisper_model": self.whisper_model,
            "whisper_model_exists": self.whisper_model_exists,
            "tts_voice": self.tts_voice,
            "tts_backend_wired": false,
        })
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
    }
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
                    "audio_path": {"type": "string", "description": "Path to the audio file (absolute or workspace-relative)."},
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
            return Err(PrimeCortexError::Unsupported(format!(
                "voice.transcribe has no local STT backend configured ({}); \
                 set both env vars to a whisper.cpp binary and model file \
                 (see `primecortex voice status`)",
                missing.join("; ")
            )));
        }
        let bin = status.whisper_bin.clone().unwrap_or_default();
        let model = status.whisper_model.clone().unwrap_or_default();

        let audio_path = if Path::new(&audio_arg).is_absolute() {
            audio_arg.clone()
        } else {
            super::path::resolve_confined(&ctx.cwd, &audio_arg)?
                .to_string_lossy()
                .into_owned()
        };
        if !Path::new(&audio_path).exists() {
            return Err(PrimeCortexError::NotFound(format!(
                "voice.transcribe: audio file {audio_path:?} does not exist"
            )));
        }

        // whisper.cpp CLI: -m <model> -f <audio> -otxt -of <tmpbase> [-l lang]
        // (+ initial prompt off, no timestamps in the text file).
        let tmp_base = std::env::temp_dir()
            .join(format!("primecortex-whisper-{}", std::process::id()))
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
            .stderr(std::process::Stdio::piped());
        if let Some(lang) = &language {
            command.args(["-l", lang]);
        }
        let output = tokio::time::timeout(
            Duration::from_secs(TRANSCRIBE_TIMEOUT_SECS),
            command.output(),
        )
        .await
        .map_err(|_| {
            PrimeCortexError::Tool(format!(
                "voice.transcribe: whisper timed out after {TRANSCRIBE_TIMEOUT_SECS}s"
            ))
        })?
        .map_err(|e| {
            PrimeCortexError::Tool(format!("voice.transcribe: cannot run whisper binary: {e}"))
        })?;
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

#[cfg(test)]
#[path = "voice_tests.rs"]
mod tests;
