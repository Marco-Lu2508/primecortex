//! T35 follow-up proofs: lessons written before the quality
//! gate existed (seeded here with `force`, which bypasses the
//! write-time validator) must never render — the serving_path
//! collectors skip them and log `store:invalid_skipped` rows.

use crate::agent::lessons::inject::{InjectionPlanRow, LessonTurnState};
use crate::agent::{Agent, AgentConfig};
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::ToolRegistry;
use std::sync::{Arc, Mutex};

const RAW_ECHO: &str = "fs.edit app/textutil.py \u{2192} ok: \
    {\"bytes\":111,\"path\":\"app/textutil.py\",\"replacements\":1}";
const TOOL_CHAIN: &str = "When exploring this workspace takes many steps, follow the short \
    path `fs.edit -> shell.run -> memory.add` directly instead of browsing broadly first.";
const VALID: &str = "When running this project's tests, use ./ci/test.sh --fast \
    (not plain python3 -m unittest), because ci/test.sh sets PYTHONPATH \
    so tests can import helper from tools/ in this project.";

fn agent_with(store: Arc<Mutex<primecortex_memory::MemoryStore>>) -> Agent {
    let cfg = AgentConfig {
        profile_store: Some(store),
        ..AgentConfig::default()
    };
    Agent::new(
        Arc::new(FakeProvider::text_only("ok")),
        Arc::new(ToolRegistry::new()),
        cfg,
    )
}

fn seed(
    store: &Arc<Mutex<primecortex_memory::MemoryStore>>,
    text: &str,
    scope: &str,
    force: bool,
) -> String {
    let mut lesson = primecortex_memory::Lesson::new(
        text,
        primecortex_memory::LessonProvenance::verified("pre-t35", "pre-t35", 1_600_000_000),
    );
    lesson.scope_glob = scope.to_owned();
    lesson.force = force;
    store
        .lock()
        .expect("lock")
        .upsert_lesson(&lesson)
        .expect("seed")
}

#[test]
fn invalid_lessons_never_render_at_turn_start() {
    let scope = "fpws:60041afdde00bd92";
    let store = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let raw_id = seed(&store, RAW_ECHO, scope, true);
    let chain_id = seed(&store, TOOL_CHAIN, scope, true);
    let valid_id = seed(&store, VALID, scope, false);
    let agent = agent_with(Arc::clone(&store));
    let mut state = LessonTurnState::default();
    let mut dynamic = String::new();
    let mut plan: Vec<InjectionPlanRow> = Vec::new();
    agent.inject_lessons_for_scope(
        "s-next",
        &[scope.to_owned()],
        &[primecortex_memory::LessonTrigger::TaskStart],
        "/tmp/ws",
        &mut state,
        &mut dynamic,
        &mut plan,
    );
    assert!(
        !dynamic.contains("ok:"),
        "raw echo never renders: {dynamic}"
    );
    assert!(
        !dynamic.contains("fs.edit ->"),
        "tool chain never renders: {dynamic}"
    );
    assert!(
        dynamic.contains("./ci/test.sh --fast"),
        "valid lesson renders: {dynamic}"
    );
    for junk_id in [&raw_id, &chain_id] {
        assert!(
            plan.iter().any(|r| r.1.as_str() == junk_id.as_str()
                && r.3 == "store:invalid_skipped"
                && !r.4),
            "skipped junk counted as invalid_skipped ({junk_id}): {plan:?}"
        );
    }
    assert!(
        plan.iter().any(|r| r.1 == valid_id && r.4),
        "valid lesson included: {plan:?}"
    );
}

#[test]
fn invalid_lessons_never_render_at_observation_time() {
    let url = "http://127.0.0.1:8123/archive/index.html";
    let scope = primecortex_memory::web_scope(url, "Archive");
    let store = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("store"),
    ));
    let junk_id = seed(&store, TOOL_CHAIN, &scope, true);
    let agent = agent_with(Arc::clone(&store));
    let mut state = LessonTurnState::default();
    let mut plan: Vec<InjectionPlanRow> = Vec::new();
    let mut content = serde_json::Value::String("archive page body".to_owned());
    agent.inject_web_lessons_for_browser_result(
        "browser.open",
        &serde_json::json!({ "url": url }),
        &mut content,
        &mut state,
        &mut plan,
        0,
    );
    assert_eq!(
        content,
        serde_json::Value::String("archive page body".to_owned()),
        "invalid lesson never appended to the tool result"
    );
    assert!(
        plan.iter()
            .any(|r| r.1 == junk_id && r.3 == "store:invalid_skipped" && !r.4),
        "observation-time skip counted: {plan:?}"
    );
}
