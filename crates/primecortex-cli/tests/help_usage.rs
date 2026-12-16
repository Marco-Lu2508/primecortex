// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `--help`/`-h` never runs anything (W5 T43): for every command
//! path in [`primecortex_cli::command_paths::COMMAND_PATHS`] —
//! enumerated from that table, which a unit test drift-checks
//! against the binary dispatcher's match arms — `<path> --help`
//! and `<path> -h` must exit 0, print non-empty usage naming the
//! command, and leave a temp cwd and temp data dir byte-for-byte
//! unchanged (no stores opened, no files created).
//!
//! The one deliberate exception is `run` (CLI-35): a help token
//! *after* the prompt positional is prompt text, so
//! `run --fake "say hello" -h` still runs the turn; `run --help`
//! and `-h` before any prompt still print usage, and
//! `run -- -h` passes a literal `-h` prompt. See
//! `run_help_rule_is_exact` below and the `run` line in the
//! binary's usage text.

use primecortex_cli::command_paths::COMMAND_PATHS;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

mod common;

/// Per-case bound: a help invocation must exit at once. On timeout
/// the guarded child is killed and reaped and the case fails with
/// its args named (never a hung suite).
const CASE_TIMEOUT: Duration = Duration::from_secs(10);

/// Env vars removed so an ambient value can never point a (buggy,
/// help-ignoring) handler at a real dir or make it call a network.
const AMBIENT_ENV: &[&str] = &[
    "PRIMECORTEX_API_KEY",
    "PRIMECORTEX_BASE_URL",
    "PRIMECORTEX_CONFIG",
    "PRIMECORTEX_MODEL",
    "PRIMECORTEX_PROVIDER",
    "PRIMECORTEX_VAULT_DIR",
    "PRIMECORTEX_TELEGRAM_BOT_TOKEN",
    "PRIMECORTEX_DISCORD_BOT_TOKEN",
    "PRIMECORTEX_SLACK_BOT_TOKEN",
    "PRIMECORTEX_WHATSAPP_TOKEN",
    "GITHUB_TOKEN",
];

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_primecortex"))
}

/// Fresh temp root with `cwd/` and `data/` subdirs; returns
/// `(root, cwd, data)`.
fn temp_root(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!(
        "pc-help-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let cwd = root.join("cwd");
    let data = root.join("data");
    std::fs::create_dir_all(&cwd).expect("mkdir temp cwd");
    std::fs::create_dir_all(&data).expect("mkdir temp data dir");
    (root, cwd, data)
}

/// Recursive sorted listing of `dir` as `relpath/` for dirs and
/// `relpath:<len>` for files (relative, so snapshots compare
/// across the before/after calls on the same dir).
fn snapshot(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .expect("read temp dir")
            .map(|e| e.expect("dir entry").path())
            .collect();
        entries.sort();
        for path in entries {
            let rel = path
                .strip_prefix(base)
                .expect("entry under base")
                .to_path_buf();
            if path.is_dir() {
                out.push(format!("{}/", rel.display()));
                walk(base, &path, out);
            } else {
                let len = std::fs::metadata(&path).expect("metadata").len();
                out.push(format!("{}:{len}", rel.display()));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out
}

/// Spawn the binary in `cwd` with every data-dir fallback pointed
/// at the temp `data` dir, run it bounded by [`CASE_TIMEOUT`], and
/// return its output. Panics naming `args` on timeout.
fn run_bounded(cwd: &Path, data: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(bin());
    for var in AMBIENT_ENV {
        cmd.env_remove(var);
    }
    cmd.env("PRIMECORTEX_DATA_DIR", data)
        .env("XDG_DATA_HOME", data.join("xdg"))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(args);
    common::try_output_timed(&mut cmd, CASE_TIMEOUT)
        .unwrap_or_else(|| panic!("{args:?} did not exit within {CASE_TIMEOUT:?}"))
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// One table case: `<path> <token> --data-dir <data>` exits 0,
/// prints usage naming every path element (the meta spellings
/// print the full usage), and changes nothing on disk.
fn assert_help_case(cwd: &Path, data: &Path, path: &[&str], token: &str) {
    let data_text = data.to_str().expect("utf8 data dir");
    let mut args: Vec<&str> = path.to_vec();
    args.extend([token, "--data-dir", data_text]);
    let before_cwd = snapshot(cwd);
    let before_data = snapshot(data);
    let out = run_bounded(cwd, data, &args);
    let text = stdout(&out);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{args:?} must exit 0; stdout={text} stderr={}",
        stderr(&out)
    );
    assert_eq!(
        snapshot(cwd),
        before_cwd,
        "{args:?} must not create/modify files in the temp cwd"
    );
    assert_eq!(
        snapshot(data),
        before_data,
        "{args:?} must not create/modify files in the temp data dir"
    );
    assert!(
        text.contains("usage:"),
        "{args:?} must print usage to stdout: {text}"
    );
    if path == ["help"] || path == ["--help"] || path == ["-h"] {
        assert!(
            text.contains("usage: primecortex"),
            "{args:?} (meta) must print the full usage: {text}"
        );
    } else {
        for element in path {
            assert!(
                text.contains(element),
                "{args:?} usage must name {element:?}: {text}"
            );
        }
    }
}

/// The orchestrator's reproduced case (T43): on bd113f7,
/// `bench harness --help` ran the fake bench and wrote
/// `results/results.jsonl`. With `--bank`/`--out` pointed at the
/// temp cwd it must instead print bench-harness usage and create
/// nothing (exit 0 is asserted before the snapshot so the red
/// message names the created files, not just missing usage).
#[test]
fn bench_harness_help_runs_nothing() {
    let (root, cwd, data) = temp_root("bench-harness");
    let bank = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/taskbank");
    let out_dir = cwd.join("results");
    for token in ["--help", "-h"] {
        let args: Vec<String> = vec![
            "bench".to_owned(),
            "harness".to_owned(),
            "--bank".to_owned(),
            bank.to_str().expect("utf8 bank").to_owned(),
            "--out".to_owned(),
            out_dir.to_str().expect("utf8 out").to_owned(),
            token.to_owned(),
        ];
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let before_cwd = snapshot(&cwd);
        let before_data = snapshot(&data);
        let out = run_bounded(&cwd, &data, &arg_refs);
        let text = stdout(&out);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?} must exit 0; stdout={text} stderr={}",
            stderr(&out)
        );
        assert_eq!(
            snapshot(&cwd),
            before_cwd,
            "{args:?} created files in temp cwd (fake bench ran?)"
        );
        assert_eq!(
            snapshot(&data),
            before_data,
            "{args:?} created files in temp data dir"
        );
        assert!(
            text.contains("bench harness") && text.contains("--bank"),
            "{args:?} must print bench harness usage: {text}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The whole command table: every path in
/// [`COMMAND_PATHS`], both spellings, in a temp cwd + data dir.
#[test]
fn every_command_path_help_exits_0_and_creates_nothing() {
    let (root, cwd, data) = temp_root("table");
    for path in COMMAND_PATHS {
        for token in ["--help", "-h"] {
            assert_help_case(&cwd, &data, path, token);
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A help token after other flags (or after a local flag that
/// takes the next token as its value) still wins and runs
/// nothing; nested help topics resolve to the nested line.
#[test]
fn help_after_other_flags_still_runs_nothing() {
    let (root, cwd, data) = temp_root("after-flags");
    let d = data.to_str().expect("utf8 data dir");
    for args in [
        vec!["sessions", "list", "--data-dir", d, "--help"],
        vec!["web", "--port", "8765", "-h"],
        vec!["bench", "score", "--task", "x", "--help"],
        vec!["schedule", "run", "--interval", "30", "-h"],
        vec!["help", "bench", "harness"],
        vec!["--help", "bench", "score"],
    ] {
        let before_cwd = snapshot(&cwd);
        let before_data = snapshot(&data);
        let out = run_bounded(&cwd, &data, &args);
        let text = stdout(&out);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?} must exit 0; stdout={text} stderr={}",
            stderr(&out)
        );
        assert_eq!(snapshot(&cwd), before_cwd, "{args:?} touched cwd");
        assert_eq!(snapshot(&data), before_data, "{args:?} touched data");
        assert!(text.contains("usage:"), "{args:?} must print usage: {text}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// `eval bench --skill --help`: the nested form's own USAGE line
/// (the A/B producer) is printed, exit 0, nothing created.
#[test]
fn eval_bench_skill_help_prints_the_eval_bench_skill_line() {
    let (root, cwd, data) = temp_root("eval-bench");
    let out = run_bounded(&cwd, &data, &["eval", "bench", "--skill", "--help"]);
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "stdout={text} stderr={}", stderr(&out));
    assert!(
        text.contains("eval bench --skill"),
        "must print the eval bench --skill line: {text}"
    );
    assert!(snapshot(&cwd).is_empty(), "cwd must stay empty");
    assert!(snapshot(&data).is_empty(), "data dir must stay empty");
    let out = run_bounded(&cwd, &data, &["eval", "--help"]);
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "stdout={text}");
    assert!(text.contains("eval|bench"), "{text}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The exact `run` rule (CLI-35 exception, kept by T43): help
/// before the prompt prints usage and runs nothing; `-h` after
/// the prompt is prompt text (the turn runs); `-- -h` passes a
/// literal `-h` prompt (the turn runs).
#[test]
fn run_help_rule_is_exact() {
    let (root, cwd, data) = temp_root("run-rule");
    let d = data.to_str().expect("utf8 data dir");
    // Help before any prompt (after other flags): usage, nothing run.
    let out = run_bounded(
        &cwd,
        &data,
        &["run", "--fake", "--data-dir", d, "--help"],
    );
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "stdout={text} stderr={}", stderr(&out));
    assert!(text.starts_with("usage:"), "run usage line: {text}");
    assert!(text.contains("run \"<prompt>\""), "{text}");
    assert!(snapshot(&data).is_empty(), "help must not open the data dir");
    // `-h` after the prompt: the fake turn runs instead of help.
    let out = run_bounded(
        &cwd,
        &data,
        &["run", "--fake", "--data-dir", d, "say hello", "-h"],
    );
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "stdout={text} stderr={}", stderr(&out));
    assert!(text.contains("[usage:"), "fake turn ran: {text}");
    assert!(!text.starts_with("usage:"), "not hijacked by help: {text}");
    // `-- -h`: literal prompt, the turn runs.
    let out = run_bounded(
        &cwd,
        &data,
        &["run", "--fake", "--data-dir", d, "--", "-h"],
    );
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "stdout={text} stderr={}", stderr(&out));
    assert!(text.contains("[usage:"), "fake turn ran: {text}");
    let _ = std::fs::remove_dir_all(&root);
}
