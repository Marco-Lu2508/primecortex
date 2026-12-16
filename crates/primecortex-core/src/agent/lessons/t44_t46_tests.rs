//! T44×T46 core-side proofs (post-merge): selection skips
//! `injectable=false` candidates, and followed-detection prefers
//! the structured `action` field over full-text matching.

use super::followed::{lesson_followed_for, lesson_followed_v2};
use super::selection::select_lessons_by_utility;
use primecortex_memory::LessonUtility;
use primecortex_memory::lessons::{Lesson, LessonProvenance};

fn sub_at(at: i64) -> LessonProvenance {
    LessonProvenance::sub_trajectory("t44x46", "t44x46", at)
}

#[test]
fn selection_skips_candidates() {
    let mut candidate = Lesson::new(
        "When exploring this workspace takes many steps, go directly to \
         `tools/helper.py`, `./ci/test.sh --fast` instead of browsing broadly first.",
        sub_at(1_700_000_300),
    );
    candidate.id = "cand-1".to_owned();
    candidate.scope_glob = "fpws:60041afdde00bd92".to_owned();
    candidate.injectable = false;
    let mut good = Lesson::new(
        "When the widget check in `crates/foo/widget.rs` fails, fix the cause \
         first and re-run its checks until they pass again today.",
        sub_at(1_700_000_301),
    );
    good.id = "good-1".to_owned();
    good.scope_glob = candidate.scope_glob.clone();
    good.probation = false;
    let pairs = vec![
        (candidate, LessonUtility::default()),
        (good, LessonUtility::default()),
    ];
    let selected = select_lessons_by_utility(&pairs, &|_| LessonUtility::default(), 3, None);
    assert!(
        selected.iter().all(|l| l.id != "cand-1"),
        "candidate never selected: {selected:?}"
    );
    assert!(
        selected.iter().any(|l| l.id == "good-1"),
        "injectable lesson selected: {selected:?}"
    );
}

#[test]
fn followed_prefers_structured_action() {
    // Text matches a later call via situation prose (the CI command
    // named in the text) but the structured action names a
    // different command that was NOT run: action-preferring
    // detection must read not-followed.
    let text = "When running this project's test suite, use ./ci/test.sh --fast \
                instead of plain python3 -m unittest today please now.";
    let action = "rerun it with `./tool --format=json` instead";
    let later = vec!["shell.run {\"command\":\"./ci/test.sh --fast\"}".to_owned()];
    assert!(
        lesson_followed_v2(text, &[], &later),
        "text-only detection matches the prose command"
    );
    assert!(
        !lesson_followed_for(text, action, &[], &later),
        "structured action was not run: not followed"
    );
    let later2 = vec!["shell.run {\"command\":\"./tool --format=json\"}".to_owned()];
    assert!(
        lesson_followed_for(text, action, &[], &later2),
        "structured action run: followed"
    );
}
