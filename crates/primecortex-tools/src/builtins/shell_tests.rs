use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_cwd(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-shell-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.canonicalize().expect("canonical temp dir")
}

fn ctx(cwd: &std::path::Path) -> ToolContext {
    ToolContext {
        cwd: cwd.to_string_lossy().into_owned(),
        session_id: "test-session".into(),
    }
}

#[test]
fn secret_key_detection_covers_common_shapes_without_monkey_panic() {
    assert!(is_secret_key("OPENAI_API_KEY"));
    assert!(is_secret_key("GITHUB_TOKEN"));
    assert!(is_secret_key("MY_SECRET"));
    assert!(is_secret_key("db_password"));
    assert!(is_secret_key("AWS_SESSION_TOKEN"));
    assert!(is_secret_key("PRIMECORTEX_INTERNAL"));
    assert!(!is_secret_key("MONKEY"));
    assert!(!is_secret_key("TURKEY"));
    assert!(!is_secret_key("PATH"));
    assert!(!is_secret_key("KEYBOARD_LAYOUT"));
}

#[tokio::test]
async fn runs_command_and_reports_exit_code() {
    let dir = temp_cwd("run");
    let tool = ShellRunTool;
    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"command": "printf hello-from-shell"}),
        )
        .await
        .expect("shell must succeed");
    assert_eq!(out.content["stdout"], serde_json::json!("hello-from-shell"));
    assert_eq!(out.content["exit_code"], serde_json::json!(0));
    assert_eq!(out.content["timed_out"], serde_json::json!(false));

    let out = tool
        .run(&ctx(&dir), serde_json::json!({"command": "exit 3"}))
        .await
        .expect("failing command still reports");
    assert_eq!(out.content["exit_code"], serde_json::json!(3));

    std::fs::create_dir_all(dir.join("sub")).expect("fixture");
    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"command": "pwd", "cwd": "sub"}),
        )
        .await
        .expect("sub cwd must succeed");
    assert_eq!(out.content["cwd"], serde_json::json!("sub"));
    let err = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"command": "true", "cwd": "../outside"}),
        )
        .await
        .expect_err("cwd escape must fail");
    assert!(matches!(err, PrimeCortexError::PermissionDenied(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn times_out_and_truncates_output() {
    let dir = temp_cwd("timeout");
    let tool = ShellRunTool;
    let start = std::time::Instant::now();
    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"command": "sleep 10", "timeout_seconds": 1}),
        )
        .await
        .expect("timeout must report, not hang");
    assert!(start.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(out.content["timed_out"], serde_json::json!(true));
    assert_eq!(out.content["exit_code"], serde_json::Value::Null);

    let out = tool
            .run(
                &ctx(&dir),
                serde_json::json!({
                    "command": "python3 -c \"print('x' * 100000)\" 2>/dev/null || head -c 50000 /dev/zero | tr '\\0' 'x'"
                }),
            )
            .await
            .expect("verbose command must report");
    let stdout = out.content["stdout"].as_str().expect("stdout");
    assert!(
        stdout.contains("truncated"),
        "got {} chars",
        stdout.chars().count()
    );
    assert_eq!(out.content["truncated"], serde_json::json!(true));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn definition_requires_approval() {
    let def = ShellRunTool.definition();
    assert_eq!(def.name, "shell.run");
    assert!(def.requires_approval);
    assert!(
        def.mutates,
        "shell.run executes in the workspace -> mutates"
    );
}

#[cfg(unix)]
fn pid_alive(pid: i32) -> bool {
    // `kill -0 <pid>` succeeds iff the process exists (and we may
    // signal it); a reaped orphan is gone, a survivor is not.
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(unix)]
#[tokio::test]
async fn cancel_kills_grandchildren_not_just_the_leader() {
    // The shell backgrounds a `sleep` grandchild in its own process
    // group, records its pid, then waits. Aborting the tool future
    // (the agent-cancel path) must kill the WHOLE group via
    // kill_on_drop + the drop guard — the grandchild must not
    // survive as an orphan.
    let dir = temp_cwd("cancel");
    let pidfile = dir.join("grandchild.pid");
    let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
    let cwd = dir.to_string_lossy().into_owned();
    let handle = tokio::spawn(async move {
        let ctx = crate::ToolContext {
            cwd,
            session_id: "test-session".into(),
        };
        ShellRunTool
            .run(&ctx, serde_json::json!({"command": command}))
            .await
    });
    // Wait until the grandchild exists and recorded its pid.
    let mut grandchild: Option<i32> = None;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = text.trim().parse::<i32>()
            && pid > 1
        {
            grandchild = Some(pid);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let grandchild = grandchild.expect("grandchild must have recorded its pid");
    assert!(
        pid_alive(grandchild),
        "grandchild must be alive before cancel"
    );

    handle.abort();
    let _ = handle.await;

    let mut dead = false;
    for _ in 0..100 {
        if !pid_alive(grandchild) {
            dead = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    // Cleanup regardless (a survivor would otherwise linger 30s).
    let _ = std::process::Command::new("kill")
        .args(["-9", &grandchild.to_string()])
        .status();
    assert!(
        dead,
        "grandchild {grandchild} survived tool-future cancellation (orphan)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
