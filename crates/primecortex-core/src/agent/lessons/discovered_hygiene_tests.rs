//! T37 discovered-lesson hygiene proofs: pattern (a) never
//! teaches a meta-tool retry, pattern (c) lists only complete
//! commands from successful `shell.run` calls (no `;` fragments,
//! no `---`, no flags merged across a pipeline), and files the
//! agent itself wrote never count as navigation (no
//! output-only path lessons).

use super::super::discovered_guard::guard_discovered_text;
use super::tests::{answer, call, result, shell_ok};
use super::*;
use primecortex_types::Message;

fn read_ok(id: &str, path: &str) -> Vec<Message> {
    vec![
        call(id, "fs.read", serde_json::json!({ "path": path })),
        result(
            id,
            "fs.read",
            serde_json::json!({ "ok": true, "content": "data" }),
            false,
        ),
    ]
}

#[test]
fn pattern_a_meta_tool_retry_yields_no_lesson() {
    // Exact T35 store shape: `memory.add` failed, then succeeded
    // with a changed `text` argument. A bookkeeping-tool retry
    // is not a workspace procedure.
    let history = vec![
        Message::user("save that procedure"),
        call(
            "c1",
            "memory.add",
            serde_json::json!({ "text": "short note", "kind": "lesson" }),
        ),
        result(
            "c1",
            "memory.add",
            serde_json::json!({ "error": "save failed" }),
            true,
        ),
        call(
            "c2",
            "memory.add",
            serde_json::json!({ "text": "a longer reusable procedure note", "kind": "lesson" }),
        ),
        result(
            "c2",
            "memory.add",
            serde_json::json!({ "ok": true, "id": "m1" }),
            false,
        ),
        answer("Saved."),
    ];
    let facts = detect_discovered(&history, "/tmp/ws");
    assert!(
        facts.iter().all(|f| f.kind != DiscoveredKind::FailedRetry),
        "meta-tool retry must yield no pattern-(a) lesson: {facts:?}"
    );
}

#[test]
fn pattern_c_pipeline_yields_only_complete_commands() {
    // A successful compound shell run: the lesson may keep the
    // complete `./tool --format=json` segment, but must not merge
    // its flag onto `cat`, must not keep `;`/`---` fragments, and
    // must not list the answer file the agent wrote itself.
    let mut history = vec![Message::user("list the cities as json")];
    history.extend(read_ok("c1", "notes-a.txt"));
    history.extend(read_ok("c2", "notes-b.txt"));
    history.extend(read_ok("c3", "notes-c.txt"));
    history.extend(read_ok("c4", "cities.csv"));
    let pipeline = "cat cities.csv | ./tool --format=json > answer.txt";
    history.push(call(
        "c5",
        "shell.run",
        serde_json::json!({ "command": pipeline }),
    ));
    history.push(result("c5", "shell.run", shell_ok(pipeline), false));
    history.push(call(
        "c6",
        "fs.write",
        serde_json::json!({ "path": "answer.txt", "content": "{}" }),
    ));
    history.push(result(
        "c6",
        "fs.write",
        serde_json::json!({ "ok": true, "path": "answer.txt" }),
        false,
    ));
    history.extend(read_ok("c7", "answer.txt"));
    history.push(answer("Wrote the JSON list."));
    let facts = detect_discovered(&history, "/tmp/ws");
    let explore = facts
        .iter()
        .find(|f| f.kind == DiscoveredKind::Exploration)
        .unwrap_or_else(|| panic!("pattern (c) must fire with clean structure: {facts:?}"));
    let text = template_lesson(explore);
    let guarded = guard_discovered_text(&text, "Wrote the JSON list.", "/tmp/ws")
        .unwrap_or_else(|| panic!("path lesson must survive the guard: {text}"));
    assert!(
        guarded.contains("./tool --format=json"),
        "complete segment kept: {guarded}"
    );
    assert!(
        guarded.contains("cities.csv"),
        "input read before the write kept: {guarded}"
    );
    assert!(
        !guarded.contains("answer.txt"),
        "self-written output file is not navigation: {guarded}"
    );
    assert!(
        !guarded.contains("cat --format=json"),
        "flags must not merge across pipeline segments: {guarded}"
    );
    assert!(!guarded.contains("---"), "no garbled fragments: {guarded}");
}

#[test]
fn pattern_c_output_only_turn_yields_no_lesson() {
    // The turn only wrote (and read back) its own answer file:
    // no input read, no successful command — no path lesson.
    let mut history = vec![Message::user("write the answer")];
    for i in 0..3 {
        let wid = format!("w{i}");
        history.push(call(
            &wid,
            "fs.write",
            serde_json::json!({ "path": "answer.txt", "content": format!("v{i}") }),
        ));
        history.push(result(
            &wid,
            "fs.write",
            serde_json::json!({ "ok": true, "path": "answer.txt" }),
            false,
        ));
        history.extend(read_ok(&format!("r{i}"), "answer.txt"));
    }
    history.push(answer("Done."));
    let facts = detect_discovered(&history, "/tmp/ws");
    assert!(
        facts.iter().all(|f| f.kind != DiscoveredKind::Exploration),
        "output-only turn must yield no pattern-(c) lesson: {facts:?}"
    );
}

#[test]
fn pattern_c_meta_tool_exploration_yields_no_lesson() {
    // Six successful bookkeeping calls naming a path: their
    // targets are not workspace navigation structure.
    let mut history = vec![Message::user("file those notes")];
    for i in 0..6 {
        let id = format!("c{i}");
        history.push(call(
            &id,
            "memory.add",
            serde_json::json!({ "path": "notes.txt", "text": format!("note {i}") }),
        ));
        history.push(result(
            &id,
            "memory.add",
            serde_json::json!({ "ok": true, "id": format!("m{i}") }),
            false,
        ));
    }
    history.push(answer("Filed."));
    let facts = detect_discovered(&history, "/tmp/ws");
    assert!(
        facts.iter().all(|f| f.kind != DiscoveredKind::Exploration),
        "meta-tool targets are not a navigation path: {facts:?}"
    );
}
