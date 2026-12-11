use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::path::Path;
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

static ENV_LOCK: Mutex<()> = Mutex::new(());

const MEDIA_ENV_NAMES: &[&str] = &[
    IMAGE_CMD_ENV,
    VISION_BASE_URL_ENV,
    VISION_API_KEY_ENV,
    VISION_MODEL_ENV,
];

fn clear_media_env() -> Vec<(&'static str, Option<String>)> {
    let previous: Vec<_> = MEDIA_ENV_NAMES
        .iter()
        .map(|n| (*n, std::env::var(n).ok()))
        .collect();
    for name in MEDIA_ENV_NAMES {
        // SAFETY: caller holds ENV_LOCK; restored before it drops.
        unsafe { std::env::remove_var(name) };
    }
    previous
}

fn restore_media_env(previous: Vec<(&'static str, Option<String>)>) {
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

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pc-media-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

#[test]
fn command_template_substitution_is_pinned() {
    let argv = build_command("my-gen --out {output} {prompt}", "a cat", "/tmp/x.png");
    assert_eq!(argv, vec!["my-gen", "--out", "/tmp/x.png", "a cat"]);
    // No placeholder: prompt is appended as one argv element.
    let argv = build_command("my-gen -o {output}", "a cat", "/tmp/x.png");
    assert_eq!(argv, vec!["my-gen", "-o", "/tmp/x.png", "a cat"]);
    // Embedded placeholder inside a larger token.
    let argv = build_command("my-gen --file={output}", "p", "/tmp/x.png");
    assert_eq!(argv, vec!["my-gen", "--file=/tmp/x.png", "p"]);
}

#[test]
fn vision_request_body_and_reply_extraction_are_pinned() {
    let cfg = VisionConfig {
        base_url: "http://127.0.0.1:9/v1".to_owned(),
        api_key: "k".to_owned(),
        model: "vision-model".to_owned(),
    };
    let body = vision_request_body(&cfg, "was ist das?", "data:image/png;base64,AAAA");
    assert_eq!(body["model"], serde_json::json!("vision-model"));
    assert_eq!(body["messages"][0]["role"], serde_json::json!("user"));
    assert_eq!(
        body["messages"][0]["content"][0]["text"],
        serde_json::json!("was ist das?")
    );
    assert_eq!(
        body["messages"][0]["content"][1]["type"],
        serde_json::json!("image_url")
    );
    let reply = serde_json::json!({
        "choices": [{"message": {"role": "assistant", "content": "ein Bild"}}]
    });
    assert_eq!(extract_vision_text(&reply).as_deref(), Some("ein Bild"));
    assert_eq!(extract_vision_text(&serde_json::json!({})), None);
    assert_eq!(
        extract_vision_text(&serde_json::json!({"choices": []})),
        None
    );
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn generate_without_backend_is_honest_unsupported() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = clear_media_env();
    let tool = ImageGenerateTool;
    let ctx = ToolContext {
        cwd: temp_dir("gen-none").to_string_lossy().into_owned(),
        session_id: "media-test".into(),
    };
    let err = tool
        .run(&ctx, serde_json::json!({"prompt": "a cat"}))
        .await
        .expect_err("unconfigured generate must be Unsupported, never faked");
    restore_media_env(previous);
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(format!("{err}").contains(IMAGE_CMD_ENV), "got: {err}");
    assert_eq!(tool.definition().name, "image.generate");
    assert!(tool.definition().requires_approval);
    assert!(
        tool.definition().mutates,
        "image.generate writes a file -> mutates"
    );
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn analyze_without_endpoint_is_honest_unsupported() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = clear_media_env();
    let tool = VisionAnalyzeTool;
    let ctx = ToolContext {
        cwd: temp_dir("vision-none").to_string_lossy().into_owned(),
        session_id: "media-test".into(),
    };
    let err = tool
        .run(
            &ctx,
            serde_json::json!({"path": "x.png", "prompt": "was ist das?"}),
        )
        .await
        .expect_err("unconfigured vision must be Unsupported, never faked");
    restore_media_env(previous);
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    let message = format!("{err}");
    assert!(message.contains(VISION_BASE_URL_ENV), "got: {message}");
    assert!(message.contains(VISION_API_KEY_ENV), "got: {message}");
    assert!(message.contains("image.read"), "got: {message}");
    assert_eq!(tool.definition().name, "vision.analyze");
    assert!(!tool.definition().requires_approval);
}

/// Tiny valid PNG (1x1) bytes for the stub + vision-negative checks.
fn png_1x1() -> Vec<u8> {
    // Signature + IHDR(1x1, 8-bit RGBA) — enough for the magic-byte
    // detector and the dimension parser; CRCs are not verified there.
    let mut v = Vec::new();
    v.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    v.extend_from_slice(&[0, 0, 0, 13]);
    v.extend_from_slice(b"IHDR");
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&1u32.to_be_bytes());
    v.extend_from_slice(&[8, 6, 0, 0, 0]);
    v.extend_from_slice(&[0, 0, 0, 0]);
    v
}

#[cfg(unix)]
fn write_stub_gen(dir: &Path) -> std::path::PathBuf {
    // Stub generator: honors `--out <path>` by writing the 1x1 PNG
    // header bytes via printf octal escapes (sh builtins only).
    let stub = dir.join("stub-gen");
    let script = "#!/bin/sh\n\
        out=\"\"\n\
        prev=\"\"\n\
        for a in \"$@\"; do if [ \"$prev\" = \"--out\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\n\
        printf '\\211PNG\\r\\n\\032\\n\\000\\000\\000\\015IHDR\\000\\000\\000\\001\\000\\000\\000\\001\\010\\006\\000\\000\\000\\000\\000\\000\\000' > \"$out\"\n";
    std::fs::write(&stub, script).expect("write stub");
    let mut perms = std::fs::metadata(&stub).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");
    stub
}

#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn generate_with_stub_backend_writes_a_real_png() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = clear_media_env();
    let dir = temp_dir("gen-stub");
    let stub = write_stub_gen(&dir);
    // SAFETY: ENV_LOCK held; restored below.
    unsafe {
        std::env::set_var(
            IMAGE_CMD_ENV,
            format!("{} --out {{output}} {{prompt}}", stub.display()),
        );
    }
    let tool = ImageGenerateTool;
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "media-stub".into(),
    };
    let out = tool
        .run(
            &ctx,
            serde_json::json!({"prompt": "a red cat", "output_path": "cat.png"}),
        )
        .await
        .expect("stub generator must produce a PNG");
    restore_media_env(previous);
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["format"], serde_json::json!("png"));
    assert_eq!(out.content["width"], serde_json::json!(1));
    let written = dir.join("cat.png");
    assert!(written.is_file());
    let bytes = std::fs::read(&written).expect("read png");
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn generate_rejects_non_image_stub_output() {
    // build_command + detect_image pinned together: a stub that writes
    // text must be rejected by the tool (covered end-to-end by the
    // magic check in run()); here we pin that detect_image returns
    // None for text so the rejection path is real.
    assert!(detect_image(b"hello, not an image").is_none());
    assert!(detect_image(&png_1x1()).is_some());
}

#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn generate_timeout_is_an_error_not_a_success() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = clear_media_env();
    let dir = temp_dir("gen-timeout");
    let stub = dir.join("stub-sleep");
    std::fs::write(&stub, "#!/bin/sh\nsleep 5\n").expect("write stub");
    let mut perms = std::fs::metadata(&stub).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");
    // SAFETY: ENV_LOCK held; restored below.
    unsafe {
        std::env::set_var(
            IMAGE_CMD_ENV,
            format!("{} --out {{output}} {{prompt}}", stub.display()),
        );
    }
    let tool = ImageGenerateTool;
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "media-timeout".into(),
    };
    let err = tool
        .run(
            &ctx,
            serde_json::json!({"prompt": "a cat", "output_path": "cat.png", "timeout_seconds": 1}),
        )
        .await
        .expect_err("generate timeout must be an error, never an ok payload");
    restore_media_env(previous);
    assert!(
        matches!(err, PrimeCortexError::Tool(_)) && format!("{err}").contains("timed out"),
        "got: {err:?}"
    );
    assert!(
        !dir.join("cat.png").exists(),
        "no partial image may remain after a timeout"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
