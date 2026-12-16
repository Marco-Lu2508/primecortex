//! T54 strict-parser proof for `learning verdict` spellings
//! (binary-level): `--outcome unknown` and bare feedback both
//! parse; conflicting outcomes exit 2. Scripted/fake provider
//! only (no reviewer configured -> reflection skipped honestly).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::process::Command;

fn run_verdict(dir: &std::path::Path, extra: &[&str]) -> (i32, String) {
    let exe = env!("CARGO_BIN_EXE_primecortex");
    let out = Command::new(exe)
        .args(["learning", "verdict"])
        .args(extra)
        .arg("--data-dir")
        .arg(dir)
        .env("PRIMECORTEX_DATA_DIR", dir)
        .current_dir(dir)
        .output()
        .expect("spawn");
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn unknown_outcome_spellings_parse_and_conflicts_exit_2() {
    let dir = std::env::temp_dir().join(format!("pc-t54-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    // Bare feedback (no outcome flag) parses.
    let (code, out) = run_verdict(
        &dir,
        &[
            "--session",
            "cli-unknown-1",
            "--feedback",
            "INCORRECT, right answer differs.",
        ],
    );
    assert_eq!(code, 0, "bare feedback unknown verdict: {out}");
    assert!(out.contains("outcome=unknown"), "{out}");
    // Explicit spelling parses (new session).
    let (code, out) = run_verdict(
        &dir,
        &[
            "--session",
            "cli-unknown-2",
            "--outcome",
            "unknown",
            "--feedback",
            "CORRECT! Well done.",
        ],
    );
    assert_eq!(code, 0, "--outcome unknown: {out}");
    // Conflicts exit 2.
    let (code, out) = run_verdict(&dir, &["--session", "cli-bad", "--passed", "--failed"]);
    assert_eq!(code, 2, "conflicting outcomes: {out}");
    let (code, out) = run_verdict(
        &dir,
        &["--session", "cli-bad2", "--passed", "--outcome", "unknown"],
    );
    assert_eq!(code, 2, "passed + unknown conflict: {out}");
    let _ = std::fs::remove_dir_all(&dir);
}
