//! T32 discovered-procedure unit proofs: pattern detection for
//! (a)/(b)/(c) and every guard rule (answer values, secrets,
//! absolute paths, ports) on `guard_discovered_text`.

use super::super::discovered_guard::{contains_secret_like, guard_discovered_text};
use super::*;
use crate::agent::*;

pub(super) fn call(id: &str, name: &str, args: serde_json::Value) -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentPart::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: args,
        }],
    }
}

pub(super) fn result(id: &str, name: &str, content: serde_json::Value, is_error: bool) -> Message {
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

pub(super) fn shell_ok(command: &str) -> serde_json::Value {
    serde_json::json!({ "command": command, "exit_code": 0, "timed_out": false, "stdout": "ok", "stderr": "" })
}

pub(super) fn shell_fail(command: &str) -> serde_json::Value {
    serde_json::json!({ "command": command, "exit_code": 1, "timed_out": false, "stdout": "", "stderr": "boom" })
}

pub(super) fn answer(text: &str) -> Message {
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
fn tool_names_only_exploration_yields_no_lesson() {
    // T35 item 1: six browser calls over one URL with no links
    // carry no navigation structure — pattern (c) writes nothing.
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
    assert!(
        facts.iter().all(|f| f.kind != DiscoveredKind::Exploration),
        "no links named, so no pattern-(c) lesson: {facts:?}"
    );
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
fn code_value_only_change_yields_no_lesson() {
    // T35 item 2: `python3 -c "…"` changing only its quoted code
    // value is not an interface change — no lesson, so no script
    // text can leak either.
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
    assert!(
        facts.is_empty(),
        "code-value-only change teaches no interface procedure: {facts:?}"
    );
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
    // T51: only TYPED parameters slot (the price -> year slot);
    // ordinary words (the customer name) drop, codes drop with
    // their frame kept — and NO untyped `<value from the task>`
    // may survive into stored text at all.
    assert!(
        guarded.contains("<year from the task>"),
        "price becomes the typed year slot: {guarded}"
    );
    assert!(
        !guarded.contains("<value from the task>"),
        "untyped slot must never be stored (T51): {guarded}"
    );
    assert!(
        !guarded.contains("<value>"),
        "raw placeholder refused: {guarded}"
    );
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
