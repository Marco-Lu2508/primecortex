//! T44 red/green proofs at the store boundary, on the REAL
//! lesson texts dumped from the 5ad468d learning stores
//! (evidence-t46): the instance-named web path, the truncated
//! `index.html` chain, the `<value>` redaction, and the
//! `browser.run (keys: actions)` junk retry must all be refused
//! or generalised at write time; structured lessons must
//! round-trip with the pre-change serialised shape.

use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_memory::{
    LessonEvidence, LessonStructure, collapse_path_pattern, generalise_lesson_text,
    parse_when_prefix, render_structured, role_slot,
};

const DUMPED_WITH_VALUE: &str = "When exploring this site takes many steps, follow Shop \u{2192} 'Catalogue' \u{2192} '<value>' (path `shop-2019.html`) directly instead of browsing broadly first.";
const DUMPED_INDEX_ONLY: &str = "When exploring this site takes many steps, follow Shop \u{2192} 'Catalogue' (path `index.html`) directly instead of browsing broadly first.";
const DUMPED_BATCH_JUNK: &str = "When `browser.run` fails (tool error), retry it with changed arguments (keys: actions) instead of repeating the failing form.";
const DUMPED_GOOD: &str = "When exploring this site takes many steps, follow Shop \u{2192} 'Catalogue' \u{2192} 'Archive' (path `shop-2022.html`) directly instead of browsing broadly first.";
const DUMPED_AGENT: &str = "When running this project's test suite, use ./ci/test.sh --fast (it sets PYTHONPATH=\".:tools\" so tests can import helper from tools/); plain python3 -m unittest fails with ModuleNotFoundError: No module named 'helper'.";

fn sub(at: i64) -> LessonProvenance {
    LessonProvenance::sub_trajectory("t44-test", "t44-test", at)
}

#[test]
fn dumped_lessons_refused_or_generalised() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    for (text, why) in [
        (DUMPED_WITH_VALUE, "redacted <value> must never be stored"),
        (DUMPED_INDEX_ONLY, "index.html-only chain is uninformative"),
        (
            DUMPED_BATCH_JUNK,
            "batch-tool retry with generic container key",
        ),
    ] {
        let mut lesson = Lesson::new(text, sub(1_700_000_100));
        lesson.scope_glob = "fpweb:cb375712083e7196:6814d59dc0cde833".to_owned();
        let err = store.upsert_lesson(&lesson).expect_err(why);
        assert!(err.to_string().contains("refused"), "{why}: {err}");
    }
    assert_eq!(store.count_lessons().expect("count"), 0, "nothing stored");
    // The ledger recorded all three refusals.
    let rows = store.all_rejected_lessons().expect("ledger");
    assert_eq!(rows.len(), 3, "every refusal ledgered: {rows:?}");
}

#[test]
fn generalisation_turns_year_into_role_slot() {
    let generalised = generalise_lesson_text(
        DUMPED_GOOD,
        "What is the listed price in the 2022 lamp catalogue?",
    );
    assert!(
        generalised.contains("shop-<year from the task>.html"),
        "2019/2022 instance path becomes a slot: {generalised}"
    );
    assert!(
        !generalised.contains("2022"),
        "no instance year survives: {generalised}"
    );
    // A flag value names its role.
    let flagged = generalise_lesson_text(
        "When `./tool` fails, retry with --id 42 instead of repeating the failing form.",
        "run ./tool for record 42",
    );
    assert!(
        flagged.contains("--id <id from the task>"),
        "flag value names its role: {flagged}"
    );
    assert_eq!(role_slot("2019", None), "<year from the task>");
    assert_eq!(role_slot("48150", None), "<n from the task>");
    assert_eq!(
        collapse_path_pattern("archive/shop-2022.html", "archive/shop-2019.html"),
        "archive/{n}"
    );
}

#[test]
fn structured_render_round_trips_and_legacy_loads() {
    // Pre-T44 serialised lesson (exact shape from the 5ad468d
    // stores): loads unchanged, renders verbatim.
    let legacy_json = r#"{"id":"lesson-legacy","text":"When exploring this site takes many steps, follow Shop \u2192 'Catalogue' \u2192 'Archive' (path `shop-2022.html`) directly instead of browsing broadly first.","scope_glob":"fpweb:cb375712083e7196:6814d59dc0cde833","trigger":"task_start","error_signature":null,"provenance":{"trace_ref":"harness-bench-learn-shop-lamp","source_session":"harness-bench-learn-shop-lamp","created_at":1797409287,"verified_outcome":false,"sub_trajectory":true,"agent_reported":false},"helpful":0,"harmful":0,"injections":3,"probation":true,"force":false,"quarantined":false,"shadow_eligible":0,"unhelpful_injections":0,"created_at":1797409287,"last_used_at":1797409361}"#;
    let legacy: Lesson = serde_json::from_str(legacy_json).expect("legacy loads");
    assert!(legacy.structure.is_empty(), "legacy row is unstructured");
    assert!(legacy.injectable, "legacy rows stay injectable");
    assert_eq!(legacy.rendered_text(), legacy.text, "verbatim render");

    // Structured lesson: text == rendered when built together.
    let structure = LessonStructure {
        situation: "`./tool` fails (non-zero exit)".to_owned(),
        action: "retry it with `./tool --format=json`".to_owned(),
        why: "recovered in-turn; turn took 9 steps".to_owned(),
        evidence: Some(LessonEvidence {
            session_id: "sess-1".to_owned(),
            turn: 1,
            first_step: 0,
            last_step: 3,
        }),
        contrast: vec![primecortex_memory::CONTRAST_IN_TURN_RECOVERY.to_owned()],
    };
    let text = render_structured(
        &structure,
        "When `./tool` fails (non-zero exit): retry it with `./tool --format=json` (recovered in-turn; turn took 9 steps)",
    );
    assert_eq!(
        text,
        "When `./tool` fails (non-zero exit): retry it with `./tool --format=json` (recovered in-turn; turn took 9 steps)"
    );
    let mut lesson = Lesson::new(text.clone(), sub(1_700_000_200));
    lesson.structure = structure;
    assert_eq!(lesson.rendered_text(), text);
}

#[test]
fn agent_when_prefix_parses_into_structure() {
    // Single-sentence agent form: situation up to the first comma,
    // action the verbatim remainder (rendered back identically).
    let single = "When the workspace tool fails without the format flag, rerun it with --format=json to get machine-readable JSON output.";
    let parsed = parse_when_prefix(single);
    assert_eq!(
        parsed.situation, "the workspace tool fails without the format flag",
        "situation: {}",
        parsed.situation
    );
    assert!(
        parsed.action.contains("--format=json"),
        "action: {}",
        parsed.action
    );
    let rendered = render_structured(&parsed, single);
    assert_eq!(
        rendered,
        "When the workspace tool fails without the format flag: rerun it with --format=json to get machine-readable JSON output",
        "comma-form renders with the structured colon"
    );
    // Multi-sentence dump prose (the real DUMPED_AGENT shape: `;`
    // clauses + mid-sentence periods) stays unstructured — the
    // lesson text is kept verbatim, never manglesplit.
    let dumped = parse_when_prefix(DUMPED_AGENT);
    assert!(dumped.is_empty(), "multi-sentence agent prose: {dumped:?}");
    // Not a When-prefix: stays unstructured (free text kept).
    let free = parse_when_prefix(
        "Always run the fast test script in this repo before committing changes.",
    );
    assert!(free.is_empty(), "no prefix, no structure");
}

#[test]
fn ledger_blocks_reproposal_and_release_reopens() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let scope = "fpws:deadbeefcafe0001";
    let junk = "When `browser.run` fails (tool error), retry it with changed arguments (keys: actions) instead of repeating the failing form.";
    let mut lesson = Lesson::new(junk, sub(1_700_000_300));
    lesson.scope_glob = scope.to_owned();
    assert!(store.upsert_lesson(&lesson).is_err(), "first refusal");
    // Re-proposal: dropped silently (empty id), nothing stored.
    let again = store.upsert_lesson(&lesson).expect("silent drop");
    assert!(again.is_empty(), "ledgered proposal returns empty id");
    assert_eq!(store.count_lessons().expect("count"), 0);
    // Release reopens the text; the quality gate refuses it again
    // (reason recorded fresh) — the ledger never stores it.
    assert!(store.ledger_release(junk, scope).expect("release"));
    assert!(store.upsert_lesson(&lesson).is_err());
}

#[test]
fn candidate_without_contrast_never_injected() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let scope = "fpws:60041afdde00bd92";
    let mut candidate = Lesson::new(
        "When exploring this workspace takes many steps, go directly to `tools/helper.py`, `./ci/test.sh --fast` instead of browsing broadly first.",
        sub(1_700_000_400),
    );
    candidate.scope_glob = scope.to_owned();
    candidate.injectable = false;
    let id = store.upsert_lesson(&candidate).expect("candidate stores");
    assert!(!id.is_empty());
    // Never served by any retrieval path.
    assert!(
        store.lessons_for_scope(scope).expect("scope").is_empty(),
        "candidate invisible to scope retrieval"
    );
    assert!(
        store.lessons_for_fingerprint(scope).expect("fp").is_empty(),
        "candidate invisible to fingerprint retrieval"
    );
    assert_eq!(
        store.candidate_lessons().expect("candidates").len(),
        1,
        "listed as candidate"
    );
    // Agent-written lessons are exempt (no gate): stored injectable.
    let mut agent = Lesson::new(
        DUMPED_AGENT,
        LessonProvenance::agent_reported("s1", "s1", 1_700_000_401),
    );
    agent.scope_glob = scope.to_owned();
    let agent_id = store.upsert_lesson(&agent).expect("agent stores");
    assert!(!agent_id.is_empty());
    assert!(
        store
            .lessons_for_scope(scope)
            .expect("scope")
            .iter()
            .any(|l| l.id == agent_id),
        "agent lesson served"
    );
}

#[test]
fn evidence_rows_append_and_cap() {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let mut lesson = Lesson::new(
        "When `./tool` fails (non-zero exit): retry it with `./tool --format=json` (recovered in-turn)",
        LessonProvenance::agent_reported("s1", "s1", 1_700_000_500),
    );
    lesson.scope_glob = "subj:tool".to_owned();
    let id = store.upsert_lesson(&lesson).expect("store");
    for seq in 0..10i64 {
        store
            .append_lesson_evidence(&primecortex_memory::LessonEvidenceRow {
                lesson_id: id.clone(),
                session_id: "s1".to_owned(),
                turn: 1,
                seq,
                first_step: 0,
                last_step: 1,
                call_hashes: vec!["aa".to_owned()],
                recorded_at: 1_700_000_500 + seq,
            })
            .expect("append");
    }
    let rows = store.lesson_evidence(&id).expect("rows");
    assert_eq!(rows.len(), 8, "retention cap per (lesson, session)");
    assert_eq!(rows.first().expect("first").seq, 2, "oldest dropped");
}
