use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "voice-test".into(),
    }
}

/// Remove all voice env vars while held; returns previous values.
fn clear_voice_env() -> Vec<(&'static str, Option<String>)> {
    let names = [WHISPER_BIN_ENV, WHISPER_MODEL_ENV, TTS_ENV];
    let previous: Vec<_> = names.iter().map(|n| (*n, std::env::var(n).ok())).collect();
    for name in names {
        // SAFETY: caller holds ENV_LOCK; restored before it drops.
        unsafe { std::env::remove_var(name) };
    }
    previous
}

fn restore_voice_env(previous: Vec<(&'static str, Option<String>)>) {
    for (name, value) in previous {
        // SAFETY: caller holds ENV_LOCK; restoring original values.
        unsafe {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn transcribe_without_backend_is_honest_unsupported() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = clear_voice_env();
    let tool = VoiceTranscribeTool;
    let err = tool
        .run(&ctx(), serde_json::json!({"audio_path": "x.wav"}))
        .await
        .expect_err("unconfigured transcribe must be Unsupported, never faked");
    let status = voice_status();
    let rendered = status.render();
    restore_voice_env(previous);
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    let message = format!("{err}");
    assert!(message.contains(WHISPER_BIN_ENV), "got: {message}");
    assert!(message.contains(WHISPER_MODEL_ENV), "got: {message}");
    assert!(!status.stt_ready());
    assert!(!status.any_configured());
    assert!(
        rendered.contains("no voice backend configured"),
        "got: {rendered}"
    );
    assert_eq!(tool.definition().name, "voice.transcribe");
    assert!(!tool.definition().requires_approval);
}

#[test]
#[allow(
    clippy::await_holding_lock,
    reason = "test holds the env lock for its whole body"
)]
fn status_reports_present_and_missing_files_honestly() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = clear_voice_env();
    // Fixture "present" files: this test file itself + a missing path.
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/builtins/voice.rs");
    let present = here.to_string_lossy().into_owned();
    let missing = "/definitely/missing/primecortex-whisper-test.bin".to_owned();
    // SAFETY: ENV_LOCK held; restored below.
    unsafe {
        std::env::set_var(WHISPER_BIN_ENV, &present);
        std::env::set_var(WHISPER_MODEL_ENV, &missing);
        std::env::set_var(TTS_ENV, "fixture-voice");
    }
    let status = voice_status();
    let rendered = status.render();
    restore_voice_env(previous);
    assert!(status.whisper_bin_exists);
    assert!(!status.whisper_model_exists);
    assert!(!status.stt_ready(), "model missing -> not ready, honestly");
    assert!(
        status.any_configured(),
        "TTS label set counts as configured"
    );
    assert!(rendered.contains("MISSING on disk"), "got: {rendered}");
    assert!(rendered.contains("fixture-voice"), "got: {rendered}");
    let json = status.to_json();
    assert_eq!(json["stt_ready"], serde_json::json!(false));
    assert_eq!(json["tts_backend_wired"], serde_json::json!(false));
}
