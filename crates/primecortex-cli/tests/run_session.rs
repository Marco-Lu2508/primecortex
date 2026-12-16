// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `run --session`/`--continue` binary tests (W6 T49): the
//! persisted-store assertions reopen the store through the
//! public core crate, like `tests/e2e.rs`.

use primecortex_core::SessionStore;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

#[allow(dead_code)]
mod common;

const RUN_TIMEOUT: Duration = Duration::from_secs(30);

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

fn prime_cmd(data: &Path) -> Command {
    let mut cmd = Command::new(bin());
    cmd.env_remove("PRIMECORTEX_API_KEY")
        .env_remove("PRIMECORTEX_MODEL")
        .env("PRIMECORTEX_DATA_DIR", data)
        .env("XDG_DATA_HOME", data.join("xdg"))
        .current_dir(data)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd
}

fn run(data: &Path, args: &[&str]) -> Output {
    let mut cmd = prime_cmd(data);
    cmd.args(args)
        .args(["--data-dir", data.to_str().expect("utf8 path")]);
    common::output_timed(&mut cmd, RUN_TIMEOUT)
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// T49: `run --session <id>` continues the SAME session
/// non-interactively — history carries both prompts, the text
/// `session:` line matches the first run, and the JSON `done`
/// line reports the same id. Unknown ids exit 2 (no silent
/// fresh session) and an unparseable id exits 2 too.
#[test]
fn run_session_continues_same_session() {
    let data = temp_data("run-session");
    let out = run(&data, &["run", "--fake", "erste frage t49alpha"]);
    assert!(
        out.status.success(),
        "first run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = stdout(&out);
    let line = first
        .lines()
        .find(|l| l.starts_with("session: "))
        .expect("session line in first run");
    let session_id = line
        .strip_prefix("session: ")
        .unwrap_or("")
        .trim()
        .to_owned();
    assert!(!session_id.is_empty(), "first run: {first}");

    let out = run(
        &data,
        &[
            "run",
            "--fake",
            "--session",
            &session_id,
            "zweite frage t49beta",
        ],
    );
    assert!(
        out.status.success(),
        "continued run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let second = stdout(&out);
    assert!(
        second.contains(&format!("session: {session_id}")),
        "continued run must report the same session: {second}"
    );

    // One session total; history contains both user prompts.
    let out = run(&data, &["sessions", "list"]);
    let list = stdout(&out);
    assert_eq!(
        list.matches(&session_id).count(),
        1,
        "exactly one session row: {list}"
    );
    let store = SessionStore::open(data.join("primecortex.chat.db")).expect("reopen");
    let id: uuid::Uuid = session_id.parse().expect("id parses");
    let (_, messages) = store.load(id).expect("load continued");
    let texts: Vec<String> = messages.iter().map(|m| m.plain_text()).collect();
    assert!(
        texts.iter().any(|t| t.contains("t49alpha")),
        "first prompt persisted: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t.contains("t49beta")),
        "second prompt persisted: {texts:?}"
    );
    assert_eq!(messages.len(), 4, "two turns, same session: {texts:?}");

    // JSON mode: the done line carries the same id.
    let out = run(
        &data,
        &[
            "run",
            "--fake",
            "--mode",
            "json",
            "--session",
            &session_id,
            "dritte frage",
        ],
    );
    assert!(
        out.status.success(),
        "json continued run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let done = stdout(&out)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v["type"] == "done")
        .expect("json done line");
    assert_eq!(done["session_id"], session_id, "done line: {done}");

    // Unknown id: exit 2, named, and no new session is created.
    let missing = uuid::Uuid::new_v4().to_string();
    let out = run(&data, &["run", "--fake", "--session", &missing, "niemand"]);
    assert_eq!(out.status.code(), Some(2), "unknown id must exit 2");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("--session"), "stderr names the flag: {err}");
    assert!(err.contains(&missing), "stderr names the id: {err}");
    let listed = store.list().expect("list after unknown");
    assert_eq!(
        listed.len(),
        1,
        "unknown id must not create a fresh session"
    );

    // Unparseable id: exit 2 as well.
    let out = run(&data, &["run", "--fake", "--session", "bogus", "hi"]);
    assert_eq!(out.status.code(), Some(2), "bogus id must exit 2");

    let _ = std::fs::remove_dir_all(&data);
}

/// T49: `run --continue` resumes the newest session for the cwd
/// (the child's cwd is the data dir in this harness), reports
/// its id, and exits 2 when no session exists yet.
#[test]
fn run_continue_picks_newest_for_cwd() {
    let data = temp_data("run-continue");

    // No session yet: exit 2 naming --continue.
    let out = run(&data, &["run", "--fake", "--continue", "weiter"]);
    assert_eq!(out.status.code(), Some(2), "no session to continue");
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(err.contains("--continue"), "{err}");

    // Seed two sessions; the second is future-dated below so it
    // is unambiguously the newest (see the tie note there).
    let out = run(&data, &["run", "--fake", "erstes continue-thema"]);
    assert!(
        out.status.success(),
        "seed run 1 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(&data, &["run", "--fake", "zweites continue-thema"]);
    assert!(
        out.status.success(),
        "seed run 2 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let last_id = stdout(&out)
        .lines()
        .find(|l| l.starts_with("session: "))
        .expect("session line")
        .strip_prefix("session: ")
        .unwrap_or("")
        .trim()
        .to_owned();
    // `updated_at` has one-second granularity and both seed runs
    // can land in the same second under parallel load, which
    // would make "newest" a tie. Push the second session an hour
    // into the future (`save` clamps only upward) so it is
    // unambiguously the newest.
    {
        let store = SessionStore::open(data.join("primecortex.chat.db")).expect("reopen seed");
        let second: uuid::Uuid = last_id.parse().expect("second id parses");
        let (mut session, messages) = store.load(second).expect("load second seed");
        session.updated_at += 3600;
        store
            .save(&session, &messages)
            .expect("future-date second seed");
    }

    let out = run(
        &data,
        &["run", "--fake", "--continue", "drittes continue-thema"],
    );
    assert!(
        out.status.success(),
        "continue run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    assert!(
        text.contains(&format!("session: {last_id}")),
        "--continue must pick the newest session: {text}"
    );
    let store = SessionStore::open(data.join("primecortex.chat.db")).expect("reopen");
    assert_eq!(
        store.list().expect("list").len(),
        2,
        "continue must not fork"
    );
    let id: uuid::Uuid = last_id.parse().expect("id parses");
    let (_, messages) = store.load(id).expect("load continued");
    assert_eq!(messages.len(), 4, "newest session gained the third turn");

    let _ = std::fs::remove_dir_all(&data);
}
