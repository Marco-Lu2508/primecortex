use super::*;

fn cfg(base: &str) -> OpenAiRealtimeConfig {
    OpenAiRealtimeConfig {
        base_url: base.to_owned(),
        api_key: "test".into(),
        model: DEFAULT_OPENAI_REALTIME_MODEL.into(),
        voice: "Puck".into(),
        system_instruction: "Be brief.".into(),
        silence_ms: 450,
        tools: crate::gemini_live::live_bridge_tool_definitions(),
        airgap: AirGapPolicy::default(),
    }
}

fn state() -> Realtime {
    let mut s = Realtime::new(&cfg("ws://x"));
    s.server(&json!({ "type": "session.updated" }));
    s
}

fn types(out: &[Value]) -> Vec<&str> {
    out.iter().map(|v| v["type"].as_str().unwrap()).collect()
}

fn call_done(id: &str) -> Value {
    json!({ "type": "response.done", "response": { "status": "completed", "output": [{
        "type": "function_call", "call_id": id, "name": "live__run_task",
        "arguments": "{\"goal\":\"x\"}"
    }]}})
}

fn answer(id: &str) -> LiveCommand {
    LiveCommand::ToolResponses(vec![LiveToolResponseItem {
        id: id.into(),
        name: "live.run_task".into(),
        response: json!({ "status": "done" }),
    }])
}

#[test]
fn urls_respect_the_airgap_and_models_are_recognized() {
    let ok = build_realtime_ws_url(DEFAULT_OPENAI_REALTIME_BASE, "m", AirGapPolicy::default());
    assert_eq!(ok.unwrap(), "wss://api.openai.com/v1/realtime?model=m");
    let blocked = build_realtime_ws_url(DEFAULT_OPENAI_REALTIME_BASE, "m", AirGapPolicy::enabled());
    assert!(blocked.is_err());
    assert!(is_openai_realtime_model("gpt-realtime-2.1-mini"));
    assert!(!is_openai_realtime_model("gpt-realtime-whisper"));
    assert!(!is_openai_realtime_model("gpt-4o"));
}

#[test]
fn settings_use_the_current_protocol() {
    let [main, transcription] = setup_events(&cfg("ws://x"));
    let session = &main["session"];
    assert_eq!(session["type"], "realtime");
    assert_eq!(session["audio"]["input"]["format"]["rate"], 24_000);
    assert_eq!(
        session["audio"]["output"]["voice"], "marin",
        "Gemini voice replaced"
    );
    for t in session["tools"].as_array().unwrap() {
        assert!(!t["name"].as_str().unwrap().contains('.'));
    }
    assert_eq!(transcription["event_id"], TRANSCRIPTION_EVENT);
}

#[test]
fn audio_is_resampled_without_steps_between_chunks() {
    let mut up = Upsampler::default();
    let ramp: Vec<i16> = (0..320).map(|i| i * 60).collect();
    let mut out = up.run(&ramp[..160]);
    out.extend(up.run(&ramp[160..]));
    assert_eq!(out.len(), 480);
    assert!(out.windows(2).all(|w| (0..=41).contains(&(w[1] - w[0]))));
}

#[test]
fn only_the_newest_picture_is_shown_and_only_when_needed() {
    let mut s = state();
    assert!(s.command(LiveCommand::Frame("AAA".into())).0.is_empty());
    s.command(LiveCommand::Frame("BBB".into()));
    let (out, _) = s.command(LiveCommand::Text("hi".into()));
    assert_eq!(
        types(&out),
        [
            "conversation.item.create",
            "conversation.item.create",
            "response.create"
        ]
    );
    let image = out[0]["item"]["content"][0]["image_url"].as_str().unwrap();
    assert_eq!(image, "data:image/jpeg;base64,BBB");
    s.server(&json!({ "type": "response.done", "response": { "status": "completed" } }));
    s.command(LiveCommand::Frame("CCC".into()));
    let (out, _) = s.server(&json!({ "type": "input_audio_buffer.speech_started" }));
    assert_eq!(
        types(&out),
        ["conversation.item.delete", "conversation.item.create"]
    );
    assert_eq!(out[0]["item_id"], "pcframe1");
}

#[test]
fn a_response_waits_for_all_tool_results() {
    let mut s = state();
    s.server(&json!({ "type": "response.created" }));
    let mut done = call_done("a");
    let mut second = done["response"]["output"][0].clone();
    second["call_id"] = json!("b");
    done["response"]["output"]
        .as_array_mut()
        .unwrap()
        .push(second);
    let (_, events) = s.server(&done);
    match &events[0] {
        Ok(LiveServerEvent::ToolCall(calls)) => {
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].name, "live.run_task");
            assert_eq!(calls[0].arguments["goal"], "x");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        types(&s.command(answer("a")).0),
        ["conversation.item.create"]
    );
    let (out, _) = s.command(answer("b"));
    assert_eq!(types(&out), ["conversation.item.create", "response.create"]);
    assert!(s.command(answer("unknown")).0.is_empty());
}

#[test]
fn a_rejected_request_is_repeated_after_the_running_response() {
    let mut s = state();
    s.command(LiveCommand::Text("hi".into()));
    let error = json!({ "type": "error", "error": {
        "code": "conversation_already_has_active_response", "message": "busy" } });
    let (out, events) = s.server(&error);
    assert!(out.is_empty() && events.is_empty());
    let (out, _) = s.server(&json!({ "type": "response.done", "response": {} }));
    assert_eq!(types(&out), ["response.create"]);
}

#[test]
fn speaking_over_a_reply_cuts_it_where_it_was_heard() {
    let mut s = state();
    s.server(&json!({ "type": "response.created" }));
    // Ten seconds of audio arrive at once, almost nothing was heard.
    let audio = "A".repeat(640_000);
    s.server(&json!({ "type": "response.output_audio.delta", "item_id": "i1", "delta": audio }));
    let (out, events) = s.server(&json!({ "type": "input_audio_buffer.speech_started" }));
    assert_eq!(out[0]["type"], "conversation.item.truncate");
    assert!(out[0]["audio_end_ms"].as_u64().unwrap() < 1_000);
    assert!(matches!(events[0], Ok(LiveServerEvent::Interrupted)));
}

#[test]
fn errors_end_the_session_only_during_setup() {
    let error = json!({ "type": "error", "error": { "message": "bad model" } });
    let mut fresh = Realtime::new(&cfg("ws://x"));
    assert!(fresh.server(&error).1[0].is_err());
    assert!(
        matches!(&state().server(&error).1[0], Ok(LiveServerEvent::Notice(m)) if m == "bad model")
    );
    let optional = json!({ "type": "error", "error": {
        "event_id": TRANSCRIPTION_EVENT, "message": "no access" } });
    assert!(matches!(
        &fresh.server(&optional).1[0],
        Ok(LiveServerEvent::Notice(_))
    ));
}

/// Two connections: the second gets the conversation so far.
#[tokio::test]
async fn an_ended_session_continues_with_a_recap() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut last = Vec::new();
        for round in 0..2 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            last.clear();
            ws.send(WsMessage::Text(r#"{"type":"session.updated"}"#.into()))
                .await
                .unwrap();
            // Two settings events, then the text or the recap.
            while let Some(Ok(WsMessage::Text(t))) = ws.next().await {
                let v: Value = serde_json::from_str(&t).unwrap();
                last.push(
                    v["item"]["content"][0]["text"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                );
                if v["type"] == "conversation.item.create" {
                    break;
                }
            }
            if round == 0 {
                ws.close(None).await.unwrap();
            }
        }
        last
    });
    let mut session = connect_openai_realtime(cfg(&format!("ws://{addr}")))
        .await
        .unwrap();
    let first = session.events.recv().await.unwrap().unwrap();
    assert_eq!(first, LiveServerEvent::SetupComplete);
    session
        .sender
        .send(LiveCommand::Text("open the editor".into()))
        .await
        .unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert!(
        seen.last().unwrap().contains("User: open the editor"),
        "{seen:?}"
    );
}
