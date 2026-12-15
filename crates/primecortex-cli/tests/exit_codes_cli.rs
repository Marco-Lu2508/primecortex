// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Binary-level exit-code contracts (W5 CLI-11/24/35): usage errors
//! exit 2 from every command family, unknown help topics exit 2,
//! `--help <cmd>` prints that command's line, and a `-h` token after
//! a prompt no longer hijacks `run` into printing usage.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_primecortex"))
}

fn temp_data(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!("pc-w5-exit-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir temp data");
    dir
}

fn run(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .env_remove("PRIMECORTEX_API_KEY")
        .env_remove("PRIMECORTEX_CONFIG")
        .env_remove("PRIMECORTEX_DATA_DIR")
        .stdin(Stdio::null())
        .output()
        .expect("spawn primecortex")
}

fn code(out: &Output) -> Option<i32> {
    out.status.code()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// CLI-24 (+ CLI-11): missing/invalid arguments exit 2 uniformly
/// across auth/sessions/harness/vault/schedule/repl/tui/goal.
#[test]
fn usage_errors_exit_2_everywhere() {
    let dir = temp_data("usage");
    let d = dir.to_str().expect("utf8 data dir");
    let cases: Vec<Vec<&str>> = vec![
        vec!["auth", "bogus"],
        vec!["sessions", "show", "--data-dir", d],
        vec!["sessions", "show", "bogus-id", "--data-dir", d],
        vec!["sessions", "delete", "--data-dir", d],
        vec!["harness", "show", "--data-dir", d],
        vec!["harness", "rollback", "--data-dir", d],
        vec!["vault", "bogus", "--data-dir", d],
        vec!["a2a", "discover"],
        vec![
            "schedule",
            "add",
            "lbl",
            "not-a-cron",
            "UTC",
            "hi",
            "--data-dir",
            d,
        ],
        vec!["repl", "bogus-id", "--fake", "--data-dir", d],
        vec!["tui", "bogus-id", "--data-dir", d],
        vec!["goal", "clear", "bogus-id", "--data-dir", d],
        vec!["goal", "show", "bogus-id", "--data-dir", d],
        vec!["oauth", "start", "--data-dir", d],
        vec!["oauth", "bogus", "--data-dir", d],
    ];
    for args in cases {
        let out = run(&args);
        assert_eq!(
            code(&out),
            Some(2),
            "{args:?} must exit 2, got {:?}; stdout={} stderr={}",
            code(&out),
            stdout(&out),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// CLI-11: `goal clear bogus` must not clear the most-recent
/// session's goal (covered above via exit 2); a well-formed id
/// still resolves (unknown ids are a loud load error, exit 1).
#[test]
fn goal_show_with_unknown_wellformed_id_errors_not_fallthrough() {
    let dir = temp_data("goal");
    let d = dir.to_str().expect("utf8");
    let id = "00000000-0000-0000-0000-000000000001";
    let out = run(&["goal", "show", id, "--data-dir", d]);
    assert_eq!(code(&out), Some(1), "stdout={}", stdout(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

/// CLI-35: `help <unknown>` / `--help <unknown>` exit 2 (not the
/// full usage at exit 0), while `--help <cmd>` prints its line.
#[test]
fn help_topics_exit_codes() {
    let out = run(&["help", "bogus-command"]);
    assert_eq!(
        code(&out),
        Some(2),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(&["--help", "bogus-command"]);
    assert_eq!(code(&out), Some(2));
    for args in [["--help", "run"], ["help", "run"]] {
        let out = run(&args);
        assert_eq!(code(&out), Some(0), "{args:?} stdout={}", stdout(&out));
        assert!(
            stdout(&out).contains("run \"<prompt>\""),
            "{args:?} must print the run line: {}",
            stdout(&out)
        );
    }
}

/// CLI-35: `run "<prompt>" -h` runs the prompt instead of printing
/// usage and exiting 0.
#[test]
fn dash_h_after_prompt_runs_instead_of_help() {
    let dir = temp_data("dashh");
    let d = dir.to_str().expect("utf8");
    let out = run(&["run", "--fake", "--data-dir", d, "say hello", "-h"]);
    let text = stdout(&out);
    assert_eq!(
        code(&out),
        Some(0),
        "stdout={text} stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("[usage:"), "fake turn ran: {text}");
    assert!(!text.starts_with("usage:"), "not hijacked by help: {text}");
    let _ = std::fs::remove_dir_all(&dir);
}
