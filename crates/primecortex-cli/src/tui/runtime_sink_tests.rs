//! E19 sink test for `TuiPersistSink` (kept out of the oversize
//! `runtime.rs`).

use super::*;

#[test]
fn tui_persist_sink_strips_vision_blob_before_save() {
    // E19 (T40-A): the TUI sink must not persist transient
    // base64 vision blobs, exactly like the web sink.
    use primecortex_types::{ContentPart, Role};
    let blob = format!("data:image/png;base64,{}", "QUJD".repeat(64));
    let history = vec![
        Message::user("look at this"),
        Message {
            role: Role::Tool,
            content: vec![ContentPart::ToolResult {
                tool_call_id: "c1".into(),
                name: "browser.open".into(),
                content: serde_json::json!({
                    "verdict": "done",
                    "_vision_image_data_url": blob,
                }),
                is_error: false,
            }],
        },
    ];
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let session = Session::new_draft("fake", "fake-model", "/tmp");
    let sink = TuiPersistSink {
        store: Arc::clone(&store),
        session: session.clone(),
    };
    sink.on_turn(session.id, &history, 1).expect("persist");
    let (_, loaded) = store.load(session.id).expect("load");
    let rendered = serde_json::to_string(&loaded).expect("render");
    assert!(
        !rendered.contains("_vision_image_data_url"),
        "blob key stripped at rest: {rendered}"
    );
    assert!(
        !rendered.contains("QUJDQUJD"),
        "blob payload stripped at rest: {rendered}"
    );
    assert!(rendered.contains("vision_attached"), "{rendered}");
    assert!(rendered.contains("done"), "other content kept: {rendered}");
}
