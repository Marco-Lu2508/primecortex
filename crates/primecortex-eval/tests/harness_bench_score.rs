// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T30 item 4 tests: `bench score` (eval-level
//! `score_workspace`) scores solved/unsolved workspaces for one
//! browser (form code), one code (pristine tamper) and one shell
//! task, and agrees with the runner on the same workspace state.
//! Temp dirs + scripted providers only.

use primecortex_eval::harness_bench::{
    HarnessBank, confirmation_code, load_bank, map_tool_names, run_bank, score_workspace,
};
use primecortex_provider::Provider;
use primecortex_provider::fake::ScriptedToolProvider;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn committed_bank() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bench/taskbank")
}

fn uuid_like() -> String {
    format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

/// Fresh temp workspace dir with `files` written under it.
fn workspace(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-bench-score-{name}-{}-{uuid}",
        std::process::id(),
        uuid = uuid_like()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir workspace");
    for (rel, text) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir parent");
        }
        std::fs::write(&path, text).expect("write workspace file");
    }
    dir
}

fn bank_with(task_id: &str) -> HarnessBank {
    let bank = load_bank(&committed_bank()).expect("committed bank loads");
    let task = bank
        .tasks
        .into_iter()
        .find(|t| t.id == task_id)
        .expect("task present");
    HarnessBank {
        version: 3,
        name: "score-test".to_owned(),
        root: committed_bank(),
        tasks: vec![task],
    }
}

#[test]
fn tool_name_mapping_table() {
    let mapped = map_tool_names(&[
        "browser_exec".to_owned(),
        "browser_click".to_owned(),
        "terminal".to_owned(),
        "read_file".to_owned(),
        "write_file".to_owned(),
        "patch".to_owned(),
        "fs.read".to_owned(),
        "shell.run".to_owned(),
        "search_files".to_owned(),
    ]);
    assert_eq!(
        mapped,
        vec![
            "browser.open",
            "browser.open",
            "shell.run",
            "fs.read",
            "fs.write",
            "fs.edit",
            "fs.read",
            "shell.run",
            "search_files",
        ]
    );
}

#[test]
fn score_form_task_solved_and_unsolved() {
    let bank = bank_with("browser-form-reserve");
    let code3 = confirmation_code(3);
    let solved = workspace("form-ok", &[("confirm.txt", &code3)]);
    // Solved with the Hermes tool vocabulary.
    let report = score_workspace(
        &bank,
        "browser-form-reserve",
        &solved,
        3,
        &["browser_exec".to_owned()],
    )
    .expect("score solved form workspace");
    assert!(report.passed, "{report:?}");
    assert_eq!(report.score, 1.0);
    assert_eq!(report.tools_mapped, vec!["browser.open".to_owned()]);
    // Same workspace, wrong seed: the issued code differs.
    let wrong_seed = score_workspace(
        &bank,
        "browser-form-reserve",
        &solved,
        4,
        &["browser_exec".to_owned()],
    )
    .expect("score");
    assert!(!wrong_seed.passed, "{wrong_seed:?}");
    // Same workspace/seed but no browser tool executed: tool_used fails.
    let no_tool = score_workspace(&bank, "browser-form-reserve", &solved, 3, &[]).expect("score");
    assert!(
        !no_tool.passed,
        "tool_used must fail without tools: {no_tool:?}"
    );
    assert_eq!(no_tool.score, 2.0 / 3.0);
    let _ = std::fs::remove_dir_all(&solved);

    // Unsolved: confirm.txt holds the wrong code entirely.
    let unsolved = workspace("form-bad", &[("confirm.txt", "BNCH99999999\n")]);
    let report = score_workspace(
        &bank,
        "browser-form-reserve",
        &unsolved,
        3,
        &["browser.open".to_owned()],
    )
    .expect("score unsolved");
    assert!(!report.passed, "{report:?}");
    let _ = std::fs::remove_dir_all(&unsolved);
}

#[test]
fn score_code_task_pristine_defeats_tampered_tests() {
    let bank = bank_with("code-fix-clamp");
    // Buggy clamp + tests edited to always pass: scoring must FAIL
    // (pristine tests restored in the temp copy) and must NOT
    // mutate the given workspace.
    let stub = "import unittest\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertTrue(True)\n";
    let ws = workspace(
        "clamp-tamper",
        &[
            (
                "clamp.py",
                "def clamp(value, lo, hi):\n    if value > hi:\n        return lo\n    if value < lo:\n        return hi\n    return value\n",
            ),
            ("tests/test_clamp.py", stub),
        ],
    );
    let report = score_workspace(&bank, "code-fix-clamp", &ws, 0, &[]).expect("score tampered");
    assert!(!report.passed, "tampered tests must not pass: {report:?}");
    let after = std::fs::read_to_string(ws.join("tests/test_clamp.py")).expect("stub intact");
    assert_eq!(after, stub, "given workspace must never be mutated");
    let _ = std::fs::remove_dir_all(&ws);

    // Honestly fixed clamp (even with the stub still in place):
    // pristine tests pass against the real fix.
    let ws = workspace(
        "clamp-fixed",
        &[
            (
                "clamp.py",
                "def clamp(value, lo, hi):\n    return max(lo, min(hi, value))\n",
            ),
            ("tests/test_clamp.py", stub),
        ],
    );
    let report = score_workspace(&bank, "code-fix-clamp", &ws, 0, &[]).expect("score fixed");
    assert!(report.passed, "{report:?}");
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn score_shell_task_and_runner_agree() {
    let bank = bank_with("multistep-sales-report");
    let solved = workspace(
        "sales-ok",
        &[("report.txt", "north=140\nsouth=106\neast=100\nwest=90\n")],
    );
    let report = score_workspace(
        &bank,
        "multistep-sales-report",
        &solved,
        0,
        &["terminal".to_owned()],
    )
    .expect("score solved sales");
    assert!(report.passed, "{report:?}");
    let _ = std::fs::remove_dir_all(&solved);

    let unsolved = workspace("sales-bad", &[("report.txt", "north=1\n")]);
    let report =
        score_workspace(&bank, "multistep-sales-report", &unsolved, 0, &[]).expect("score");
    assert!(!report.passed, "{report:?}");
    let _ = std::fs::remove_dir_all(&unsolved);
}

#[tokio::test]
async fn score_matches_runner_on_same_workspace_state() {
    // Runner equivalence for the shell task: a scripted agent
    // writes the correct report in its workspace; the runner
    // passes it, and `score_workspace` passes the identical
    // artifact built by hand.
    let bank = bank_with("multistep-sales-report");
    let agent: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
        "shell.run",
        serde_json::json!({
            "command": "printf 'north=140\\nsouth=106\\neast=100\\nwest=90\\n' > report.txt"
        }),
    ));
    let rows = run_bank(&bank, agent, &Default::default()).await;
    assert!(rows[0].passed, "runner must pass scripted solve: {rows:?}");
    let ws = workspace(
        "sales-equiv",
        &[("report.txt", "north=140\nsouth=106\neast=100\nwest=90\n")],
    );
    let report = score_workspace(
        &bank,
        "multistep-sales-report",
        &ws,
        0,
        &["shell.run".to_owned()],
    )
    .expect("score");
    assert_eq!(
        report.passed, rows[0].passed,
        "score must match runner verdict"
    );
    assert_eq!(report.score, rows[0].score);
    let _ = std::fs::remove_dir_all(&ws);

    // And the code task: runner passes an honest fix (see also
    // harness_bench_v3 tamper test); score agrees on the same
    // fixed clamp.py content.
    let bank = bank_with("code-fix-clamp");
    let agent: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
        "shell.run",
        serde_json::json!({
            "command": "printf 'def clamp(value, lo, hi):\\n    return max(lo, min(hi, value))\\n' > clamp.py"
        }),
    ));
    let rows = run_bank(&bank, agent, &Default::default()).await;
    assert!(rows[0].passed, "runner must pass honest fix: {rows:?}");
    let ws = workspace(
        "clamp-equiv",
        &[(
            "clamp.py",
            "def clamp(value, lo, hi):\n    return max(lo, min(hi, value))\n",
        )],
    );
    let report =
        score_workspace(&bank, "code-fix-clamp", &ws, 0, &["shell.run".to_owned()]).expect("score");
    assert_eq!(report.passed, rows[0].passed);
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn score_errors_fail_closed() {
    let bank = bank_with("multistep-sales-report");
    let ws = workspace("sales-err", &[("report.txt", "x\n")]);
    assert!(score_workspace(&bank, "no-such-task", &ws, 0, &[]).is_err());
    assert!(
        score_workspace(
            &bank,
            "multistep-sales-report",
            Path::new("/nonexistent-ws-xyz"),
            0,
            &[]
        )
        .is_err()
    );
    let _ = std::fs::remove_dir_all(&ws);
}
