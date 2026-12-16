//! T46 selection proofs: posterior ranking, redundancy,
//! early stop, probation exploration slot, failure boost.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{select_lessons_by_utility, token_overlap};
use primecortex_memory::{Lesson, LessonProvenance, LessonUtility};

fn lesson(id: &str, text: &str, probation: bool) -> Lesson {
    let mut l = Lesson::new(text, LessonProvenance::verified("t46", "s", 1_700_000_000));
    l.id = id.to_owned();
    l.probation = probation;
    l
}

fn util(
    rendered: i64,
    followed: i64,
    helpful: i64,
    harmful: i64,
    sum: f64,
    n: i64,
) -> LessonUtility {
    LessonUtility {
        lesson_id: String::new(),
        rendered,
        followed,
        helpful,
        harmful,
        harmful_sessions: Vec::new(),
        ignored: rendered - followed,
        utility_sum: sum,
        n,
    }
}

fn no_util(_id: &str) -> LessonUtility {
    LessonUtility::default()
}

#[test]
fn negative_posterior_at_n3_is_never_selected() {
    // Posterior = (sum + 2*prior)/(n+2); verified prior 0.5.
    // sum=-10, n=3 -> (-10+1)/5 = -1.8 < 0: early stop.
    let bad = lesson(
        "bad",
        "When widget check fails re-run cargo test in crates/foo/widget.rs now",
        false,
    );
    let good = lesson(
        "good",
        "When running tests use ./ci/test.sh --fast because tools helper imports need PYTHONPATH setup",
        false,
    );
    let pairs = vec![
        (bad.clone(), util(3, 3, 0, 3, -10.0, 3)),
        (good.clone(), util(3, 3, 2, 0, 6.0, 3)),
    ];
    let out = select_lessons_by_utility(&pairs, &no_util, 3, None);
    assert_eq!(out.len(), 1, "only the good lesson fills a slot: {out:?}");
    assert_eq!(out[0].id, "good");
}

#[test]
fn probation_gets_at_most_one_exploration_slot() {
    let p1 = lesson(
        "p1",
        "When exploring workspace go directly to tools/helper.py and ci/test.sh first thing",
        true,
    );
    let p2 = lesson(
        "p2",
        "When the archive site is slow open shop catalogue year page shop-2019.html directly",
        true,
    );
    let a1 = lesson(
        "a1",
        "When running this project tests use ./ci/test.sh --fast instead of python unittest directly",
        false,
    );
    let pairs = vec![
        (p1, LessonUtility::default()),
        (p2, LessonUtility::default()),
        (a1.clone(), util(2, 2, 1, 0, 3.0, 2)),
    ];
    let out = select_lessons_by_utility(&pairs, &no_util, 3, None);
    let probation_count = out.iter().filter(|l| l.probation).count();
    assert_eq!(probation_count, 1, "at most 1 probation slot: {out:?}");
    assert!(out.iter().any(|l| l.id == "a1"), "active lesson selected");
}

#[test]
fn redundant_lessons_are_penalised_and_scoring_orders() {
    let a = "When running tests use ./ci/test.sh --fast because tools helper imports need PYTHONPATH setup";
    let b = "When running tests use ./ci/test.sh --fast because tools helper imports need PYTHONPATH setup today";
    assert!(token_overlap(a, b) > 0.7, "near-duplicate overlap high");
    let c = "When the archive shop page loads slowly open catalogue archive year links in order";
    assert!(token_overlap(a, c) < 0.3, "distinct topics low overlap");
    let l1 = lesson("l1", a, false);
    let l2 = lesson("l2", b, false);
    let pairs = vec![
        (l1.clone(), util(2, 2, 1, 0, 4.0, 2)),
        (l2.clone(), util(2, 2, 1, 0, 4.0, 2)),
    ];
    let out = select_lessons_by_utility(&pairs, &no_util, 3, None);
    assert_eq!(out.len(), 1, ">=0.8 overlap duplicate skipped: {out:?}");
}

#[test]
fn failure_context_boosts_tool_naming_lesson() {
    let plain = lesson(
        "plain",
        "When running tests use ./ci/test.sh --fast because tools helper imports need PYTHONPATH setup",
        false,
    );
    let tooly = lesson(
        "tooly",
        "When browser.run fails retry browser.run with changed arguments instead of repeating same failing form here",
        false,
    );
    let pairs = vec![
        (plain.clone(), LessonUtility::default()),
        (tooly.clone(), LessonUtility::default()),
    ];
    let out = select_lessons_by_utility(&pairs, &no_util, 1, Some("browser.run"));
    assert_eq!(out[0].id, "tooly", "failing-tool lesson boosted first");
}
