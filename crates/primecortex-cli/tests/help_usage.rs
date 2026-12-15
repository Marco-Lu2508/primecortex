// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `<cmd> --help` exits 0 and prints that command's usage line
//! (W2 integration item 1), including the commands added by the
//! W2 merges (`learning`, `trust`, `untrust`) and the nested
//! `eval bench --skill` form. Binary-level: spawns the real
//! binary with `--help` only — `pre_dispatch` answers before any
//! handler, store, or provider is touched.

use std::path::PathBuf;
use std::process::{Command, Stdio};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_primecortex"))
}

fn help(args: &[&str]) -> (bool, String) {
    let out = Command::new(bin())
        .args(args)
        .env_remove("PRIMECORTEX_API_KEY")
        .stdin(Stdio::null())
        .output()
        .expect("spawn --help");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn every_named_command_help_prints_its_line() {
    for (args, needle) in [
        (vec!["run"], "run \"<prompt>\""),
        (vec!["repl"], "repl|chat"),
        (vec!["learning"], "learning report"),
        (vec!["trust"], "trust [PATH]"),
        (vec!["untrust"], "untrust [PATH]"),
        (vec!["web"], "web [--host"),
        (vec!["mcp"], "mcp list|catalog"),
        (vec!["skills"], "skills list|select"),
        (vec!["schedule"], "schedule list|next|add"),
        (vec!["wave"], "wave \"<prompt>\""),
    ] {
        let mut full: Vec<&str> = args.clone();
        full.push("--help");
        let (ok, stdout) = help(&full);
        assert!(ok, "{args:?} --help must exit 0, stdout: {stdout}");
        assert!(
            stdout.contains(needle),
            "{args:?} --help must print its usage line ({needle:?}): {stdout}"
        );
    }
}

#[test]
fn eval_bench_skill_help_prints_the_eval_line() {
    // `eval bench --skill <name>` is a nested form of `eval`; its
    // own USAGE line documents the A/B producer. `--help` anywhere
    // before `--` is answered by pre_dispatch with the eval line.
    let (ok, stdout) = help(&["eval", "bench", "--skill", "--help"]);
    assert!(ok, "eval bench --skill --help must exit 0: {stdout}");
    assert!(
        stdout.contains("eval|bench") && stdout.contains("--external"),
        "must print the eval usage line: {stdout}"
    );
    let (ok, stdout) = help(&["eval", "--help"]);
    assert!(ok && stdout.contains("eval|bench"), "{stdout}");
}
