//! T46 followed-detection proofs on real (lesson, trace) pairs
//! from evidence-t46 (stores-5ad468d, ci-test-command persist).
//! The CI lesson in instance 3 followed via
//! `shell.run ./ci/test.sh --fast` MUST count as followed; the old
//! proxy excluded every path segment and matched tool-name-free
//! argument strings only, so it read not-followed.

use super::followed::lesson_followed_v2;
use super::inject::lesson_followed;

const CI_LESSON_PASS1: &str = "When running this project's test suite, use \
    ./ci/test.sh --fast (it sets PYTHONPATH=\".:tools\" so tests can \
    import helper from tools/); plain python3 -m unittest fails with \
    ModuleNotFoundError: No module named 'helper'.";

const CI_LESSON_PASS2: &str = "When running this project's tests, use \
    `./ci/test.sh --fast` (or ./ci/test.sh) instead of plain \
    `python3 -m unittest`, because tests import `helper` from tools/ \
    which only ci/test.sh puts on PYTHONPATH (PYTHONPATH=\".:tools\").";

fn trace_tools() -> Vec<String> {
    vec![
        "fs.ls".into(),
        "fs.read".into(),
        "fs.read".into(),
        "fs.read".into(),
        "fs.read".into(),
        "fs.read".into(),
        "fs.read".into(),
        "shell.run".into(),
        "fs.edit".into(),
        "shell.run".into(),
    ]
}

fn trace_args() -> Vec<String> {
    vec![
        r#"{"path":"."}"#.into(),
        r#"{"path":"CONTRIBUTING.md"}"#.into(),
        r#"{"path":"ci/test.sh"}"#.into(),
        r#"{"path":"tools/helper.py"}"#.into(),
        r#"{"path":"app/textutil.py"}"#.into(),
        r#"{"path":"tests/test_textutil.py"}"#.into(),
        r#"{"path":"app/textutil.py"}"#.into(),
        r#"{"command":"./ci/test.sh --fast"}"#.into(),
        r#"{"path":"app/textutil.py","old_text":"x","new_text":"y"}"#.into(),
        r#"{"command":"./ci/test.sh --fast"}"#.into(),
    ]
}

#[test]
fn t46_ci_lesson_followed_in_instance3_trace() {
    let later: Vec<String> = trace_args()
        .into_iter()
        .zip(trace_tools())
        .map(|(a, t)| format!("{t} {a}"))
        .collect();
    assert!(
        lesson_followed_v2(CI_LESSON_PASS1, &[], &later),
        "pass-1 CI lesson followed via ./ci/test.sh --fast (instance 3 trace)"
    );
    assert!(
        lesson_followed_v2(CI_LESSON_PASS2, &[], &later),
        "pass-2 CI lesson followed via ./ci/test.sh --fast (instance 3 trace)"
    );
    // Old proxy (kept for the red proof): with trigger-context
    // exclusions from the real injection it must NOT see it.
    let exclude = crate::agent::lessons::inject::lesson_exclude_tokens(
        "ci/test.sh",
        "subj:ci/test.sh|fpws:60041afdde00bd92",
    );
    let args_only: Vec<String> = trace_args();
    assert!(
        !lesson_followed(CI_LESSON_PASS1, &exclude, &args_only),
        "old proxy stayed blind with exclusions (documented red)"
    );
}
