//! T35 discovered-lesson quality proofs: pattern (c) must carry
//! navigation structure (link texts + path pattern) or write
//! nothing, pattern (a) must refuse plumbing-only changes, and
//! attribution must demote injected-but-unhelpful lessons.

use super::super::discovered_guard::guard_discovered_text;
use super::tests::{answer, call, result};
use super::*;
use crate::agent::lessons::subtraj::attribute_rendered_lessons;
use crate::agent::{LessonStoreMode, RenderedLesson};
use primecortex_types::Message;

fn browser_history() -> Vec<Message> {
    let page = |id: &str, url: &str, title: &str, links: serde_json::Value| {
        vec![
            call(id, "browser.open", serde_json::json!({ "url": url })),
            result(
                id,
                "browser.open",
                serde_json::json!({ "url": url, "title": title, "links": links }),
                false,
            ),
        ]
    };
    let snap = |id: &str, url: &str, title: &str| {
        vec![
            call(id, "browser.snapshot", serde_json::json!({ "url": url })),
            result(
                id,
                "browser.snapshot",
                serde_json::json!({ "url": url, "title": title, "text": "page body" }),
                false,
            ),
        ]
    };
    let mut history = vec![Message::user(
        "What is the listed price in the archive? http://127.0.0.1:8123/index.html",
    )];
    history.extend(page(
        "c1",
        "http://127.0.0.1:8123/index.html",
        "Shop Index",
        serde_json::json!([
            { "text": "Archive", "href": "http://127.0.0.1:8123/archive/index.html" }
        ]),
    ));
    history.extend(snap("c2", "http://127.0.0.1:8123/index.html", "Shop Index"));
    history.extend(page(
        "c3",
        "http://127.0.0.1:8123/archive/index.html",
        "Archive",
        serde_json::json!([
            { "text": "2024 prices", "href": "http://127.0.0.1:8123/archive/2024.html" }
        ]),
    ));
    history.extend(snap(
        "c4",
        "http://127.0.0.1:8123/archive/index.html",
        "Archive",
    ));
    history.extend(page(
        "c5",
        "http://127.0.0.1:8123/archive/2024.html",
        "2024 prices",
        serde_json::json!([]),
    ));
    history.extend(snap(
        "c6",
        "http://127.0.0.1:8123/archive/2024.html",
        "2024 prices",
    ));
    history.push(answer("The listed price is 4815 euros."));
    history
}

#[test]
fn pattern_c_browser_lesson_carries_link_texts_and_path_pattern() {
    let history = browser_history();
    let facts = detect_discovered(&history, "/tmp/ws");
    let explore = facts
        .iter()
        .find(|f| f.kind == DiscoveredKind::Exploration)
        .unwrap_or_else(|| panic!("pattern (c) must fire with navigation structure: {facts:?}"));
    let text = template_lesson(explore);
    let guarded = guard_discovered_text(&text, "The listed price is 4815 euros.", "/tmp/ws")
        .unwrap_or_else(|| panic!("path lesson must survive the guard: {text}"));
    assert!(guarded.contains("Archive"), "link text kept: {guarded}");
    assert!(
        guarded.contains("2024 prices"),
        "second link text kept: {guarded}"
    );
    assert!(
        guarded.contains("/archive/{n}.html"),
        "path pattern kept: {guarded}"
    );
    assert!(
        !guarded.contains("4815"),
        "answer value must not leak: {guarded}"
    );
    assert!(
        !guarded.contains("browser.open") && !guarded.contains("browser.snapshot"),
        "no tool-name chain: {guarded}"
    );
}

#[test]
fn pattern_c_tool_names_only_yields_no_lesson() {
    let mut history = vec![Message::user("look around the site")];
    for i in 0..6 {
        let id = format!("c{i}");
        let tool = if i % 2 == 0 {
            "browser.snapshot"
        } else {
            "browser.open"
        };
        history.push(call(&id, tool, serde_json::json!({ "session": "s1" })));
        history.push(result(&id, tool, serde_json::json!({ "ok": true }), false));
    }
    history.push(answer("Nothing concrete was found anywhere."));
    let facts = detect_discovered(&history, "/tmp/ws");
    assert!(
        facts.iter().all(|f| f.kind != DiscoveredKind::Exploration),
        "tool names alone carry no navigation structure: {facts:?}"
    );
}

#[test]
fn pattern_a_plumbing_only_change_yields_no_lesson() {
    let history = vec![
        Message::user("snapshot the page"),
        call(
            "c1",
            "browser.snapshot",
            serde_json::json!({ "session": "alpha", "ref": "main" }),
        ),
        result(
            "c1",
            "browser.snapshot",
            serde_json::json!({ "error": "snapshot unavailable" }),
            true,
        ),
        call(
            "c2",
            "browser.snapshot",
            serde_json::json!({ "session": "beta", "ref": "main" }),
        ),
        result(
            "c2",
            "browser.snapshot",
            serde_json::json!({ "ok": true, "text": "page body" }),
            false,
        ),
        answer("The snapshot worked in the end."),
    ];
    let facts = detect_discovered(&history, "/tmp/ws");
    assert!(
        facts.iter().all(|f| f.kind != DiscoveredKind::FailedRetry),
        "session-only change is plumbing, not a procedure: {facts:?}"
    );
}

#[test]
fn unhelpful_injected_lesson_is_demoted_after_two_long_turns() {
    // T52: the legacy T35 unhelpful path is REMOVED — a
    // not-followed lesson is Ignored (never harmful, never
    // demoted by in-turn attribution alone). Demotion needs
    // followed+harmful verdicts from distinct sessions (see
    // `lesson_t52::demotion_needs_distinct_sessions_and_harmful_above_helpful`).
    let store = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let text = "When the widget check fails, fix `crates/foo/widget.rs` and \
                re-run `cargo test` for `crates/foo/widget.rs` until it passes.";
    let lesson = primecortex_memory::Lesson::new(
        text,
        primecortex_memory::LessonProvenance::sub_trajectory("t35", "t35", 1_700_000_000),
    );
    let id = {
        let guard = store.lock().expect("lock");
        guard.upsert_lesson(&lesson).expect("insert")
    };
    // Two turns: lesson rendered, never followed (later calls name
    // unrelated paths), steps far above the task-class p50.
    let signal = crate::reflect::TurnSignal {
        finished_cleanly: true,
        steps: 20,
        task_p50_steps: Some(5),
        ..Default::default()
    };
    let rendered = vec![RenderedLesson {
        id: id.clone(),
        text: text.to_owned(),
        action: String::new(),
        exclude: Vec::new(),
        sent_at_call: Some(0),
    }];
    let call_log = vec!["{\"path\":\"notes/unrelated.txt\"}".to_owned()];
    for _ in 0..2 {
        attribute_rendered_lessons(
            Some(&store),
            LessonStoreMode::ReadWrite,
            &rendered,
            &call_log,
            &signal,
        );
    }
    let guard = store.lock().expect("lock");
    let stored = guard.get_lesson(&id).expect("get").expect("row");
    assert_eq!(
        (stored.helpful, stored.harmful, stored.unhelpful_injections),
        (0, 0, 0),
        "not-followed is Ignored under T52 (no legacy demotion): {stored:?}"
    );
    let served = guard
        .lessons_for_scope("crates/foo/widget.rs")
        .expect("served");
    assert!(
        served.iter().any(|l| l.id == id),
        "ignored lesson stays served (demotion needs real harm): {served:?}"
    );
}

// T35 item 4 deterministic serving proof: a store holding the
// agent-reported CI lesson plus two auto lessons serves the
// agent lesson FIRST in the next instance's lesson block.
#[test]
fn agent_reported_lesson_renders_first_for_exact_fingerprint() {
    use crate::agent::lessons::inject::{InjectionPlanRow, LessonTurnState};
    use crate::agent::{Agent, AgentConfig};
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::ToolRegistry;

    let scope = "fpws:60041afdde00bd92";
    let mem = std::sync::Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    for text in [
        "When exploring this workspace takes many steps, go directly to \
         `crates/foo/widget.rs` instead of browsing broadly first today.",
        "When the widget check in `crates/foo/widget.rs` fails, fix the cause \
         first and re-run its checks until they pass again today.",
    ] {
        let mut auto = primecortex_memory::Lesson::new(
            text,
            primecortex_memory::LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_200),
        );
        auto.scope_glob = scope.to_owned();
        let id = mem
            .lock()
            .expect("lock")
            .upsert_lesson(&auto)
            .expect("auto");
        for _ in 0..2 {
            mem.lock()
                .expect("lock")
                .record_injection_outcome(&id, false, primecortex_memory::InjectionOutcome::Unknown)
                .expect("record");
        }
    }
    let agent_text = "When running this project's tests, use ./ci/test.sh --fast \
        (not plain python3 -m unittest), because ci/test.sh sets PYTHONPATH \
        so tests can import helper from tools/ in this project.";
    let mut agent_lesson = primecortex_memory::Lesson::new(
        agent_text,
        primecortex_memory::LessonProvenance::agent_reported("s1", "s1", 1_700_000_000),
    );
    agent_lesson.scope_glob = scope.to_owned();
    let agent_id = mem
        .lock()
        .expect("lock")
        .upsert_lesson(&agent_lesson)
        .expect("agent lesson");

    let cfg = AgentConfig {
        profile_store: Some(std::sync::Arc::clone(&mem)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        std::sync::Arc::new(FakeProvider::text_only("ok")),
        std::sync::Arc::new(ToolRegistry::new()),
        cfg,
    );
    let mut state = LessonTurnState::default();
    let mut dynamic = String::new();
    let mut plan: Vec<InjectionPlanRow> = Vec::new();
    agent.inject_lessons_for_scope(
        "s-next-instance",
        &[scope.to_owned()],
        &[primecortex_memory::LessonTrigger::TaskStart],
        "/tmp/ws",
        &mut state,
        &mut dynamic,
        &mut plan,
    );
    let first_included = plan
        .iter()
        .find(|r| r.4)
        .unwrap_or_else(|| panic!("a lesson must render: {plan:?}"));
    assert_eq!(
        first_included.1, agent_id,
        "agent-reported lesson renders first: {plan:?}"
    );
    let agent_pos = dynamic
        .find("./ci/test.sh --fast")
        .unwrap_or_else(|| panic!("agent lesson in block: {dynamic}"));
    assert!(
        dynamic
            .find("crates/foo/widget.rs")
            .is_none_or(|p| agent_pos < p),
        "agent text precedes auto texts: {dynamic}"
    );
}
