//! End-to-end CLI tests against the real `primecortex` binary.
//!
//! Every test spawns the built binary with a fresh temp `--data-dir`,
//! no `PRIMECORTEX_API_KEY` in the environment (so the fake provider
//! is used — never a live model, never the network beyond loopback
//! stdio), and asserts on stdout + the persisted SQLite stores
//! reopened through the public crates.

use primecortex_core::SessionStore;
use primecortex_memory::MemoryStore;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_primecortex"))
}

fn temp_data(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-cli-e2e-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir temp data dir");
    dir
}

/// Run the binary with fake provider (no key in env) and given args.
/// `--data-dir` is appended at the end (flags are parsed per-command).
fn run(data: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(bin());
    cmd.env_remove("PRIMECORTEX_API_KEY")
        .env_remove("PRIMECORTEX_DATA_DIR")
        .env_remove("XDG_DATA_HOME")
        .args(args)
        .args(["--data-dir", data.to_str().expect("utf8 path")])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd.output().expect("spawn primecortex")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// `run` persists a session: `sessions list` shows it, the store
/// reopens with the exact transcript, and `resume` continues it.
#[test]
fn run_persists_and_resume_continues() {
    let data = temp_data("run-persist");

    let out = run(&data, &["run", "--fake", "sag hallo persistenz"]);
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    assert!(text.contains("ready"), "fake reply expected, got: {text}");
    let session_line = text
        .lines()
        .find(|l| l.starts_with("session: "))
        .expect("session line in run output");
    let session_id: uuid::Uuid = session_line["session: ".len()..]
        .trim()
        .parse()
        .expect("session id parses");

    // sessions list shows the persisted session.
    let out = run(&data, &["sessions", "list"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains(&session_id.to_string()));

    // The SQLite store reopens with the exact transcript.
    let store = SessionStore::open(data.join("primecortex.chat.db")).expect("reopen store");
    let (session, messages) = store.load(session_id).expect("load session");
    assert_eq!(session.id, session_id);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].plain_text(), "sag hallo persistenz");
    assert_eq!(messages[1].plain_text(), "ready");

    // resume via repl continues the same session (piped stdin = EOF exits).
    let out = Command::new(bin())
        .env_remove("PRIMECORTEX_API_KEY")
        .env_remove("PRIMECORTEX_DATA_DIR")
        .args(["sessions", "resume", &session_id.to_string()])
        .args(["--data-dir", data.to_str().expect("path")])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("spawn resume");
    assert!(
        out.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains("resumed session"));

    let _ = std::fs::remove_dir_all(&data);
}

/// sessions show/fork/export/grep/delete round-trip on a persisted session.
#[test]
fn sessions_fork_export_grep_delete() {
    let data = temp_data("sessions-crud");

    let out = run(&data, &["run", "--fake", "exportiere mich bitte zenith"]);
    assert!(out.status.success());
    let text = stdout(&out);
    let session_id = text
        .lines()
        .find(|l| l.starts_with("session: "))
        .expect("session line")["session: ".len()..]
        .trim()
        .to_owned();

    // show
    let out = run(&data, &["sessions", "show", &session_id]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("messages: 2"));

    // grep over transcripts finds the prompt word.
    let out = run(&data, &["sessions", "grep", "zenith"]);
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("exportiere mich bitte zenith"),
        "got: {}",
        stdout(&out)
    );

    // fork at message 0 (user only)
    let out = run(&data, &["sessions", "fork", &session_id, "--at", "0"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let forked = stdout(&out);
    // Output: "forked <parent> -> <child> (N messages)" — take the child id.
    let child_id = forked
        .split("->")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("child id in fork output")
        .to_owned();
    assert_ne!(child_id, session_id);

    // export markdown + jsonl + transcript-json
    let out = run(&data, &["sessions", "export", &session_id]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("### user"));
    assert!(stdout(&out).contains("zenith"));

    let out = run(
        &data,
        &["sessions", "export", &session_id, "--format", "jsonl"],
    );
    assert!(out.status.success());
    assert_eq!(stdout(&out).lines().filter(|l| !l.is_empty()).count(), 3);

    let out = run(
        &data,
        &[
            "sessions",
            "export",
            &session_id,
            "--format",
            "transcript-json",
        ],
    );
    assert!(out.status.success());
    let doc: serde_json::Value = serde_json::from_str(&stdout(&out)).expect("export is valid json");
    assert_eq!(doc["messages"].as_array().expect("arr").len(), 2);

    // delete removes the child; parent untouched.
    let out = run(&data, &["sessions", "delete", &child_id]);
    assert!(out.status.success());
    let out = run(&data, &["sessions", "list"]);
    let listed = stdout(&out);
    assert!(
        !listed.contains(&child_id),
        "deleted child still listed: {listed}"
    );
    assert!(listed.contains(&session_id));

    let _ = std::fs::remove_dir_all(&data);
}

/// doctor offline: no key -> fake mode verdict; with key -> config complete,
/// and NEVER a model call (endpoint is a non-routable loopback port; the
/// test would hang/fail if doctor probed it).
#[test]
fn doctor_offline_checks_config_without_model_calls() {
    let data = temp_data("doctor");

    let out = run(&data, &["doctor"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("NOT SET"), "got: {text}");
    assert!(text.contains("offline/fake mode ready"));
    assert!(text.contains("no model calls"));

    // With a key: still offline-verdict, still no network call (doctor
    // never probes; --online only changes the explanatory line).
    let out = Command::new(bin())
        .env("PRIMECORTEX_API_KEY", "test-key-not-real")
        .env("PRIMECORTEX_BASE_URL", "http://127.0.0.1:9/v1")
        .env_remove("PRIMECORTEX_DATA_DIR")
        .args(["doctor", "--online"])
        .args(["--data-dir", data.to_str().expect("path")])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("spawn doctor");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    assert!(text.contains("set (hidden)"), "got: {text}");
    assert!(text.contains("config looks complete"), "got: {text}");

    let _ = std::fs::remove_dir_all(&data);
}

/// models without a key: honest hint, no network.
#[test]
fn models_without_key_is_fake_safe() {
    let data = temp_data("models");
    let out = run(&data, &["models"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("no API key"), "got: {text}");
    assert!(text.contains("meta/muse-ember-1.1"));

    let out = run(&data, &["models", "--fake"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("fake"));

    let _ = std::fs::remove_dir_all(&data);
}

/// memory add/recall/lessons round-trip through the durable store.
#[test]
fn memory_add_recall_lessons_round_trip() {
    let data = temp_data("memory");

    let out = run(
        &data,
        &[
            "memory",
            "add",
            "--kind",
            "lesson",
            "immer erst clippy laufen lassen",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains("stored"));

    let out = run(
        &data,
        &[
            "memory",
            "add",
            "--kind",
            "fact",
            "das projekt heisst primecortex",
        ],
    );
    assert!(out.status.success());

    let out = run(&data, &["memory", "recall", "clippy"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout(&out).contains("immer erst clippy laufen lassen"),
        "got: {}",
        stdout(&out)
    );

    let out = run(&data, &["memory", "lessons"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("immer erst clippy laufen lassen"));

    // Reopen through the public crate: both entries persisted.
    let store = MemoryStore::open(data.join("primecortex.memory.db")).expect("reopen memory");
    let hits = store.recall("primecortex", 5).expect("recall");
    assert!(hits.iter().any(|e| e.text.contains("primecortex")));

    let _ = std::fs::remove_dir_all(&data);
}

/// skills list/select/promote against a pre-seeded SKILL.md.
#[test]
fn skills_list_select_promote_round_trip() {
    let data = temp_data("skills");
    let skill_root = data.join("skills").join("fix-flaky-tests");
    std::fs::create_dir_all(&skill_root).expect("mkdir skill");
    std::fs::write(
        skill_root.join("SKILL.md"),
        "---\nname: fix-flaky-tests\ndescription: stabilize flaky tests\nwhen_to_use: tests fail intermittently, CI flakes\nversion: 1\nstatus: candidate\n---\n# Fix flaky tests\nDiagnose intermittently failing tests.\n",
    )
    .expect("write skill");

    // Candidate is visible in list but not selectable yet.
    let out = run(&data, &["skills", "list"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains("fix-flaky-tests"));
    assert!(stdout(&out).contains("candidate"));

    let out = run(
        &data,
        &["skills", "select", "the flaky test fails intermittently"],
    );
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("no active skill matches"),
        "candidate must not select: {}",
        stdout(&out)
    );

    // Promotion below threshold is refused honestly.
    let out = run(
        &data,
        &["skills", "promote", "fix-flaky-tests", "--score", "0.5"],
    );
    assert!(out.status.success());
    assert!(stdout(&out).contains("not promoted"));

    // Promotion at/above threshold flips status on disk.
    let out = run(
        &data,
        &["skills", "promote", "fix-flaky-tests", "--score", "0.9"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains("promoted"));
    let on_disk = std::fs::read_to_string(skill_root.join("SKILL.md")).expect("read skill");
    assert!(on_disk.contains("status: active"), "got: {on_disk}");

    // Now selectable.
    let out = run(
        &data,
        &["skills", "select", "the flaky test fails intermittently"],
    );
    assert!(out.status.success());
    assert!(
        stdout(&out).contains("fix-flaky-tests"),
        "got: {}",
        stdout(&out)
    );

    let _ = std::fs::remove_dir_all(&data);
}

/// schedule add/list/next persist across processes (schedule.json).
#[test]
fn schedule_persists_across_processes() {
    let data = temp_data("schedule");

    let out = run(
        &data,
        &[
            "schedule",
            "add",
            "morning",
            "0 9 * * *",
            "Europe/Berlin",
            "say guten morgen",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout(&out).contains("created morning-1"));

    // Fresh process reads the persisted file.
    let out = run(&data, &["schedule", "list"]);
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("morning-1"), "got: {text}");
    assert!(text.contains("0 9 * * *"));
    assert!(text.contains("Europe/Berlin"));

    let out = run(&data, &["schedule", "next"]);
    assert!(out.status.success());
    assert!(stdout(&out).contains("morning-1 at"));

    assert!(data.join("schedule.json").exists());

    let _ = std::fs::remove_dir_all(&data);
}

/// `run` honours --cwd and --reasoning flags (fake provider, so only
/// session metadata + clean exit are observable).
#[test]
fn run_honours_cwd_flag() {
    let data = temp_data("run-cwd");
    let work = temp_data("run-workdir");

    let out = Command::new(bin())
        .env_remove("PRIMECORTEX_API_KEY")
        .env_remove("PRIMECORTEX_DATA_DIR")
        .args([
            "run",
            "--fake",
            "--cwd",
            work.to_str().expect("path"),
            "wo bin ich",
        ])
        .args(["--data-dir", data.to_str().expect("path")])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("spawn run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    let session_id = text
        .lines()
        .find(|l| l.starts_with("session: "))
        .expect("session line")["session: ".len()..]
        .trim()
        .to_owned();
    let store = SessionStore::open(data.join("primecortex.chat.db")).expect("store");
    let id: uuid::Uuid = session_id.parse().expect("uuid");
    let (session, _) = store.load(id).expect("load");
    assert_eq!(session.cwd, work.to_string_lossy());

    let _ = std::fs::remove_dir_all(&data);
    let _ = std::fs::remove_dir_all(&work);
}

/// Unknown commands exit 2 with usage (no panic, no unwrap).
#[test]
fn unknown_command_exits_2() {
    let data = temp_data("unknown");
    let out = run(&data, &["nope-not-a-command"]);
    assert_eq!(out.status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&data);
}

/// `tui` without a TTY (piped stdio in this harness) must exit cleanly
/// with a hint — never panic, never hang waiting for keys.
#[test]
fn tui_without_tty_exits_cleanly_with_hint() {
    let data = temp_data("tui-notty");
    let out = run(&data, &["tui", "--fake"]);
    assert!(
        out.status.success(),
        "tui-no-tty failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    assert!(
        text.contains("needs an interactive terminal"),
        "hint missing, got: {text}"
    );
    let _ = std::fs::remove_dir_all(&data);
}
