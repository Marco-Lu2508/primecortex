//! Reasoning-capability regression tests (v181): SSE frames,
//! discovered-models back-compatibility, capability overrides.

use super::*;
use crate::web::routes::providers::{
    DiscoveredModel, apply_discovered_caps, discovered_from_info, load_discovered_entries,
    load_discovered_models, save_discovered_entries,
};
use crate::web::routes::sse_frame;
use primecortex_provider::models_dev::{ReasoningVisibility, resolve_model_info};

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pc-reasoning-caps-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn sse_frames_carry_reasoning_usage_and_done_usage() {
    let frame = sse_frame(&TurnUiEvent::ReasoningUsage {
        reasoning_tokens: 42,
    });
    assert!(frame.starts_with("event: reasoning_usage"), "{frame}");
    assert!(frame.contains("\"reasoning_tokens\":42"), "{frame}");

    let done = sse_frame(&TurnUiEvent::Done {
        text: "x".into(),
        tools_run: vec![],
        steps: 1,
        finished_cleanly: true,
        stop_reason: "completed".into(),
        cancelled: false,
        prompt_tokens: 10,
        completion_tokens: 50,
        reasoning_tokens: 42,
    });
    assert!(done.contains("\"reasoning_tokens\":42"), "{done}");
    // total stays prompt + completion (reasoning is a subset).
    assert!(done.contains("\"total_tokens\":60"), "{done}");
}

#[test]
fn discovered_models_old_strings_and_new_objects_both_load() {
    let dir = tmpdir("load");
    std::fs::write(
        dir.join("discovered-models.json"),
        r#"{"google-vertex":["gemini-3.5-flash",{"id":"mistralai/mistral-medium-3","reasoning":false,"reasoning_efforts":[],"reasoning_visibility":"none"},{"id":"meta/muse-ember-1.1","reasoning":true,"reasoning_efforts":["low","max"],"reasoning_visibility":"encrypted_only","reasoning_wire_map":{"max":"xhigh"}}]}"#,
    )
    .expect("write fixture");
    let ids = load_discovered_models(&dir);
    assert_eq!(
        ids["google-vertex"],
        vec![
            "gemini-3.5-flash",
            "mistralai/mistral-medium-3",
            "meta/muse-ember-1.1"
        ]
    );
    let entries = load_discovered_entries(&dir);
    let mistral = resolve_model_info(None, "google-vertex", "mistralai/mistral-medium-3");
    let mistral = apply_discovered_caps(
        mistral,
        entries["google-vertex"]
            .iter()
            .find(|e| e.id() == "mistralai/mistral-medium-3"),
    );
    assert!(mistral.reasoning_efforts.is_empty());
    assert_eq!(mistral.reasoning_visibility, ReasoningVisibility::None);

    let muse = resolve_model_info(None, "google-vertex", "meta/muse-ember-1.1");
    let muse = apply_discovered_caps(
        muse,
        entries["google-vertex"]
            .iter()
            .find(|e| e.id() == "meta/muse-ember-1.1"),
    );
    assert_eq!(muse.reasoning_efforts, vec!["low", "max"]);
    assert_eq!(
        muse.reasoning_visibility,
        ReasoningVisibility::EncryptedOnly
    );
    assert_eq!(
        muse.reasoning_wire_map.get("max").map(String::as_str),
        Some("xhigh")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovered_roundtrip_writes_objects_only_for_caps() {
    let dir = tmpdir("roundtrip");
    let mut map = std::collections::BTreeMap::new();
    let plain = resolve_model_info(None, "openai", "gpt-4o");
    let capped = resolve_model_info(None, "google-vertex", "meta/muse-ember-1.1");
    map.insert(
        "x".to_owned(),
        vec![
            DiscoveredModel::Id("plain-1".to_owned()),
            discovered_from_info(&plain),
            discovered_from_info(&capped),
        ],
    );
    save_discovered_entries(&dir, &map).expect("save");
    let raw = std::fs::read_to_string(dir.join("discovered-models.json")).expect("read");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("json");
    let arr = value["x"].as_array().expect("array");
    // Legacy entry stays a plain string (old readers unaffected).
    assert_eq!(arr[0], serde_json::json!("plain-1"));
    // gpt-4o has no reasoning: stored as an override object so
    // the picker keeps the control hidden across restarts.
    assert_eq!(arr[1]["reasoning"], serde_json::json!(false));
    assert_eq!(
        arr[2]["reasoning_visibility"],
        serde_json::json!("encrypted_only")
    );
    let loaded = load_discovered_models(&dir);
    assert_eq!(loaded["x"].len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}
