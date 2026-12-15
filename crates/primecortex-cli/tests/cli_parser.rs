// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Binary-level CLI parser tests (T8B/C12): strict exit-2 errors,
//! per-subcommand `--help`, positional-count validation, gateway
//! `--allow-any-sender`/`--approve-all` gates, and preservation of
//! every documented valid invocation (README examples + the
//! Dirigent ACP start command `primecortex serve --acp`).
//!
//! These spawn the real binary with a fresh temp `--data-dir` and a
//! key-free environment (fake provider only, no network).

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_primecortex"))
}

fn temp_data(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-cli-parser-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir temp data dir");
    dir
}

const AMBIENT_ENV: &[&str] = &[
    "PRIMECORTEX_API_KEY",
    "PRIMECORTEX_DATA_DIR",
    "PRIMECORTEX_TELEGRAM_BOT_TOKEN",
    "PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS",
    "PRIMECORTEX_DISCORD_BOT_TOKEN",
    "PRIMECORTEX_DISCORD_ALLOWED_CHANNELS",
    "PRIMECORTEX_DISCORD_ALLOWED_USERS",
    "PRIMECORTEX_SLACK_BOT_TOKEN",
    "PRIMECORTEX_SLACK_SIGNING_SECRET",
    "PRIMECORTEX_SLACK_ALLOWED_CHANNELS",
    "PRIMECORTEX_SLACK_ALLOWED_USERS",
    "PRIMECORTEX_WHATSAPP_TOKEN",
    "PRIMECORTEX_WHATSAPP_PHONE_ID",
    "PRIMECORTEX_WHATSAPP_VERIFY_TOKEN",
    "PRIMECORTEX_WHATSAPP_APP_SECRET",
    "PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS",
    "PRIMECORTEX_NEXTCLOUD_URL",
    "PRIMECORTEX_NEXTCLOUD_ALLOWED_ROOMS",
    "PRIMECORTEX_NEXTCLOUD_ALLOWED_USERS",
];

fn base_cmd() -> Command {
    let mut cmd = Command::new(bin());
    for var in AMBIENT_ENV {
        cmd.env_remove(var);
    }
    // Commands without `--data-dir` must not fall back to
    // `<cwd>/primecortex-data` inside the crate: give every spawn a
    // private cwd and default data dir under the temp dir.
    let sandbox = std::env::temp_dir().join(format!("pc-cli-parser-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&sandbox);
    cmd.env("PRIMECORTEX_DATA_DIR", sandbox.join("data"))
        .env("XDG_DATA_HOME", sandbox.join("xdg"))
        .current_dir(&sandbox);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn run(data: &Path, args: &[&str]) -> Output {
    base_cmd()
        .args(args)
        .args(["--data-dir", data.to_str().expect("utf8 path")])
        .output()
        .expect("spawn primecortex")
}

fn run_env(data: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = base_cmd();
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.args(args)
        .args(["--data-dir", data.to_str().expect("utf8 path")])
        .output()
        .expect("spawn primecortex")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn exit_code(out: &Output) -> i32 {
    out.status.code().expect("exit code (not signalled)")
}

#[test]
fn invalid_numeric_flag_values_exit_2_naming_the_flag() {
    let data = temp_data("numeric");
    // Space form (the original C12 case: `--port abc` silently defaulted).
    let out = run(&data, &["web", "--port", "abc"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("--port"), "{}", stderr(&out));
    // Equals form.
    let out = run(&data, &["doctor", "--limit=abc"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("--limit"), "{}", stderr(&out));
    // Missing value at the end of the args (no --data-dir appended here).
    let out = base_cmd()
        .args(["web", "--port"])
        .output()
        .expect("spawn primecortex");
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("--port"), "{}", stderr(&out));
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn unknown_flags_exit_2_consistently() {
    let data = temp_data("unknown");
    // Pre-validated command.
    let out = run(&data, &["run", "--bogus-flag", "hi"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("--bogus-flag"), "{}", stderr(&out));
    // Handler-parsed command (sessions parses flags itself).
    let out = run(&data, &["sessions", "list", "--bogus-flag"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("--bogus-flag"), "{}", stderr(&out));
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn subcommand_help_prints_that_subcommands_usage() {
    let data = temp_data("help");
    let out = run(&data, &["run", "--help"]);
    assert_eq!(exit_code(&out), 0, "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("run \"<prompt>\""),
        "{}",
        stdout(&out)
    );
    assert!(!stdout(&out).contains("telegram"), "only run usage");

    let out = run(&data, &["web", "--help"]);
    assert_eq!(exit_code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("[--port"), "{}", stdout(&out));

    let out = run(&data, &["sessions", "--help"]);
    assert_eq!(exit_code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("sessions list"), "{}", stdout(&out));

    // `help <cmd>` spelling.
    let out = run(&data, &["help", "web"]);
    assert_eq!(exit_code(&out), 0, "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("[--port"), "{}", stdout(&out));

    // Top-level --help still prints the full usage.
    let out = run(&data, &["--help"]);
    assert_eq!(exit_code(&out), 0, "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("usage: primecortex"),
        "{}",
        stdout(&out)
    );
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn positional_counts_are_validated_with_subcommand_usage() {
    let data = temp_data("positional");
    // `web` previously ignored positionals (composed `web web` worked).
    let out = run(&data, &["web", "extra"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("[--port"), "{}", stderr(&out));

    // repl takes at most one session id.
    let out = run(&data, &["repl", "one", "two"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("repl"), "{}", stderr(&out));

    // run needs a prompt.
    let out = run(&data, &["run"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    assert!(stderr(&out).contains("run"), "{}", stderr(&out));

    // Gateway commands take no positionals (validated before any
    // allowlist/env handling).
    let out = run(&data, &["telegram", "extra"]);
    assert_eq!(exit_code(&out), 2, "stderr: {}", stderr(&out));
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn gateway_wildcard_and_approve_all_gates_refuse_to_start() {
    let data = temp_data("gateway-gates");
    // '*' allowlist without --allow-any-sender.
    let out = run_env(
        &data,
        &["discord"],
        &[("PRIMECORTEX_DISCORD_ALLOWED_CHANNELS", "*")],
    );
    assert!(!out.status.success(), "stdout: {}", stdout(&out));
    assert!(
        stderr(&out).contains("--allow-any-sender"),
        "{}",
        stderr(&out)
    );

    // Gateway --approve-all without the remote-exec acknowledgement.
    let out = run_env(
        &data,
        &["discord", "--approve-all"],
        &[
            ("PRIMECORTEX_DISCORD_ALLOWED_CHANNELS", "chan-1"),
            ("PRIMECORTEX_DISCORD_BOT_TOKEN", "fake-token"),
        ],
    );
    assert!(!out.status.success(), "stdout: {}", stdout(&out));
    assert!(
        stderr(&out).contains("--i-understand-remote-exec"),
        "{}",
        stderr(&out)
    );
    assert!(stderr(&out).contains("chan-1"), "{}", stderr(&out));

    // WhatsApp without the (mandatory) app secret refuses to start.
    let out = run_env(
        &data,
        &["whatsapp"],
        &[
            ("PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS", "49170123456"),
            ("PRIMECORTEX_WHATSAPP_TOKEN", "fake-token"),
            ("PRIMECORTEX_WHATSAPP_PHONE_ID", "12345"),
            ("PRIMECORTEX_WHATSAPP_VERIFY_TOKEN", "verify-me"),
        ],
    );
    assert!(!out.status.success(), "stdout: {}", stdout(&out));
    assert!(
        stderr(&out).contains("PRIMECORTEX_WHATSAPP_APP_SECRET"),
        "{}",
        stderr(&out)
    );
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn documented_valid_invocations_keep_working() {
    let data = temp_data("valid");
    // README: `primecortex run --fake "say ready"`.
    let out = run(&data, &["run", "--fake", "say ready"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("ready"), "{}", stdout(&out));

    // Literal prompt after the `--` separator still parses as prompt.
    let out = run(&data, &["run", "--fake", "--", "--help"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));

    // README: `primecortex --help` covered above; `--version`.
    let out = run(&data, &["--version"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));
    assert!(stdout(&out).contains("primecortex"), "{}", stdout(&out));

    // README: `primecortex doctor` runs to completion and prints
    // its report. CLI-7: the exit code is honest — 1 when the
    // report contains a problem verdict (e.g. no usable browser
    // binary on this host), 0 when clean; both complete the run.
    let out = run(&data, &["doctor"]);
    assert!(
        exit_code(&out) == 0 || exit_code(&out) == 1,
        "doctor must complete, stderr: {}",
        stderr(&out)
    );
    assert!(
        stdout(&out).contains("primecortex doctor"),
        "{}",
        stdout(&out)
    );

    // `primecortex models [--fake]`.
    let out = run(&data, &["models", "--fake"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));

    // `primecortex sessions list` on a fresh dir.
    let out = run(&data, &["sessions", "list"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));

    // `primecortex voice status`.
    let out = run(&data, &["voice", "status"]);
    assert!(out.status.success(), "stderr: {}", stderr(&out));

    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn dirigent_acp_start_command_is_accepted() {
    // `primecortex serve --acp` (and bare `acp`) must keep working:
    // the process starts, announces readiness on stderr, and stays
    // in the serve loop instead of exiting with a usage error.
    let data = temp_data("acp");
    for args in [&["serve", "--acp"][..], &["acp"][..]] {
        let mut child = base_cmd()
            .args(args)
            .args(["--data-dir", data.to_str().expect("path")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn acp server");
        // stdin stays open (no EOF): a serving ACP process blocks on
        // read instead of exiting; a usage error would exit at once.
        std::thread::sleep(std::time::Duration::from_secs(2));
        let still_running = child.try_wait().expect("try_wait").is_none();
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            still_running,
            "primecortex {args:?} exited immediately instead of serving ACP"
        );
    }
    let _ = std::fs::remove_dir_all(&data);
}
