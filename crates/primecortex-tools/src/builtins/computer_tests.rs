use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn ctx(cwd: &str) -> ToolContext {
    ToolContext {
        cwd: cwd.to_owned(),
        session_id: "computer-test".into(),
    }
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir =
        std::env::temp_dir().join(format!("pc-computer-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir.canonicalize().expect("canonical")
}

#[test]
fn screenshot_command_template_substitution_is_pinned() {
    let argv = build_screenshot_command("my-shot --out {output}", "/tmp/x.png");
    assert_eq!(argv, vec!["my-shot", "--out", "/tmp/x.png"]);
    let argv = build_screenshot_command("my-shot", "/tmp/x.png");
    assert_eq!(argv, vec!["my-shot", "/tmp/x.png"]);
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn screenshot_without_env_is_honest_unsupported() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = std::env::var(SCREENSHOT_CMD_ENV).ok();
    // SAFETY: ENV_LOCK held; restored below.
    unsafe { std::env::remove_var(SCREENSHOT_CMD_ENV) };
    let tool = ComputerScreenshotTool;
    let dir = temp_dir("none");
    let err = tool
        .run(&ctx(&dir.to_string_lossy()), serde_json::json!({}))
        .await
        .expect_err("unconfigured screenshot must be Unsupported, never faked");
    // SAFETY: ENV_LOCK held; restoring original value.
    unsafe {
        match previous {
            Some(v) => std::env::set_var(SCREENSHOT_CMD_ENV, v),
            None => std::env::remove_var(SCREENSHOT_CMD_ENV),
        }
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    let message = format!("{err}");
    assert!(message.contains(SCREENSHOT_CMD_ENV), "got: {message}");
    assert!(message.contains("fakes no GUI"), "got: {message}");
    assert_eq!(tool.definition().name, "computer.screenshot");
    assert!(tool.definition().requires_approval);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn click_and_type_are_always_honest_unsupported() {
    let dir = temp_dir("hooks");
    let click = ComputerClickTool;
    let err = click
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"x": 10, "y": 20}),
        )
        .await
        .expect_err("click must never fake a GUI click");
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(format!("{err}").contains("fakes none"), "got: {err}");
    assert!(format!("{err}").contains("will not pretend"), "got: {err}");
    assert_eq!(click.definition().name, "computer.click");
    assert!(click.definition().requires_approval);

    let typer = ComputerTypeTool;
    let err = typer
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"text": "hallo"}),
        )
        .await
        .expect_err("type must never fake GUI typing");
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert_eq!(typer.definition().name, "computer.type");
    assert!(typer.definition().requires_approval);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn write_stub_shot(dir: &std::path::Path) -> std::path::PathBuf {
    // Stub screenshot tool: honors `--out <path>` by writing the same
    // 1x1 PNG header bytes as the media tests.
    let stub = dir.join("stub-shot");
    let script = "#!/bin/sh\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"--out\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\nprintf '\\211PNG\\r\\n\\032\\n\\000\\000\\000\\015IHDR\\000\\000\\000\\001\\000\\000\\000\\001\\010\\006\\000\\000\\000\\000\\000\\000\\000' > \"$out\"\n";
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
async fn screenshot_with_stub_tool_writes_a_real_png() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = std::env::var(SCREENSHOT_CMD_ENV).ok();
    let dir = temp_dir("stub");
    let stub = write_stub_shot(&dir);
    // SAFETY: ENV_LOCK held; restored below.
    unsafe {
        std::env::set_var(
            SCREENSHOT_CMD_ENV,
            format!("{} --out {{output}}", stub.display()),
        );
    }
    let tool = ComputerScreenshotTool;
    let out = tool
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"output_path": "shot.png"}),
        )
        .await
        .expect("stub screenshot tool must produce a PNG");
    // SAFETY: ENV_LOCK held; restoring original value.
    unsafe {
        match previous {
            Some(v) => std::env::set_var(SCREENSHOT_CMD_ENV, v),
            None => std::env::remove_var(SCREENSHOT_CMD_ENV),
        }
    }
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["format"], serde_json::json!("png"));
    let written = dir.join("shot.png");
    assert!(written.is_file());
    let bytes = std::fs::read(&written).expect("read png");
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    let _ = std::fs::remove_dir_all(&dir);
}
