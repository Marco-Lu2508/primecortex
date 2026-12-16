//! T32 review follow-up proofs: procedure-keeping shapes
//! (item 4) and observation-time web injection (item 3).

use super::super::discovered_guard::guard_discovered_text;
use super::tests::{answer, call, result, shell_fail, shell_ok};
use super::*;
use crate::agent::*;

#[test]
fn failed_retry_lesson_keeps_changed_flag_with_enum_value() {
    // T32 review item 4: the lesson must carry the discovered
    // procedure — program + added flag with its enumerated value
    // — while answer values stay out.
    let history = vec![
        Message::user("list the cities"),
        call(
            "c1",
            "shell.run",
            serde_json::json!({ "command": "./tool" }),
        ),
        result(
            "c1",
            "shell.run",
            serde_json::json!({
                "exit_code": 2, "stdout": "", "stderr": "error: --format is required"
            }),
            false,
        ),
        call(
            "c2",
            "shell.run",
            serde_json::json!({ "command": "./tool --format=json" }),
        ),
        result("c2", "shell.run", shell_ok("./tool --format=json"), false),
        answer("The city is Paris with population 2148000."),
    ];
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let facts = detect_discovered(&history, &cwd);
    assert_eq!(facts.len(), 1, "{facts:?}");
    assert_eq!(facts[0].kind, DiscoveredKind::FailedRetry);
    assert_eq!(facts[0].subject, "tool", "subject from ./tool: {facts:?}");
    let text = template_lesson(&facts[0]);
    assert!(text.contains("tool"), "program kept: {text}");
    assert!(text.contains("--format=json"), "changed flag kept: {text}");
    let guarded = guard_discovered_text(&text, "The city is Paris with population 2148000.", &cwd)
        .expect("guarded");
    assert!(
        guarded.contains("--format=json"),
        "guard keeps flag: {guarded}"
    );
    assert!(
        !guarded.contains("Paris"),
        "answer name stripped: {guarded}"
    );
    assert!(
        !guarded.contains("2148000"),
        "answer number stripped: {guarded}"
    );
}

#[test]
fn verify_retry_template_names_passing_check_command() {
    // T32 review item 4: the (b) fallback names the check command
    // that passed, flags included.
    let history = vec![
        Message::user("fix and verify"),
        call(
            "c1",
            "shell.run",
            serde_json::json!({ "command": "./ci/test.sh --fast" }),
        ),
        result("c1", "shell.run", shell_fail("./ci/test.sh --fast"), false),
        call(
            "c2",
            "shell.run",
            serde_json::json!({ "command": "./ci/test.sh --fast" }),
        ),
        result("c2", "shell.run", shell_ok("./ci/test.sh --fast"), false),
        answer("Checks pass."),
    ];
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let facts = detect_discovered(&history, &cwd);
    let verify = facts
        .iter()
        .find(|f| f.kind == DiscoveredKind::VerifyRetry)
        .unwrap_or_else(|| panic!("pattern (b) must fire: {facts:?}"));
    assert_eq!(verify.subject, "ci/test.sh", "{verify:?}");
    let text = template_lesson(verify);
    assert!(
        text.contains("./ci/test.sh --fast"),
        "passing command named: {text}"
    );
}

#[test]
fn web_lessons_append_at_observation_time_once_with_attribution() {
    // T32 review item 3: same path pattern + same title tokens on
    // a different port serves at the first successful browser.open
    // result; a different title does not; once per turn; the
    // lesson lands in rendered state (attribution input).
    use crate::agent::lessons::inject::{InjectionPlanRow, LessonTurnState};
    use crate::agent::{Agent, AgentConfig};
    use primecortex_provider::fake::FakeProvider;
    use std::sync::Mutex;

    const LESSON: &str =
        "When opening the order board page, use `browser.open` on the items path directly";
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    {
        let mut lesson = primecortex_memory::Lesson::new(
            LESSON,
            primecortex_memory::LessonProvenance::verified("t32w", "s1", 1_700_000_000),
        );
        lesson.scope_glob =
            primecortex_memory::web_scope("http://127.0.0.1:8912/items/42", "Order Board");
        memory
            .lock()
            .expect("lock")
            .upsert_lesson(&lesson)
            .expect("write web lesson");
    }
    let provider: Arc<dyn primecortex_provider::Provider> =
        Arc::new(FakeProvider::text_only("ready"));
    let agent = Agent::new(
        provider,
        Arc::new(primecortex_tools::ToolRegistry::new()),
        AgentConfig {
            profile_store: Some(Arc::clone(&memory)),
            ..AgentConfig::default()
        },
    );
    let args = serde_json::json!({ "url": "http://localhost:7001/items/99" });
    let mut state = LessonTurnState::default();
    let mut plan: Vec<InjectionPlanRow> = Vec::new();

    // Different port, same path pattern + title tokens → served.
    let mut content = serde_json::json!({ "url": "http://localhost:7001/items/99", "title": "Order Board", "text": "hi" });
    agent.inject_web_lessons_for_browser_result(
        "browser.open",
        &args,
        &mut content,
        &mut state,
        &mut plan,
        3,
    );
    let rendered = content.to_string();
    assert!(rendered.contains("Lessons for this page"), "{rendered}");
    assert!(rendered.contains(LESSON), "{rendered}");
    if let Some(idx) = rendered.find("lessons_for_this_page") {
        // SAFETY-UTF8: `idx` is a boundary in `rendered` per `find`.
        #[allow(clippy::string_slice)]
        let excerpt_src = &rendered[idx..];
        eprintln!(
            "WEB_OBSERVATION_EXCERPT: {}",
            excerpt_src.chars().take(320).collect::<String>()
        );
    }
    assert_eq!(
        state.rendered.len(),
        1,
        "attribution sees the lesson rendered"
    );
    assert_eq!(state.rendered[0].sent_at_call, Some(3));
    assert!(
        plan.iter().any(|r| r.0 == "lesson" && r.4),
        "plan rows: {plan:?}"
    );

    // Once per turn per structure: a second open appends nothing.
    let mut content2 = content.clone();
    agent.inject_web_lessons_for_browser_result(
        "browser.open",
        &args,
        &mut content2,
        &mut state,
        &mut plan,
        4,
    );
    assert_eq!(state.rendered.len(), 1, "still one rendered lesson");
    assert_eq!(
        content2
            .to_string()
            .matches("Lessons for this page")
            .count(),
        1,
        "block appears once"
    );

    // Same path, different title → not served (fresh state).
    let mut state2 = LessonTurnState::default();
    let mut plan2: Vec<InjectionPlanRow> = Vec::new();
    let mut other = serde_json::json!({ "url": "http://localhost:7001/items/99", "title": "Cart Summary", "text": "hi" });
    agent.inject_web_lessons_for_browser_result(
        "browser.open",
        &args,
        &mut other,
        &mut state2,
        &mut plan2,
        0,
    );
    assert!(
        !other.to_string().contains("Lessons for this page"),
        "{other}"
    );
    assert!(state2.rendered.is_empty());
}
