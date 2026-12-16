//! `memory lessons` listing proofs (moved out of
//! `memory_lessons.rs` for the file-size cap): table fields,
//! own sections, scope filter, JSON truthfulness, invalid rows.

use super::memory_lessons::{lessons_value, render_lessons_text};
use super::*;

fn seeded_store() -> primecortex_memory::MemoryStore {
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    let mut agent = primecortex_memory::Lesson::new(
        "When running this project's tests, use ./ci/test.sh --fast because \
         ci/test.sh sets PYTHONPATH so tests.dummy helper imports work here.",
        primecortex_memory::LessonProvenance::agent_reported("s1", "s1", 1_700_000_100),
    );
    agent.scope_glob = "fpws:60041afdde00bd92".to_owned();
    let agent_id = store.upsert_lesson(&agent).expect("agent lesson");
    store
        .record_injection_outcome(
            &agent_id,
            true,
            primecortex_memory::InjectionOutcome::Passed,
        )
        .expect("record");
    let mut auto = primecortex_memory::Lesson::new(
        "When the widget check in `crates/foo/widget.rs` fails, fix the cause \
         first and re-run its checks until they pass again today.",
        primecortex_memory::LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_200),
    );
    auto.scope_glob = "app/**".to_owned();
    store.upsert_lesson(&auto).expect("auto lesson");
    let mut junk = primecortex_memory::Lesson::new(
        "fs.edit app/textutil.py \u{2192} ok: {\"bytes\":111,\"path\":\"app/textutil.py\"}",
        primecortex_memory::LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_300),
    );
    junk.scope_glob = "app/**".to_owned();
    junk.force = true;
    store.upsert_lesson(&junk).expect("junk lesson");
    let insight = MemoryEntry::new(
        MemoryKind::Insight,
        "prefer structured output from the widget tool here".to_owned(),
    );
    store.upsert(&insight).expect("insight entry");
    let entry = MemoryEntry::new(
        MemoryKind::Lesson,
        "hand-written lesson entry about widgets and checks".to_owned(),
    );
    store.upsert(&entry).expect("lesson entry");
    store
}

#[test]
fn listing_shows_table_fields_and_own_sections() {
    let store = seeded_store();
    let text = render_lessons_text(&store, None, 20).expect("render");
    assert!(text.contains("lessons:\n"), "{text}");
    assert!(
        text.contains(
            "scope=fpws:60041afdde00bd92 trigger=task_start provenance=agent \
                       injections=1 helpful=1 harmful=0 probation=true"
        ),
        "table fields: {text}"
    );
    assert!(text.contains("provenance=auto"), "auto label: {text}");
    assert!(text.contains("invalid=true"), "junk row marked: {text}");
    assert!(text.contains("insights (expeL):"), "{text}");
    assert!(text.contains("memory entries (kind=lesson):"), "{text}");
    assert!(text.contains("prefer structured output"), "{text}");
    assert!(text.contains("hand-written lesson entry"), "{text}");
}

#[test]
fn scope_filter_and_json_are_truthful() {
    let store = seeded_store();
    let filtered = render_lessons_text(&store, Some("fpws:60041afdde00bd92"), 20).expect("render");
    assert!(filtered.contains("ci/test.sh --fast"), "{filtered}");
    assert!(
        !filtered.contains("crates/foo/widget.rs"),
        "other scope filtered out: {filtered}"
    );
    let value = lessons_value(&store, None, 20).expect("json");
    let lessons = value["lessons"].as_array().expect("lessons array");
    assert_eq!(lessons.len(), 3, "table rows: {value}");
    let invalid = lessons
        .iter()
        .filter(|l| l["invalid"].as_bool() == Some(true))
        .count();
    assert_eq!(invalid, 1, "exactly the junk row is invalid: {value}");
    assert_eq!(value["insights"].as_array().expect("insights").len(), 1);
    assert_eq!(
        value["lesson_entries"].as_array().expect("entries").len(),
        1
    );
    let total: i64 = lessons
        .iter()
        .map(|l| l["injections"].as_i64().unwrap_or(0))
        .sum();
    assert_eq!(total, 1, "injections come from the lessons table");
}
