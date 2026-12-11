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
    let previous_display = std::env::var("DISPLAY").ok();
    let previous_wayland = std::env::var("WAYLAND_DISPLAY").ok();
    // SAFETY: ENV_LOCK held; restored below. Clearing the display
    // vars too keeps auto-detection from finding a host backend.
    unsafe {
        std::env::remove_var(SCREENSHOT_CMD_ENV);
        std::env::remove_var("DISPLAY");
        std::env::remove_var("WAYLAND_DISPLAY");
    }
    let tool = ComputerScreenshotTool::without_backend();
    let dir = temp_dir("none");
    let err = tool
        .run(&ctx(&dir.to_string_lossy()), serde_json::json!({}))
        .await
        .expect_err("unconfigured screenshot must be Unsupported, never faked");
    // SAFETY: ENV_LOCK held; restoring original values.
    unsafe {
        match previous {
            Some(v) => std::env::set_var(SCREENSHOT_CMD_ENV, v),
            None => std::env::remove_var(SCREENSHOT_CMD_ENV),
        }
        match previous_display {
            Some(v) => std::env::set_var("DISPLAY", v),
            None => std::env::remove_var("DISPLAY"),
        }
        match previous_wayland {
            Some(v) => std::env::set_var("WAYLAND_DISPLAY", v),
            None => std::env::remove_var("WAYLAND_DISPLAY"),
        }
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    let message = format!("{err}");
    assert!(message.contains(SCREENSHOT_CMD_ENV), "got: {message}");
    assert!(message.contains("fakes no GUI"), "got: {message}");
    assert!(message.contains("grim"), "got: {message}");
    assert!(message.contains("WAYLAND_DISPLAY"), "got: {message}");
    assert!(message.contains("DISPLAY"), "got: {message}");
    assert_eq!(tool.definition().name, "computer.screenshot");
    assert!(tool.definition().requires_approval);
    assert!(
        tool.definition().mutates,
        "computer.screenshot writes a PNG -> mutates"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn click_and_type_without_backend_are_honest_unsupported() {
    let dir = temp_dir("hooks");
    let click = ComputerClickTool::without_backend();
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
    assert!(format!("{err}").contains("xdotool"), "got: {err}");
    assert!(format!("{err}").contains("DISPLAY"), "got: {err}");
    assert_eq!(click.definition().name, "computer.click");
    assert!(click.definition().requires_approval);
    assert!(
        click.definition().mutates,
        "computer.click mutates (desktop effect)"
    );

    let typer = ComputerTypeTool::without_backend();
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
    assert!(
        typer.definition().mutates,
        "computer.type mutates (desktop effect)"
    );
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
    let tool = ComputerScreenshotTool::new();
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

#[test]
fn screenshot_autodetect_tables_are_pinned() {
    // No display -> nothing, regardless of PATH.
    assert_eq!(
        detect_screenshot_backend_with(None, None, Some("/usr/bin")),
        None
    );
    assert_eq!(
        detect_screenshot_backend_with(Some(""), Some(""), Some("/usr/bin")),
        None
    );
    // Wayland set but grim not on the (empty) PATH -> nothing.
    assert_eq!(
        detect_screenshot_backend_with(Some("wayland-1"), None, Some("")),
        None
    );
    // X11 set but no scrot/import on the empty PATH -> nothing.
    assert_eq!(
        detect_screenshot_backend_with(None, Some(":0"), Some("")),
        None
    );
}

#[cfg(unix)]
#[test]
fn screenshot_autodetect_finds_grim_scrot_import_in_order() {
    let dir = temp_dir("detect");
    let grim = dir.join("grim");
    let scrot = dir.join("scrot");
    let import = dir.join("import");
    for tool in [&grim, &scrot, &import] {
        std::fs::write(tool, "#!/bin/sh\nexit 0\n").expect("write stub tool");
        let mut perms = std::fs::metadata(tool).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(tool, perms).expect("chmod");
    }
    let path = dir.to_string_lossy().into_owned();
    // Wayland + grim wins over X11 tools.
    let backend = detect_screenshot_backend_with(Some("wayland-1"), Some(":0"), Some(&path))
        .expect("wayland grim backend");
    assert_eq!(
        backend,
        ScreenshotBackend::Grim {
            bin: grim.to_string_lossy().into_owned()
        }
    );
    assert_eq!(backend.kind_label(), "grim");
    assert_eq!(
        backend.argv("/tmp/x.png"),
        vec![backend.bin(), "/tmp/x.png".to_owned()]
    );
    // X11 only: scrot wins over import.
    let backend =
        detect_screenshot_backend_with(None, Some(":0"), Some(&path)).expect("x11 scrot backend");
    assert_eq!(
        backend,
        ScreenshotBackend::Scrot {
            bin: scrot.to_string_lossy().into_owned()
        }
    );
    assert_eq!(backend.kind_label(), "scrot");
    assert_eq!(
        backend.argv("/tmp/x.png"),
        vec![backend.bin(), "/tmp/x.png".to_owned()]
    );
    // Remove scrot: import is the X11 fallback with its real argv.
    std::fs::remove_file(&scrot).expect("remove scrot stub");
    let backend =
        detect_screenshot_backend_with(None, Some(":0"), Some(&path)).expect("x11 import backend");
    assert_eq!(
        backend,
        ScreenshotBackend::Import {
            bin: import.to_string_lossy().into_owned()
        }
    );
    assert_eq!(backend.kind_label(), "import");
    assert_eq!(
        backend.argv("/tmp/x.png"),
        vec![
            backend.bin(),
            "-window".to_owned(),
            "root".to_owned(),
            "/tmp/x.png".to_owned()
        ]
    );
    // Wayland display alone never enables scrot/import.
    assert_eq!(
        detect_screenshot_backend_with(Some("wayland-1"), None, Some(&path)),
        Some(ScreenshotBackend::Grim {
            bin: grim.to_string_lossy().into_owned()
        })
    );
    std::fs::remove_file(&grim).expect("remove grim stub");
    assert_eq!(
        detect_screenshot_backend_with(Some("wayland-1"), None, Some(&path)),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn write_stub_tool(dir: &std::path::Path, name: &str, script: &str) -> std::path::PathBuf {
    let stub = dir.join(name);
    // Write + sync + close before returning: exec'ing a just-written
    // script can otherwise race writeback and fail with ETXTBSY
    // (os error 26) under parallel test load.
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&stub).expect("create stub tool");
        file.write_all(script.as_bytes()).expect("write stub tool");
        file.sync_all().expect("sync stub tool");
    }
    let mut perms = std::fs::metadata(&stub).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod");
    stub
}

#[cfg(unix)]
#[tokio::test]
async fn screenshot_with_autodetected_grim_stub_writes_a_real_png() {
    // Forced-backend seam with the auto-detected grim shape:
    // `grim <out>` writes the PNG to its single positional argument.
    let dir = temp_dir("grim");
    let stub = write_stub_tool(
        &dir,
        "grim",
        "#!/bin/sh\nfor last; do :; done\nprintf '\\211PNG\\r\\n\\032\\n\\000\\000\\000\\015IHDR\\000\\000\\000\\001\\000\\000\\000\\001\\010\\006\\000\\000\\000\\000\\000\\000\\000' > \"$last\"\n",
    );
    let tool = ComputerScreenshotTool::with_backend(ScreenshotBackend::Grim {
        bin: stub.to_string_lossy().into_owned(),
    });
    let out = tool
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"output_path": "shot.png"}),
        )
        .await
        .expect("stub grim must produce a PNG");
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["format"], serde_json::json!("png"));
    assert_eq!(out.content["backend"], serde_json::json!("grim"));
    let written = dir.join("shot.png");
    assert!(written.is_file());
    assert!(
        std::fs::read(&written)
            .expect("read png")
            .starts_with(b"\x89PNG\r\n\x1a\n")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn xdotool_argv_tables_and_detection_are_pinned() {
    assert_eq!(
        click_argv("/usr/bin/xdotool", 10, 20, 1),
        vec!["/usr/bin/xdotool", "mousemove", "10", "20", "click", "1"]
    );
    assert_eq!(
        click_argv("/usr/bin/xdotool", -5, 7, 3),
        vec!["/usr/bin/xdotool", "mousemove", "-5", "7", "click", "3"]
    );
    assert_eq!(
        type_argv("/usr/bin/xdotool", "héllo --world"),
        vec![
            "/usr/bin/xdotool",
            "type",
            "--clearmodifiers",
            "--",
            "héllo --world"
        ]
    );
    let dir = temp_dir("xdotool-detect");
    let stub = write_stub_tool(&dir, "xdotool", "#!/bin/sh\nexit 0\n");
    let path = dir.to_string_lossy().into_owned();
    // DISPLAY set + xdotool on PATH -> found.
    assert_eq!(
        detect_xdotool_with(Some(":0"), Some(&path)),
        Some(stub.to_string_lossy().into_owned())
    );
    // No DISPLAY -> never, even with xdotool present.
    assert_eq!(detect_xdotool_with(None, Some(&path)), None);
    assert_eq!(detect_xdotool_with(Some(""), Some(&path)), None);
    // DISPLAY set but empty PATH -> nothing.
    assert_eq!(detect_xdotool_with(Some(":0"), Some("")), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn click_and_type_with_stub_xdotool_record_argv() {
    // Stub xdotool appends every argv element (one per line) to
    // xdotool-argv.txt in its cwd (the workspace dir), so the test
    // pins the exact real CLI shape without a desktop.
    let dir = temp_dir("xdotool-run");
    let stub = write_stub_tool(
        &dir,
        "xdotool",
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> xdotool-argv.txt; done\n",
    );
    let bin = stub.to_string_lossy().into_owned();
    let side = || {
        std::fs::read_to_string(dir.join("xdotool-argv.txt"))
            .expect("stub xdotool must have recorded its argv")
    };
    let click = ComputerClickTool::with_xdotool(bin.clone());
    assert!(click.definition().mutates);
    assert!(click.definition().requires_approval);
    let out = click
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"x": 10, "y": 20}),
        )
        .await
        .expect("stub xdotool click must succeed");
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["backend"], serde_json::json!("xdotool"));
    assert_eq!(out.content["x"], serde_json::json!(10));
    assert_eq!(out.content["button"], serde_json::json!(1));
    assert_eq!(side(), "mousemove\n10\n20\nclick\n1\n");
    std::fs::remove_file(dir.join("xdotool-argv.txt")).expect("clear side file");

    let typer = ComputerTypeTool::with_xdotool(bin.clone());
    assert!(typer.definition().mutates);
    let out = typer
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"text": "héllo welt"}),
        )
        .await
        .expect("stub xdotool type must succeed");
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content["chars"], serde_json::json!(10));
    assert_eq!(side(), "type\n--clearmodifiers\n--\nhéllo welt\n");
    std::fs::remove_file(dir.join("xdotool-argv.txt")).expect("clear side file");

    // The length cap still applies before anything spawns.
    let long = "x".repeat(MAX_TYPE_CHARS + 1);
    let err = typer
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"text": long}),
        )
        .await
        .expect_err("over-cap type text must be refused before spawning");
    assert!(
        matches!(err, PrimeCortexError::InvalidInput(_)),
        "got: {err:?}"
    );
    assert!(!dir.join("xdotool-argv.txt").exists(), "nothing may spawn");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn screenshot_timeout_is_an_error_and_runner_reports_timeouts() {
    // End-to-end: a sleeping screenshot backend with a 1s budget is
    // an Err (never an ok payload) and leaves no partial PNG.
    let dir = temp_dir("shot-timeout");
    let stub = write_stub_tool(&dir, "grim-sleep", "#!/bin/sh\nsleep 5\n");
    let tool = ComputerScreenshotTool::with_backend(ScreenshotBackend::Grim {
        bin: stub.to_string_lossy().into_owned(),
    });
    let err = tool
        .run(
            &ctx(&dir.to_string_lossy()),
            serde_json::json!({"output_path": "shot.png", "timeout_seconds": 1}),
        )
        .await
        .expect_err("screenshot timeout must be an error, never an ok payload");
    assert!(
        matches!(err, PrimeCortexError::Tool(_)) && format!("{err}").contains("timed out"),
        "got: {err:?}"
    );
    assert!(!dir.join("shot.png").exists(), "no partial PNG may remain");

    // The shared runner (click/type/screenshot) reports timeouts
    // faithfully, which each caller maps to Err above.
    let run = run_local_command(
        "computer.click",
        &["sleep".to_owned(), "5".to_owned()],
        &dir.to_string_lossy(),
        1,
    )
    .await
    .expect("runner must report its timeout, not hang");
    assert!(run.timed_out && !run.success, "got: {run:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
