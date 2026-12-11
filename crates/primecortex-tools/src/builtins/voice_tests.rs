use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "voice-test".into(),
    }
}

/// Voice env vars these tests touch (TTS bins + whisper), cleared
/// under the lock and restored afterwards. `PATH` is deliberately
/// NOT in this list anymore: mutating the process-global `PATH`
/// races with parallel tests that spawn `git` (they failed with
/// "No such file or directory" when a voice test emptied `PATH`).
/// Backend selection in tests goes through the injectable seams
/// (`detect_tts_backend_with`, `VoiceSpeakTool::with_backend` /
/// `without_backend`) instead.
const VOICE_ENV_NAMES: &[&str] = &[
    WHISPER_BIN_ENV,
    WHISPER_MODEL_ENV,
    TTS_ENV,
    TTS_ESPEAK_BIN_ENV,
    TTS_PIPER_BIN_ENV,
    TTS_PIPER_MODEL_ENV,
    TTS_FLITE_BIN_ENV,
];

/// Remove all voice env vars while held; returns previous values.
fn clear_voice_env() -> Vec<(&'static str, Option<String>)> {
    let previous: Vec<_> = VOICE_ENV_NAMES
        .iter()
        .map(|n| (*n, std::env::var(n).ok()))
        .collect();
    for name in VOICE_ENV_NAMES {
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
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    // A real espeak/piper may exist on the host; only the STT side
    // and the verdict wording depend on env state alone. The stub
    // env is cleared, so detection walks the real PATH — assert the
    // invariant that holds either way: tts_ready mirrors whether a
    // backend was detected, and the render mentions it honestly.
    assert_eq!(status.tts_ready(), status.tts_backend.is_some());
    assert!(
        rendered.contains("voice.transcribe") || rendered.contains("voice backends"),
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
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = clear_voice_env();
    // Fixture "present" files: this test file itself + a missing path.
    let here = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/builtins/voice.rs");
    let present = here.to_string_lossy().into_owned();
    let missing = "/definitely/missing/primecortex-whisper-test.bin".to_owned();
    // SAFETY: ENV_LOCK held; restored below. PATH is untouched:
    // detection on the real PATH may or may not find a backend.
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
    // tts_ready/tts_backend must mirror the detection result, never
    // a hardcoded false (a host with espeak installed reports it).
    assert_eq!(json["tts_ready"], serde_json::json!(status.tts_ready()));
    if status.tts_ready() {
        assert!(json["tts_backend"].is_object(), "got: {json}");
        assert!(rendered.contains("ready ("), "got: {rendered}");
    } else {
        assert_eq!(json["tts_backend"], serde_json::json!(null));
        assert!(rendered.contains("not found"), "got: {rendered}");
    }
    // The injectable core with an empty PATH detects nothing,
    // without touching the process-global PATH.
    assert_eq!(detect_tts_backend_with(Some("")), None);
    assert_eq!(detect_tts_backend_with(None), None);
}

#[tokio::test]
async fn speak_without_backend_is_honest_unsupported() {
    // Forced-none seam: no PATH mutation, race-free against the
    // parallel git-spawning tests.
    let tool = VoiceSpeakTool::without_backend();
    let err = tool
        .run(
            &ctx(),
            serde_json::json!({"text": "hallo", "output_path": "x.wav"}),
        )
        .await
        .expect_err("speak with no backend must be Unsupported, never faked");
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    let message = format!("{err}");
    assert!(message.contains("espeak"), "got: {message}");
    assert!(message.contains("piper"), "got: {message}");
    assert!(message.contains("flite"), "got: {message}");
    assert!(message.contains(TTS_FLITE_BIN_ENV), "got: {message}");
    assert_eq!(tool.definition().name, "voice.speak");
    assert!(!tool.definition().requires_approval);
    assert!(
        tool.definition().mutates,
        "voice.speak writes a WAV file -> mutates"
    );
}

#[test]
fn speak_argv_tables_are_pinned() {
    let wav = Path::new("/tmp/out.wav");
    let espeak = TtsBackend::Espeak {
        bin: "/usr/bin/espeak-ng".to_owned(),
    };
    let argv = speak_argv(&espeak, wav, "Hallo Welt");
    assert_eq!(
        argv,
        vec!["/usr/bin/espeak-ng", "-w", "/tmp/out.wav", "Hallo Welt"]
    );
    let piper = TtsBackend::Piper {
        bin: "/usr/bin/piper".to_owned(),
        model: "/models/de.onnx".to_owned(),
    };
    let argv = speak_argv(&piper, wav, "Hallo Welt");
    assert_eq!(
        argv,
        vec![
            "/usr/bin/piper",
            "--model",
            "/models/de.onnx",
            "--output-file",
            "/tmp/out.wav"
        ]
    );
    let flite = TtsBackend::Flite {
        bin: "/usr/bin/flite".to_owned(),
    };
    let argv = speak_argv(&flite, wav, "Hallo Welt");
    assert_eq!(
        argv,
        vec!["/usr/bin/flite", "-t", "Hallo Welt", "-o", "/tmp/out.wav"]
    );
    assert_eq!(flite.kind_label(), "flite");
    assert_eq!(flite.bin(), "/usr/bin/flite");
    assert_eq!(flite.describe(), "flite at /usr/bin/flite");
    assert_eq!(
        flite.to_json(),
        serde_json::json!({"kind": "flite", "bin": "/usr/bin/flite"})
    );
    assert!(looks_like_wav(b"RIFF....WAVEfmt "));
    assert!(!looks_like_wav(b"NOTAWAV........"));
}

#[cfg(unix)]
fn make_stub_flite(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    // Stub that mimics the flite `-t <text> -o <out>` contract:
    // writes a tiny valid-looking WAV (RIFF header) to the argument
    // after `-o` and the spoken text after `-t` to a side file next
    // to the stub binary (`$0.txt` dirname), so tests can pin the
    // exact argv shape regardless of the spawn cwd.
    let stub = dir.join("flite");
    let script = "#!/bin/sh\nout=\"\"\ntext=\"\"\nprev=\"\"\nfor a in \"$@\"; do case \"$prev\" in -o) out=\"$a\";; -t) text=\"$a\";; esac; prev=\"$a\"; done\nprintf '%s' \"$text\" > \"$(dirname \"$0\")/flite-text.txt\"\nprintf 'RIFF\\0\\0\\0\\0WAVEfmt%28s' '' > \"$out\"\n";
    std::fs::write(&stub, script).expect("write stub");
    let mut perms = std::fs::metadata(&stub).expect("stub meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod stub");
    stub
}

#[cfg(unix)]
fn make_stub_espeak(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    // Stub that mimics the espeak `-w <out>` contract: writes a tiny
    // valid-looking WAV (RIFF header) to the argument after `-w`.
    let stub = dir.join("espeak-ng");
    let script = "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-w\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\nprintf 'RIFF\\0\\0\\0\\0WAVEfmt%28s' '' > \"$out\"\n";
    std::fs::write(&stub, script).expect("write stub");
    let mut perms = std::fs::metadata(&stub).expect("stub meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod stub");
    stub
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pc-voice-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

#[cfg(unix)]
#[tokio::test]
async fn speak_with_stub_backend_writes_a_wav() {
    // Forced-backend seam: never depends on a real TTS binary and
    // never mutates PATH.
    let dir = temp_dir("speak");
    let stub = make_stub_espeak(&dir);
    let backend = TtsBackend::Espeak {
        bin: stub.to_string_lossy().into_owned(),
    };
    let tool = VoiceSpeakTool::with_backend(backend.clone());
    let ctx2 = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "voice-speak-stub".into(),
    };
    let out = tool
        .run(
            &ctx2,
            serde_json::json!({"text": "Hallo aus dem Test", "output_path": "out.wav"}),
        )
        .await
        .expect("stub espeak must synthesize");
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["backend"], serde_json::json!("espeak"));
    assert_eq!(out.content["wav_magic_ok"], serde_json::json!(true));
    assert!(out.content["bytes"].as_u64().unwrap_or(0) > 0);
    let wav_path = dir.join("out.wav");
    assert!(wav_path.is_file(), "WAV must exist at {wav_path:?}");
    let head = std::fs::read(&wav_path).expect("read wav");
    assert!(looks_like_wav(&head), "stub WAV must carry the RIFF header");
    // Detection core finds the stub on an injected PATH.
    let detected = detect_tts_backend_with(Some(dir.to_string_lossy().as_ref()));
    assert_eq!(detected, Some(backend));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn speak_rejects_output_path_escape() {
    let dir = temp_dir("escape");
    let stub = make_stub_espeak(&dir);
    let tool = VoiceSpeakTool::with_backend(TtsBackend::Espeak {
        bin: stub.to_string_lossy().into_owned(),
    });
    let ctx2 = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "voice-escape".into(),
    };
    let err = tool
        .run(
            &ctx2,
            serde_json::json!({"text": "x", "output_path": "../escape.wav"}),
        )
        .await
        .expect_err("cwd escape must be refused");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn detect_flite_on_injected_path_and_env_wins() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = clear_voice_env();
    let dir = temp_dir("flite-detect");
    let stub = make_stub_flite(&dir);
    let expected = TtsBackend::Flite {
        bin: stub.to_string_lossy().into_owned(),
    };
    // PATH lookup on the injected PATH finds the stub as third backend.
    let detected = detect_tts_backend_with(Some(dir.to_string_lossy().as_ref()));
    assert_eq!(detected, Some(expected.clone()));
    // Empty PATH detects nothing (no espeak/piper/flite on it).
    assert_eq!(detect_tts_backend_with(Some("")), None);
    // Explicit env bin wins over an empty PATH.
    // SAFETY: ENV_LOCK held; restored below.
    unsafe { std::env::set_var(TTS_FLITE_BIN_ENV, stub.to_string_lossy().as_ref()) };
    let detected_env = detect_tts_backend_with(Some(""));
    restore_voice_env(previous);
    assert_eq!(detected_env, Some(expected));
    // A missing explicit env bin falls through to PATH (here: none).
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn speak_with_stub_flite_writes_a_wav_and_passes_text() {
    // Forced-backend seam: never depends on a real flite binary and
    // never mutates PATH. The stub records the `-t` text and writes
    // a RIFF WAV to the `-o` path — the real flite CLI contract.
    let dir = temp_dir("flite-speak");
    let stub = make_stub_flite(&dir);
    let tool = VoiceSpeakTool::with_backend(TtsBackend::Flite {
        bin: stub.to_string_lossy().into_owned(),
    });
    let ctx2 = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "voice-flite-stub".into(),
    };
    let out = tool
        .run(
            &ctx2,
            serde_json::json!({"text": "Hallo aus flite", "output_path": "out.wav"}),
        )
        .await
        .expect("stub flite must synthesize");
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["backend"], serde_json::json!("flite"));
    assert_eq!(out.content["wav_magic_ok"], serde_json::json!(true));
    assert!(out.content["bytes"].as_u64().unwrap_or(0) > 0);
    let wav_path = dir.join("out.wav");
    assert!(wav_path.is_file(), "WAV must exist at {wav_path:?}");
    let head = std::fs::read(&wav_path).expect("read wav");
    assert!(looks_like_wav(&head), "stub WAV must carry the RIFF header");
    // voice.speak spawns without a cwd override (inherits the
    // test process cwd, not the workspace dir), so the stub's side
    // file is written next to the stub binary itself: the `-t`
    // argument carried the exact spoken text.
    let spoken = std::fs::read_to_string(dir.join("flite-text.txt")).expect("text side file");
    assert_eq!(spoken, "Hallo aus flite");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn write_voice_stub(dir: &Path, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let stub = dir.join(name);
    std::fs::write(&stub, script).expect("write stub");
    let mut perms = std::fs::metadata(&stub).expect("stub meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod stub");
    stub
}

#[cfg(unix)]
#[tokio::test]
async fn speak_timeout_is_an_error_not_a_success() {
    let dir = temp_dir("speak-timeout");
    let stub = write_voice_stub(&dir, "espeak-timeout", "#!/bin/sh\nsleep 5\n");
    let tool = VoiceSpeakTool::with_backend(TtsBackend::Espeak {
        bin: stub.to_string_lossy().into_owned(),
    });
    let ctx2 = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "voice-timeout".into(),
    };
    let err = tool
        .run(
            &ctx2,
            serde_json::json!({"text": "hallo", "output_path": "out.wav", "timeout_seconds": 1}),
        )
        .await
        .expect_err("speak timeout must be an error, never an ok payload");
    assert!(
        matches!(err, PrimeCortexError::Tool(_)) && format!("{err}").contains("timed out"),
        "got: {err:?}"
    );
    assert!(!dir.join("out.wav").exists(), "no partial WAV may remain");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn speak_non_wav_and_empty_outputs_are_errors() {
    // Backend exits 0 but writes (a) garbage bytes, (b) an empty
    // file: both must be errors with the file removed — never a
    // success-shaped `wav_magic_ok` report.
    let cases: [(&str, &str); 2] = [
        (
            "garbage",
            "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-w\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\nprintf 'not a wav at all' > \"$out\"\n",
        ),
        (
            "empty",
            "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-w\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\n: > \"$out\"\n",
        ),
    ];
    for (tag, script) in cases {
        let dir = temp_dir(&format!("speak-{tag}"));
        let stub = write_voice_stub(&dir, &format!("espeak-{tag}"), script);
        let tool = VoiceSpeakTool::with_backend(TtsBackend::Espeak {
            bin: stub.to_string_lossy().into_owned(),
        });
        let ctx2 = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "voice-bad-wav".into(),
        };
        let err = tool
            .run(
                &ctx2,
                serde_json::json!({"text": "hallo", "output_path": "out.wav"}),
            )
            .await
            .expect_err("non-WAV/empty backend output must be an error");
        assert!(
            matches!(err, PrimeCortexError::Tool(_)) && format!("{err}").contains("no valid WAV"),
            "{tag}: got: {err:?}"
        );
        assert!(
            !dir.join("out.wav").exists(),
            "{tag}: bad WAV must be removed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn transcribe_confines_to_workspace_and_scrubs_env() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = clear_voice_env();
    let previous_key = std::env::var("PRIMECORTEX_API_KEY").ok();
    let dir = temp_dir("transcribe");
    std::fs::write(dir.join("clip.wav"), b"fake audio").expect("audio fixture");
    std::fs::write(dir.join("model.bin"), b"fake model").expect("model fixture");
    let env_record = dir.join("whisper-env.txt");
    let script = format!(
        "#!/bin/sh\nenv > \"{}\"\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"-of\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\nprintf 'hello transcript\\n' > \"$out.txt\"\n",
        env_record.display()
    );
    let stub = write_voice_stub(&dir, "whisper-stub", &script);
    // SAFETY: ENV_LOCK held; all restored below.
    unsafe {
        std::env::set_var(WHISPER_BIN_ENV, stub.to_string_lossy().as_ref());
        std::env::set_var(
            WHISPER_MODEL_ENV,
            dir.join("model.bin").to_string_lossy().into_owned(),
        );
        std::env::set_var("PRIMECORTEX_API_KEY", "fake-secret-for-test");
    }
    let ctx2 = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "voice-transcribe-stub".into(),
    };
    let tool = VoiceTranscribeTool;

    // Outside-workspace inputs are refused by confinement before
    // any spawn (absolute passthrough is gone).
    for outside in ["/etc/hosts", "../outside.wav"] {
        let err = tool
            .run(&ctx2, serde_json::json!({"audio_path": outside}))
            .await
            .expect_err("outside-workspace audio must be refused");
        assert!(
            matches!(err, PrimeCortexError::PermissionDenied(_)),
            "{outside}: got: {err:?}"
        );
    }

    let out = tool
        .run(&ctx2, serde_json::json!({"audio_path": "clip.wav"}))
        .await
        .expect("stub whisper must transcribe the confined clip");
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["text"], serde_json::json!("hello transcript"));

    let recorded = std::fs::read_to_string(&env_record).expect("whisper env record");
    restore_voice_env(previous);
    // SAFETY: still under ENV_LOCK; restoring the original value.
    unsafe {
        match previous_key {
            Some(v) => std::env::set_var("PRIMECORTEX_API_KEY", v),
            None => std::env::remove_var("PRIMECORTEX_API_KEY"),
        }
    }
    assert!(
        !recorded.contains("PRIMECORTEX_API_KEY") && !recorded.contains("fake-secret-for-test"),
        "whisper child env must be scrubbed, recorded:\n{recorded}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
