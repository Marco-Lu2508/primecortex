//! T32 discovered-procedure unit proofs: pattern detection for
//! (a)/(b)/(c) and every guard rule (answer values, secrets,
//! absolute paths, ports) on `guard_discovered_text`.

use super::super::discovered_guard::{contains_secret_like, guard_discovered_text};
use super::*;

fn call(id: &str, name: &str, args: serde_json::Value) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentPart::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: args,
        }],
    }
}

fn result(id: &str, name: &str, content: serde_json::Value, is_error: bool) -> Message {
    Message {
        role: Role::Tool,
        content: vec![ContentPart::ToolResult {
            tool_call_id: id.to_owned(),
            name: name.to_owned(),
            content,
            is_error,
        }],
    }
}

fn shell_ok(command: &str) -> serde_json::Value {
    serde_json::json!({ "command": command, "exit_code": 0, "timed_out": false, "stdout": "ok", "stderr": "" })
}

fn shell_fail(command: &str) -> serde_json::Value {
    serde_json::json!({ "command": command, "exit_code": 1, "timed_out": false, "stdout": "", "stderr": "boom" })
}

fn answer(text: &str) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentPart::Text {
            text: text.to_owned(),
        }],
    }
}

#[test]
fn detects_failed_then_succeeded_with_changed_arguments() {
    let history = vec![
        Message::user("format the data now"),
        call(
            "c1",
            "shell.run",
            serde_json::json!({ "command": "python3 fmt.py" }),
        ),
        result("c1", "shell.run", shell_fail("python3 fmt.py"), false),
        call(
            "c2",
            "shell.run",
            serde_json::json!({ "command": "python3 fmt.py --compact" }),
        ),
        result(
            "c2",
            "shell.run",
            shell_ok("python3 fmt.py --compact"),
            false,
        ),
        answer("Formatted the file successfully."),
    ];
    let facts = detect_discovered(&history, "/tmp/ws");
    assert_eq!(facts.len(), 1, "exactly pattern (a): {facts:?}");
    assert_eq!(facts[0].kind, DiscoveredKind::FailedRetry);
    assert_eq!(facts[0].fail_class, "non-zero exit");
    let text = template_lesson(&facts[0]);
    assert!(text.starts_with("When "), "{text}");
    assert!(
        text.contains("python3") && text.contains("--compact"),
        "{text}"
    );
    let verdict = primecortex_memory::lessons::check_lesson_specificity(&text, "", None);
    assert!(
        verdict.passed,
        "template must pass specificity: {verdict:?}"
    );
}

#[test]
fn detects_verification_failed_then_passed() {
    let history = vec![
        Message::user("fix and verify the crate"),
        call(
            "c1",
            "shell.run",
            serde_json::json!({ "command": "cargo test" }),
        ),
        result("c1", "shell.run", shell_fail("cargo test"), false),
        call(
            "c2",
            "shell.run",
            serde_json::json!({ "command": "cargo test" }),
        ),
        result("c2", "shell.run", shell_ok("cargo test"), false),
        answer("All checks pass now."),
    ];
    let facts = detect_discovered(&history, "/tmp/ws");
    assert!(
        facts.iter().any(|f| f.kind == DiscoveredKind::VerifyRetry),
        "pattern (b) must fire: {facts:?}"
    );
    let verify = facts
        .iter()
        .find(|f| f.kind == DiscoveredKind::VerifyRetry)
        .expect("verify fact");
    let text = template_lesson(verify);
    assert!(text.contains("cargo test"), "{text}");
}

#[test]
fn detects_long_exploration_compressed_path() {
    let mut history = vec![Message::user("find the notice on the site")];
    let tools = [
        "browser.open",
        "browser.snapshot",
        "browser.open",
        "browser.snapshot",
        "browser.click",
        "browser.snapshot",
    ];
    for (i, tool) in tools.iter().enumerate() {
        let id = format!("c{i}");
        history.push(call(
            &id,
            tool,
            serde_json::json!({ "url": "http://h:8123/x" }),
        ));
        history.push(result(
            &id,
            tool,
            serde_json::json!({ "ok": true, "title": "Notice Board" }),
            false,
        ));
    }
    history.push(answer("The notice says the office opens at nine."));
    let facts = detect_discovered(&history, "/tmp/ws");
    let explore = facts
        .iter()
        .find(|f| f.kind == DiscoveredKind::Exploration)
        .unwrap_or_else(|| panic!("pattern (c) must fire: {facts:?}"));
    let text = template_lesson(explore);
    assert!(text.starts_with("When exploring"), "{text}");
    assert!(text.contains("browser."), "{text}");
}

#[test]
fn usage_output_counts_as_failure() {
    let history = vec![
        Message::user("run the formatter"),
        call(
            "c1",
            "shell.run",
            serde_json::json!({ "command": "fmttool" }),
        ),
        result(
            "c1",
            "shell.run",
            serde_json::json!({ "exit_code": 2, "stdout": "usage: fmttool --required flag missing", "stderr": "" }),
            false,
        ),
        call(
            "c2",
            "shell.run",
            serde_json::json!({ "command": "fmttool --fast" }),
        ),
        result("c2", "shell.run", shell_ok("fmttool --fast"), false),
        answer("Formatted now."),
    ];
    let facts = detect_discovered(&history, "/tmp/ws");
    assert_eq!(facts.len(), 1, "{facts:?}");
    assert_eq!(facts[0].fail_class, "usage error");
}

#[test]
fn success_shape_excludes_interpreter_code_values() {
    // Regression from the injection proof: `python3 -c "…"` must
    // not leak the script text into the lesson shape.
    let history = vec![
        Message::user("write the file"),
        call(
            "c1",
            "shell.run",
            serde_json::json!({ "command": "python3 -c \"raise SystemExit(1)\"" }),
        ),
        result(
            "c1",
            "shell.run",
            shell_fail("python3 -c \"raise SystemExit(1)\""),
            false,
        ),
        call(
            "c2",
            "shell.run",
            serde_json::json!({ "command": "python3 -c \"open('out.txt','w').write('one')\"" }),
        ),
        result(
            "c2",
            "shell.run",
            shell_ok("python3 -c \"open('out.txt','w').write('one')\""),
            false,
        ),
        answer("Wrote the file."),
    ];
    let facts = detect_discovered(&history, "/tmp/ws");
    assert_eq!(facts.len(), 1, "{facts:?}");
    assert_eq!(facts[0].shape, "python3", "shape: {}", facts[0].shape);
    let text = template_lesson(&facts[0]);
    assert!(!text.contains("out.txt"), "no value leak: {text}");
    assert!(!text.contains("write('one')"), "no code leak: {text}");
}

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
    use primecortex_provider::Provider as _;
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
        eprintln!(
            "WEB_OBSERVATION_EXCERPT: {}",
            rendered[idx..].chars().take(320).collect::<String>()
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

const FINAL: &str = "The total is 4213 euros for customer Zweigwerk, code ZX-9917.";

#[test]
fn guard_strips_answer_values_paths_and_ports() {
    let draft = "When `deploytool` fails, retry with `--fast` on \
                 http://127.0.0.1:8912/items/42 and read /tmp/pc-harness-xyz/out.txt \
                 to confirm the 4213 total for Zweigwerk (code ZX-9917).";
    let guarded = guard_discovered_text(draft, FINAL, "/tmp/pc-harness-xyz")
        .expect("draft must survive sanitized");
    assert!(!guarded.contains("4213"), "price stripped: {guarded}");
    assert!(!guarded.contains("Zweigwerk"), "name stripped: {guarded}");
    assert!(!guarded.contains("ZX-9917"), "code stripped: {guarded}");
    assert!(!guarded.contains("8912"), "port stripped: {guarded}");
    assert!(!guarded.contains("127.0.0.1"), "host stripped: {guarded}");
    assert!(!guarded.contains("/tmp/"), "abs path stripped: {guarded}");
    assert!(guarded.contains("<value>"), "placeholder left: {guarded}");
    assert!(
        guarded.contains("items/{n}"),
        "path pattern kept: {guarded}"
    );
}

#[test]
fn guard_refuses_secrets() {
    let secret = "a".repeat(20);
    let draft = format!("When `tool` fails, retry with password={secret}12345678abcd now");
    assert!(contains_secret_like(&draft));
    assert!(
        guard_discovered_text(&draft, FINAL, "/tmp/ws").is_none(),
        "secret draft must be refused"
    );
    let key_like = format!(
        "When `tool` fails, retry with token {} now please",
        "Ab3d".repeat(10)
    );
    assert!(
        guard_discovered_text(&key_like, FINAL, "/tmp/ws").is_none(),
        "long mixed token must be refused: {key_like}"
    );
}

#[test]
fn guard_keeps_clean_template_intact() {
    let facts = DiscoveredFacts {
        kind: DiscoveredKind::FailedRetry,
        tool: "shell.run".to_owned(),
        program: "python3".to_owned(),
        shape: "python3 --compact".to_owned(),
        subject: String::new(),
        fail_class: "non-zero exit".to_owned(),
    };
    let text = template_lesson(&facts);
    let guarded = guard_discovered_text(&text, FINAL, "/tmp/ws").expect("template survives");
    assert_eq!(guarded, text);
}
