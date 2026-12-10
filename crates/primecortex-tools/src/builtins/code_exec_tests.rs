use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "code-exec-test".into(),
    }
}

#[test]
fn snippet_argv_dispatches_known_languages() {
    assert_eq!(
        snippet_argv("python", "print(1)").expect("python"),
        ["python3", "-c", "print(1)"]
    );
    assert_eq!(
        snippet_argv("python3", "x").expect("python3"),
        ["python3", "-c", "x"]
    );
    assert_eq!(
        snippet_argv("sh", "echo hi").expect("sh"),
        ["sh", "-c", "echo hi"]
    );
    assert_eq!(
        snippet_argv("node", "1+1").expect("node"),
        ["node", "-e", "1+1"]
    );
    assert!(snippet_argv("ruby", "puts 1").is_none());
    assert!(snippet_argv("", "x").is_none());
}

#[test]
fn code_exec_definition_is_approval_gated() {
    let def = CodeExecTool.definition();
    assert_eq!(def.name, "code.exec");
    assert!(def.requires_approval, "code.exec must require approval");
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_without_sandbox_is_honest_unsupported_and_runs_nothing() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SANDBOX_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(SANDBOX_ENV) };
    let tool = CodeExecTool;
    let err = tool
        .run(
            &ctx(),
            serde_json::json!({"code": "print('must-not-run')", "language": "python"}),
        )
        .await
        .expect_err("unconfigured code.exec must be Unsupported, never faked");
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(
        format!("{err}").contains(SANDBOX_ENV),
        "must name the env var to set, got: {err}"
    );
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_missing_sandbox_binary_is_unsupported() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SANDBOX_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var(SANDBOX_ENV, "/nonexistent/pc-no-such-sandbox") };
    let err = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "echo hi", "language": "sh"}),
        )
        .await
        .expect_err("missing sandbox binary must be Unsupported");
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    } else {
        // SAFETY: still under ENV_LOCK; clearing our own test value.
        unsafe { std::env::remove_var(SANDBOX_ENV) };
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(format!("{err}").contains("does not exist"), "got: {err}");
}

#[tokio::test]
async fn code_exec_rejects_unknown_language_before_sandbox_check() {
    let err = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "x", "language": "cobol"}),
        )
        .await
        .expect_err("unknown language must fail");
    assert!(
        matches!(err, PrimeCortexError::InvalidInput(_)),
        "got: {err:?}"
    );
    assert!(format!("{err}").contains("cobol"), "got: {err}");
}

#[tokio::test]
async fn code_exec_rejects_empty_code() {
    let err = CodeExecTool
        .run(&ctx(), serde_json::json!({"code": "   "}))
        .await
        .expect_err("empty code must fail");
    assert!(
        matches!(err, PrimeCortexError::InvalidInput(_)),
        "got: {err:?}"
    );
}

/// With a configured launcher, the snippet really runs (through a
/// pass-through test "sandbox" that just execs argv — used only to
/// prove the plumbing: temp workdir, scrubbed env, caps, timeout).
/// On Unix the fixture is a tiny shell script written into a temp dir.
#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_runs_through_configured_launcher() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = ENV_LOCK.lock().expect("env lock");
    let dir = std::env::temp_dir().join(format!("pc-codeexec-fixture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let launcher = dir.join("pass-through-sandbox.sh");
    // Convention: <launcher> <workdir> <interpreter argv...>
    std::fs::write(
        &launcher,
        "#!/bin/sh\nworkdir=\"$1\"\nshift\ncd \"$workdir\" || exit 99\nexec \"$@\"\n",
    )
    .expect("write launcher");
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
        .expect("chmod launcher");

    let previous = std::env::var(SANDBOX_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var(SANDBOX_ENV, launcher.to_string_lossy().into_owned()) };

    let out = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "printf sandbox-ran-from-tmp; pwd | grep -q primecortex-codeexec-", "language": "sh", "timeout_seconds": 10}),
        )
        .await;

    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    } else {
        // SAFETY: still under ENV_LOCK; clearing our own test value.
        unsafe { std::env::remove_var(SANDBOX_ENV) };
    }
    let _ = std::fs::remove_dir_all(&dir);

    let out = out.expect("configured launcher must run the snippet");
    assert!(!out.is_error, "got: {}", out.content);
    assert_eq!(out.content["exit_code"], serde_json::json!(0));
    assert_eq!(
        out.content["stdout"],
        serde_json::json!("sandbox-ran-from-tmp")
    );
}
