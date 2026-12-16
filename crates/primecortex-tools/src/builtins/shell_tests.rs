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
    // TOOLS-11 residuals: bare PASS names, concatenated APIKEY,
    // PGPASSFILE, and command-execution askpass/lessopen vars.
    assert!(is_secret_key("DB_PASS"));
    assert!(is_secret_key("MYSQL_PASS"));
    assert!(is_secret_key("PASS"));
    assert!(is_secret_key("PGPASSFILE"));
    assert!(is_secret_key("SOME_APIKEY"));
    assert!(is_secret_key("GIT_ASKPASS"));
    assert!(is_secret_key("SSH_ASKPASS"));
    assert!(is_secret_key("LESSOPEN"));
    assert!(!is_secret_key("COMPASS"));
}

#[test]
fn secret_key_detection_covers_connection_strings_and_aws_prefix() {
    // Substring needles: no word boundary required.
    assert!(is_secret_key("DATABASE_URL"));
    assert!(is_secret_key("PGPASSWORD"));
    assert!(is_secret_key("MYSQL_PWD"));
    assert!(is_secret_key("REDIS_URL"));
    assert!(is_secret_key("MYAPP_DATABASE_URL"));
    assert!(is_secret_key("SOME_DSN"));
    assert!(is_secret_key("DSN"));
    // Explicit names.
    assert!(is_secret_key("KUBECONFIG"));
    assert!(is_secret_key("SSH_AUTH_SOCK"));
    assert!(is_secret_key("GOOGLE_APPLICATION_CREDENTIALS"));
    assert!(is_secret_key("AWS_REGION"));
    assert!(is_secret_key("AWS_PROFILE"));
    assert!(is_secret_key("npm_config_myregistry_authtoken"));
    // Word-bounded needles stay bounded (false-positive guards).
    assert!(!is_secret_key("AUTHOR"));
    assert!(!is_secret_key("SESSIONLESS_FLAG"));
    assert!(!is_secret_key("KEYNOTE_SLIDES"));
}

#[test]
fn secret_key_detection_drops_loader_and_interpreter_injection_vars() {
    for key in [
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "LD_AUDIT",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "BASH_ENV",
        "ENV",
        "NODE_OPTIONS",
        "PYTHONSTARTUP",
        "PYTHONPATH",
        "PERL5OPT",
        "RUBYOPT",
    ] {
        assert!(is_secret_key(key), "{key} must be scrubbed");
    }
    // Unrelated variables survive.
    assert!(!is_secret_key("HOME"));
    assert!(!is_secret_key("CARGO_TARGET_DIR"));
}

#[test]
fn scrubbed_env_from_drops_credentialed_url_values() {
    let password = ["p", "w"].concat();
    let url = format!("postgres://alice:{password}@db.example.invalid:5432/app");
    let vars = [
        (
            std::ffi::OsString::from("MY_ENDPOINT"),
            std::ffi::OsString::from(url),
        ),
        (
            std::ffi::OsString::from("PLAIN_URL"),
            std::ffi::OsString::from("https://user@example.invalid/path"),
        ),
        (
            std::ffi::OsString::from("DATABASE_URL"),
            std::ffi::OsString::from("sqlite:///local.db"),
        ),
        (
            std::ffi::OsString::from("LD_PRELOAD"),
            std::ffi::OsString::from("/tmp/evil.so"),
        ),
    ];
    let env = scrubbed_env_from(vars);
    assert!(!env.contains_key("MY_ENDPOINT"), "credentialed URL leaked");
    assert!(
        env.contains_key("PLAIN_URL"),
        "passwordless URL must survive"
    );
    assert!(!env.contains_key("DATABASE_URL"));
    assert!(!env.contains_key("LD_PRELOAD"));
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

/// Cargo `--message-format=json` fixture line (minimal shape our parser
/// needs; no real cargo run involved).
fn cargo_jsonl_fixture() -> String {
    let line = serde_json::json!({
        "reason": "compiler-message",
        "message": {
            "level": "error",
            "code": {"code": "E0308", "explanation": null},
            "message": "mismatched types: expected integer, found &str",
            "spans": [{
                "file_name": "src/main.rs", "line_start": 10, "line_end": 10,
                "column_start": 5, "column_end": 9, "is_primary": true
            }],
            "children": [{
                "level": "help", "code": null,
                "message": "try converting the value", "spans": [], "children": []
            }]
        }
    })
    .to_string();
    // Same diagnostic twice: the duplicate must be deduped away.
    format!("{line}\n{line}\n")
}

#[tokio::test]
async fn shell_run_shapes_cargo_diagnostics_without_changing_exit_or_error_semantics() {
    let dir = temp_cwd("cargo-shape");
    std::fs::write(dir.join("cargo.jsonl"), cargo_jsonl_fixture()).expect("fixture");
    let tool = ShellRunTool;
    let out = tool
        .run(
            &ctx(&dir),
            serde_json::json!({"command": "cat cargo.jsonl; exit 101"}),
        )
        .await
        .expect("failing command still reports");
    // Shaping is presentation only: exit code and is_error untouched.
    assert_eq!(out.content["exit_code"], serde_json::json!(101));
    assert!(!out.is_error, "shell.run keeps its ok-envelope semantics");
    let stdout = out.content["stdout"].as_str().expect("stdout");
    assert!(
        stdout.contains(
            "error[E0308] src/main.rs:10:5: mismatched types: expected integer, \
             found &str [help: try converting the value]"
        ),
        "got: {stdout}"
    );
    assert_eq!(
        stdout.matches("mismatched types").count(),
        1,
        "duplicate must be deduped: {stdout}"
    );
    assert!(
        !stdout.contains("\"reason\""),
        "raw JSON must not leak: {stdout}"
    );
    assert!(
        stdout.contains("1 duplicate(s) removed"),
        "summary: {stdout}"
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

// ---------------------------------------------------------------------------
// Fast verify loop (pc14): pure rewrite logic + stub-recording tests.
// The stub `cargo` script records its argv and CARGO_TARGET_DIR to
// files in the workspace cwd, so no real cargo run happens.
// ---------------------------------------------------------------------------

#[test]
fn verify_filter_switch_is_explicit_opt_in_only() {
    assert!(verify_filter_enabled(Some("1")));
    assert!(verify_filter_enabled(Some(" true ")));
    assert!(verify_filter_enabled(Some("YES")));
    assert!(!verify_filter_enabled(Some("0")));
    assert!(!verify_filter_enabled(Some("")));
    assert!(!verify_filter_enabled(Some("2")));
    assert!(!verify_filter_enabled(None));
}

#[test]
fn verify_marker_strips_only_a_leading_marker() {
    assert_eq!(
        strip_verify_marker("verify: cargo test -p x"),
        Some("cargo test -p x")
    );
    assert_eq!(strip_verify_marker("verify:cargo test"), Some("cargo test"));
    assert_eq!(
        strip_verify_marker("  verify:  cargo test"),
        Some("cargo test")
    );
    assert_eq!(strip_verify_marker("cargo test -p x"), None);
    assert_eq!(strip_verify_marker("verifyx: cargo test"), None);
    assert_eq!(strip_verify_marker("echo verify: hi"), None);
}

#[test]
fn filtered_cargo_test_rewrite_is_simple_and_preserving() {
    let f = |cmd: &str, nextest: bool| filtered_cargo_test_command(cmd, nextest);
    assert_eq!(
        f("cargo test -p primecortex-tools", false).as_deref(),
        Some("cargo test --lib -p primecortex-tools")
    );
    assert_eq!(
        f("cargo test -p primecortex-tools", true).as_deref(),
        Some("cargo nextest run --lib -p primecortex-tools")
    );
    assert_eq!(f("cargo test", false).as_deref(), Some("cargo test --lib"));
    // Other arguments (and the `--` test-binary section) survive verbatim.
    assert_eq!(
        f("cargo test -p x --nocapture", false).as_deref(),
        Some("cargo test --lib -p x --nocapture")
    );
    assert_eq!(
        f("cargo test -p x -- filter_name", false).as_deref(),
        Some("cargo test --lib -p x -- filter_name")
    );
    // Existing --lib is deduplicated, all -p spellings understood,
    // and only the first package mention is kept.
    assert_eq!(
        f("cargo test --lib -p x", false).as_deref(),
        Some("cargo test --lib -p x")
    );
    assert_eq!(
        f("cargo test --package=y", false).as_deref(),
        Some("cargo test --lib -p y")
    );
    assert_eq!(
        f("cargo test -p=y", false).as_deref(),
        Some("cargo test --lib -p y")
    );
    assert_eq!(
        f("cargo test -py", false).as_deref(),
        Some("cargo test --lib -p y")
    );
    assert_eq!(
        f("cargo test -p a -p b", false).as_deref(),
        Some("cargo test --lib -p a")
    );
    assert_eq!(
        f("/usr/bin/cargo test -p x", false).as_deref(),
        Some("cargo test --lib -p x")
    );
}

#[test]
fn filtered_cargo_test_refuses_non_simple_or_complex_commands() {
    let f = |cmd: &str| filtered_cargo_test_command(cmd, false);
    assert_eq!(f("cargo check -p x"), None);
    assert_eq!(f("echo cargo test -p x"), None);
    assert_eq!(f("cargo test -p x | tail -1"), None);
    assert_eq!(f("cargo test -p x && echo ok"), None);
    assert_eq!(f("cargo test -p x; echo ok"), None);
    assert_eq!(f("cargo test -p"), None, "dangling -p must not rewrite");
    assert_eq!(f("cargo test --package="), None);
}

#[test]
fn verify_plan_requires_both_marker_and_env_for_filtering() {
    // No marker, no env: byte-identical.
    let plan = plan_verify_command("cargo test -p x", false, false);
    assert_eq!(plan.effective, "cargo test -p x");
    assert!(!plan.marked && !plan.filtered);
    // Env alone (no marker): still byte-identical — no silent scope change.
    let plan = plan_verify_command("cargo test -p x", true, false);
    assert_eq!(plan.effective, "cargo test -p x");
    assert!(!plan.marked && !plan.filtered);
    // Marker alone: marker consumed, run unfiltered.
    let plan = plan_verify_command("verify: cargo test -p x", false, false);
    assert_eq!(plan.effective, "cargo test -p x");
    assert!(plan.marked && !plan.filtered);
    // Both gates: filtered cargo-test form.
    let plan = plan_verify_command("verify: cargo test -p x", true, false);
    assert_eq!(plan.effective, "cargo test --lib -p x");
    assert!(plan.marked && plan.filtered);
    // Both gates + nextest present: nextest form.
    let plan = plan_verify_command("verify: cargo test -p x", true, true);
    assert_eq!(plan.effective, "cargo nextest run --lib -p x");
    assert!(plan.marked && plan.filtered);
    // Both gates but not a cargo test: marker consumed, rest unchanged.
    let plan = plan_verify_command("verify: echo hi", true, false);
    assert_eq!(plan.effective, "echo hi");
    assert!(plan.marked && !plan.filtered);
}

#[test]
fn shared_cargo_target_applies_only_when_explicitly_set() {
    let base = || HashMap::from([("CARGO_TARGET_DIR".to_owned(), "/user/own".to_owned())]);
    // Unset / empty: the user's inherited value passes through untouched.
    assert_eq!(
        with_shared_cargo_target(base(), None)["CARGO_TARGET_DIR"],
        "/user/own"
    );
    assert_eq!(
        with_shared_cargo_target(base(), Some(""))["CARGO_TARGET_DIR"],
        "/user/own"
    );
    assert_eq!(
        with_shared_cargo_target(base(), Some("  "))["CARGO_TARGET_DIR"],
        "/user/own"
    );
    // Explicit opt-in sets (or replaces, for this child only) the target.
    assert_eq!(
        with_shared_cargo_target(base(), Some("/shared/target"))["CARGO_TARGET_DIR"],
        "/shared/target"
    );
    let empty: HashMap<String, String> = HashMap::new();
    assert_eq!(
        with_shared_cargo_target(empty, Some("/shared/target"))["CARGO_TARGET_DIR"],
        "/shared/target"
    );
}

#[test]
fn scrubbed_env_from_keeps_harness_switches_out_of_children() {
    let vars = [
        (
            std::ffi::OsString::from("PRIMECORTEX_VERIFY_FILTER"),
            std::ffi::OsString::from("1"),
        ),
        (
            std::ffi::OsString::from("PRIMECORTEX_SHARED_CARGO_TARGET"),
            std::ffi::OsString::from("/shared/target"),
        ),
        (
            std::ffi::OsString::from("CARGO_TARGET_DIR"),
            std::ffi::OsString::from("/user/own"),
        ),
    ];
    let env = scrubbed_env_from(vars);
    assert!(!env.contains_key("PRIMECORTEX_VERIFY_FILTER"));
    assert!(!env.contains_key("PRIMECORTEX_SHARED_CARGO_TARGET"));
    assert_eq!(env["CARGO_TARGET_DIR"], "/user/own");
}

#[test]
fn path_search_finds_executable_entries() {
    let path_var = std::env::join_paths([
        std::path::Path::new("/nope"),
        std::path::Path::new("/stubbin"),
        std::path::Path::new("/bin"),
    ])
    .expect("join paths");
    assert!(path_contains_executable(
        Some(&path_var),
        "cargo-nextest",
        |p| { p == std::path::Path::new("/stubbin/cargo-nextest") }
    ));
    assert!(!path_contains_executable(
        Some(&path_var),
        "cargo-nextest",
        |_| false
    ));
    assert!(!path_contains_executable(None, "cargo-nextest", |_| true));
}

#[test]
fn definition_documents_verify_opt_in_and_final_gate() {
    let desc = ShellRunTool.definition().description;
    for needle in [
        "PRIMECORTEX_VERIFY_FILTER=1",
        "`verify:`",
        "byte-identical",
        "PRIMECORTEX_SHARED_CARGO_TARGET",
        "never replace a full test run",
        "cargo check",
        "before `cargo test`",
    ] {
        assert!(
            desc.contains(needle),
            "description lacks {needle:?}:\n{desc}"
        );
    }
}

#[cfg(unix)]
static VERIFY_ENV_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Serialises the stub tests and restores every env var they touch.
#[cfg(unix)]
struct VerifyEnvGuard {
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
impl VerifyEnvGuard {
    async fn new() -> Self {
        let lock = VERIFY_ENV_LOCK.lock().await;
        let names: [&'static str; 4] = [
            "PATH",
            VERIFY_FILTER_ENV,
            SHARED_CARGO_TARGET_ENV,
            "CARGO_TARGET_DIR",
        ];
        let saved = names
            .iter()
            .map(|n| (*n, std::env::var_os(n)))
            .collect::<Vec<_>>();
        Self { saved, _lock: lock }
    }

    fn set(&self, name: &str, value: &str) {
        // SAFETY: caller holds VERIFY_ENV_LOCK; restored on drop.
        unsafe { std::env::set_var(name, value) }
    }

    fn remove(&self, name: &str) {
        // SAFETY: caller holds VERIFY_ENV_LOCK; restored on drop.
        unsafe { std::env::remove_var(name) }
    }

    fn prepend_path(&self, dir: &std::path::Path) {
        let old = std::env::var("PATH").unwrap_or_default();
        let joined = if old.is_empty() {
            dir.display().to_string()
        } else {
            format!("{}:{old}", dir.display())
        };
        self.set("PATH", &joined);
    }
}

#[cfg(unix)]
impl Drop for VerifyEnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            // SAFETY: restoring the values saved under VERIFY_ENV_LOCK.
            unsafe {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

#[cfg(unix)]
fn write_stub_cargo(stubbin: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(stubbin).expect("stubbin");
    let script = r#"#!/bin/sh
printf '%s\n' "$@" > cargo-args.txt
printf 'CARGO_TARGET_DIR=%s\n' "${CARGO_TARGET_DIR:-__UNSET__}" > cargo-env.txt
"#;
    let cargo = stubbin.join("cargo");
    std::fs::write(&cargo, script).expect("stub cargo");
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub cargo");
}

#[cfg(unix)]
fn write_nextest_stub(stubbin: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let nextest = stubbin.join("cargo-nextest");
    std::fs::write(&nextest, "#!/bin/sh\nexit 0\n").expect("stub nextest");
    std::fs::set_permissions(&nextest, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub nextest");
}

#[cfg(unix)]
fn stub_recorded(dir: &std::path::Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(name))
        .expect("stub recording")
        .lines()
        .map(str::to_owned)
        .collect()
}

#[cfg(unix)]
async fn run_stubbed(dir: &std::path::Path, command: &str) -> ToolOutput {
    ShellRunTool
        .run(&ctx(dir), serde_json::json!({"command": command}))
        .await
        .expect("stubbed shell.run must report")
}

#[cfg(unix)]
#[tokio::test]
async fn stub_cargo_test_without_opt_in_runs_byte_identical() {
    let guard = VerifyEnvGuard::new().await;
    let dir = temp_cwd("verify-unmarked");
    let stubbin = dir.join("stubbin");
    write_stub_cargo(&stubbin);
    guard.prepend_path(&stubbin);
    guard.remove(VERIFY_FILTER_ENV);
    guard.remove(SHARED_CARGO_TARGET_ENV);
    guard.remove("CARGO_TARGET_DIR");

    let out = run_stubbed(&dir, "cargo test -p x").await;
    assert_eq!(out.content["exit_code"], serde_json::json!(0));
    assert_eq!(out.content["command"], serde_json::json!("cargo test -p x"));
    assert_eq!(
        stub_recorded(&dir, "cargo-args.txt"),
        vec!["test", "-p", "x"],
        "no --lib may be injected without opt-in"
    );
    assert_eq!(
        stub_recorded(&dir, "cargo-env.txt"),
        vec!["CARGO_TARGET_DIR=__UNSET__"]
    );
    assert!(
        out.content.get("verify_filtered").is_none(),
        "unmarked runs keep the historical output shape: {}",
        out.content
    );

    // Env switch alone (no `verify:` marker) must NOT filter either.
    guard.set(VERIFY_FILTER_ENV, "1");
    let out = run_stubbed(&dir, "cargo test -p x").await;
    assert_eq!(out.content["command"], serde_json::json!("cargo test -p x"));
    assert_eq!(
        stub_recorded(&dir, "cargo-args.txt"),
        vec!["test", "-p", "x"]
    );
    assert!(out.content.get("verify_marked").is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn stub_cargo_test_marker_needs_env_to_filter() {
    let guard = VerifyEnvGuard::new().await;
    let dir = temp_cwd("verify-filtered");
    let stubbin = dir.join("stubbin");
    write_stub_cargo(&stubbin);
    guard.prepend_path(&stubbin);
    guard.remove(SHARED_CARGO_TARGET_ENV);
    guard.remove("CARGO_TARGET_DIR");

    // Marker without env: consumed, but the run stays unfiltered.
    guard.remove(VERIFY_FILTER_ENV);
    let out = run_stubbed(&dir, "verify: cargo test -p x").await;
    assert_eq!(out.content["exit_code"], serde_json::json!(0));
    assert_eq!(out.content["command"], serde_json::json!("cargo test -p x"));
    assert_eq!(
        out.content["original_command"],
        serde_json::json!("verify: cargo test -p x")
    );
    assert_eq!(out.content["verify_marked"], serde_json::json!(true));
    assert_eq!(out.content["verify_filtered"], serde_json::json!(false));
    assert_eq!(
        stub_recorded(&dir, "cargo-args.txt"),
        vec!["test", "-p", "x"]
    );

    // Marker + PRIMECORTEX_VERIFY_FILTER=1, no nextest: filtered cargo form.
    guard.set(VERIFY_FILTER_ENV, "1");
    let out = run_stubbed(&dir, "verify: cargo test -p x").await;
    assert_eq!(
        out.content["command"],
        serde_json::json!("cargo test --lib -p x")
    );
    assert_eq!(out.content["verify_filtered"], serde_json::json!(true));
    assert_eq!(
        stub_recorded(&dir, "cargo-args.txt"),
        vec!["test", "--lib", "-p", "x"]
    );

    // Same with a cargo-nextest stub on PATH: nextest form (`cargo`
    // stub records `nextest run …` as its first arguments).
    write_nextest_stub(&stubbin);
    let out = run_stubbed(&dir, "verify: cargo test -p x").await;
    assert_eq!(
        out.content["command"],
        serde_json::json!("cargo nextest run --lib -p x")
    );
    assert_eq!(out.content["verify_filtered"], serde_json::json!(true));
    assert_eq!(
        stub_recorded(&dir, "cargo-args.txt"),
        vec!["nextest", "run", "--lib", "-p", "x"]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn stub_shared_cargo_target_reaches_child_only_when_opted_in() {
    let guard = VerifyEnvGuard::new().await;
    let dir = temp_cwd("verify-shared");
    let stubbin = dir.join("stubbin");
    write_stub_cargo(&stubbin);
    guard.prepend_path(&stubbin);
    guard.remove(VERIFY_FILTER_ENV);

    // Neither switch set: child sees no CARGO_TARGET_DIR at all.
    guard.remove(SHARED_CARGO_TARGET_ENV);
    guard.remove("CARGO_TARGET_DIR");
    let _ = run_stubbed(&dir, "cargo test -p x").await;
    assert_eq!(
        stub_recorded(&dir, "cargo-env.txt"),
        vec!["CARGO_TARGET_DIR=__UNSET__"]
    );

    // User's own CARGO_TARGET_DIR passes through unchanged.
    guard.set("CARGO_TARGET_DIR", "/user/own-target");
    let _ = run_stubbed(&dir, "cargo test -p x").await;
    assert_eq!(
        stub_recorded(&dir, "cargo-env.txt"),
        vec!["CARGO_TARGET_DIR=/user/own-target"]
    );

    // Explicit shared-target opt-in wins for this child.
    guard.set(SHARED_CARGO_TARGET_ENV, "/shared/target");
    let _ = run_stubbed(&dir, "cargo test -p x").await;
    assert_eq!(
        stub_recorded(&dir, "cargo-env.txt"),
        vec!["CARGO_TARGET_DIR=/shared/target"]
    );

    // Blank opt-in value counts as unset: user's value survives.
    guard.set(SHARED_CARGO_TARGET_ENV, "  ");
    let _ = run_stubbed(&dir, "cargo test -p x").await;
    assert_eq!(
        stub_recorded(&dir, "cargo-env.txt"),
        vec!["CARGO_TARGET_DIR=/user/own-target"]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// proc::run_capped / HeadTailBuffer regression tests (B7/B14/B17)
// ---------------------------------------------------------------------------

#[test]
fn head_tail_buffer_caps_during_reading_and_keeps_head_and_tail() {
    use crate::builtins::proc::HeadTailBuffer;
    let mut buf = HeadTailBuffer::new(10);
    buf.push(b"01234");
    buf.push(b"56789ABCDEF"); // 16 bytes total, cap 10
    let (out, truncated, total) = buf.finish();
    assert_eq!(total, 16);
    assert!(truncated);
    assert_eq!(out.len(), 10);
    // Head = first 5 bytes; tail = last 5 bytes.
    assert_eq!(&out[..5], b"01234");
    assert_eq!(&out[5..], b"BCDEF");
}

#[test]
fn head_tail_buffer_under_cap_is_byte_identical() {
    use crate::builtins::proc::HeadTailBuffer;
    let mut buf = HeadTailBuffer::new(64);
    buf.push(b"hello ");
    buf.push(b"world");
    let (out, truncated, total) = buf.finish();
    assert_eq!(out, b"hello world");
    assert!(!truncated);
    assert_eq!(total, 11);
}

#[test]
fn pid_guard_never_signals_init_or_broadcast() {
    use crate::builtins::proc::pid_is_killable;
    assert!(!pid_is_killable(0));
    assert!(!pid_is_killable(1));
    assert!(!pid_is_killable(-1));
    assert!(pid_is_killable(2));
    // kill_tree on unkillable pids must be a no-op (and return).
    crate::builtins::proc::kill_tree(1);
    crate::builtins::proc::kill_tree(0);
}

#[cfg(unix)]
#[test]
fn private_temp_dir_is_unique_and_mode_0700() {
    use std::os::unix::fs::PermissionsExt as _;
    let a =
        crate::builtins::proc::create_private_temp_dir("pc-proc-test").expect("create private dir");
    let b = crate::builtins::proc::create_private_temp_dir("pc-proc-test")
        .expect("create second private dir");
    assert_ne!(a, b, "temp dirs must be unique per call");
    for dir in [&a, &b] {
        let mode = std::fs::metadata(dir)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "dir {} mode {mode:o}", dir.display());
    }
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
}

#[cfg(not(windows))]
#[tokio::test]
async fn run_capped_bounds_memory_on_loud_child() {
    // ~2 MiB of stdout with a 64 KiB cap: retained bytes stay bounded,
    // head and tail survive, totals count every byte, exit code kept.
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg("printf 'HEADMARK'; head -c 2000000 /dev/zero | tr '\\0' 'x'; printf 'TAILMARK'")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let capped = crate::builtins::proc::run_capped(
        cmd,
        crate::builtins::proc::CapConfig::with_max_bytes(
            std::time::Duration::from_secs(10),
            64 * 1024,
        ),
    )
    .await
    .expect("run_capped");
    assert!(capped.success(), "status: {}", capped.status);
    assert!(!capped.timed_out);
    assert!(capped.stdout_truncated);
    assert_eq!(capped.stdout.len(), 64 * 1024);
    assert!(capped.stdout.starts_with(b"HEADMARK"), "head retained");
    assert!(capped.stdout.ends_with(b"TAILMARK"), "tail retained");
    assert_eq!(capped.stdout_total_bytes, 2_000_016);
}

#[cfg(not(windows))]
#[tokio::test]
async fn run_capped_timeout_kills_and_returns_partial() {
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg("printf before-sleep; sleep 30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let capped = crate::builtins::proc::run_capped(
        cmd,
        crate::builtins::proc::CapConfig::new(std::time::Duration::from_secs(1)),
    )
    .await
    .expect("run_capped timeout must report, not hang");
    assert!(capped.timed_out);
    assert_eq!(capped.exit_code(), None);
    assert_eq!(capped.stdout, b"before-sleep");
}

/// Regression (T50): `contains_word` advanced `search = start + 1`,
/// which lands inside a multi-byte char when the needle starts at
/// one (`xäxä` / needle `ä`): on 3264747 this panicked with
/// "start byte index 2 is not a char boundary; it is inside 'ä'".
#[test]
fn contains_word_offset_inside_multibyte_does_not_panic() {
    assert!(!contains_word("xäxä", "ä"));
    assert!(contains_word("_KEY_", "KEY"));
}
