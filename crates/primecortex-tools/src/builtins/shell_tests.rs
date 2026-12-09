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
}
