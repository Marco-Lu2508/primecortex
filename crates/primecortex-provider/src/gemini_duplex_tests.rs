use super::*;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

fn config(base: Option<String>) -> GeminiDuplexConfig {
    GeminiDuplexConfig {
        api_key: "k-1".into(),
        model: "gemini-live-duplex-1".into(),
        voice: "Puck".into(),
        system_instruction: "Be brief.".into(),
        tools: crate::gemini_live::live_bridge_tool_definitions(),
        base_override: base,
    }
}

/// Read one HTTP request, answer it and return head and body.
async fn http(listener: &TcpListener, status: &str, answer: &Value) -> (String, Value) {
    let (mut tcp, _) = listener.accept().await.expect("accept");
    let mut raw = Vec::new();
    loop {
        let mut buf = [0; 4096];
        let n = tcp.read(&mut buf).await.expect("read");
        raw.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&raw).into_owned();
        if let Some((head, body)) = text.split_once("\r\n\r\n")
            && let Ok(v) = serde_json::from_str(body)
        {
            let answer = answer.to_string();
            let resp = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nconnection: close\r\n\
                 content-length: {}\r\n\r\n{answer}",
                answer.len()
            );
            tcp.write_all(resp.as_bytes()).await.expect("write");
            return (head.to_ascii_lowercase(), v);
        }
        assert!(n > 0, "incomplete request: {text}");
    }
}

type Peer = tokio_tungstenite::WebSocketStream<TcpStream>;

/// Accept a connection and return its first message.
async fn attach(listener: &TcpListener) -> (Peer, Value) {
    let (tcp, _) = listener.accept().await.expect("accept");
    let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("ws");
    let first = next(&mut ws).await;
    say(&mut ws, json!({ "event_type": "interaction.connected" })).await;
    (ws, first)
}

async fn next(ws: &mut Peer) -> Value {
    let msg = ws.next().await.expect("open").expect("message");
    serde_json::from_str(msg.to_text().expect("text")).expect("json")
}

/// The next message that is not audio.
async fn next_event(ws: &mut Peer) -> Value {
    loop {
        let v = next(ws).await;
        if v["event_type"] != "input.audio.append" {
            return v;
        }
    }
}

async fn say(ws: &mut Peer, v: Value) {
    ws.send(WsMessage::Text(v.to_string().into()))
        .await
        .expect("send");
}

#[test]
fn the_session_is_described_as_this_api_wants_it() {
    let body = config(None).create_body(true);
    assert_eq!(body["store"], false);
    assert_eq!(body["generation_config"]["thinking_level"], "low");
    assert_eq!(
        body["generation_config"]["speech_config"][0]["voice"],
        "Puck"
    );
    let tool = &body["tools"][0];
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["name"], "live__run_task");
    assert_eq!(tool["parameters"]["type"], "object");
    assert_eq!(tool["parameters"]["properties"]["goal"]["type"], "string");
}

/// A whole call: created, silence without a microphone, transcripts of
/// both sides, a tool call, and a reconnect nobody notices.
#[tokio::test]
async fn a_call_runs_and_continues_after_a_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let server = tokio::spawn(async move {
        // The voice is unknown: tried again without it.
        let refusal = json!({ "error": { "message": "Unknown voice" } });
        let (_, first) = http(&listener, "400 Bad Request", &refusal).await;
        assert!(first["generation_config"]["speech_config"].is_array());
        let (head, body) = http(&listener, "200 OK", &json!({ "id": "i-1" })).await;
        assert!(head.starts_with("post /v1beta/interactions "), "{head}");
        assert!(head.contains("x-goog-api-key: k-1"), "{head}");
        assert!(body["generation_config"]["speech_config"].is_null());

        let (mut ws, hello) = attach(&listener).await;
        assert_eq!(
            hello,
            json!({ "event_type": "interaction.connect", "id": "i-1" })
        );
        let silence = next(&mut ws).await;
        assert_eq!(silence["event_type"], "input.audio.append");
        let samples = decode_pcm16(silence["data"].as_str().expect("data")).expect("pcm");
        assert_eq!(samples, vec![0; 1600]);
        for v in [
            json!({ "event_type": "output.transcript.start", "transcript_id": "u", "source": "user" }),
            json!({ "event_type": "output.transcript.start", "transcript_id": "m", "source": "model" }),
            json!({ "event_type": "output.transcript.delta", "transcript_id": "u", "transcription_type": "interim", "text": "Hal" }),
            json!({ "event_type": "output.transcript.delta", "transcript_id": "u", "transcription_type": "final", "text": "Hallo" }),
            json!({ "event_type": "output.transcript.delta", "transcript_id": "m", "text": "Hi" }),
            json!({ "event_type": "output.transcript.stop", "transcript_id": "m" }),
            json!({ "event_type": "step.start" }),
            json!({ "event_type": "function_call", "call_id": "c1", "name": "live__run_task", "arguments": { "goal": "x" } }),
        ] {
            say(&mut ws, v).await;
        }
        let result = next_event(&mut ws).await;
        assert_eq!(result["event_type"], "function_result");
        assert_eq!(result["call_id"], "c1");
        assert_eq!(result["name"], "live__run_task");
        assert_eq!(result["is_error"], false);
        assert!(
            result["result"]["message"]
                .as_str()
                .expect("text")
                .contains("7 files")
        );

        say(
            &mut ws,
            json!({ "event_type": "interaction.requires_reconnection" }),
        )
        .await;
        while let Some(Ok(_)) = ws.next().await {}
        let (mut ws, again) = attach(&listener).await;
        assert_eq!(again["id"], "i-1");
        say(&mut ws, json!({ "event_type": "output.transcript.delta", "transcript_id": "z", "text": "Back" })).await;
        // Hanging up ends the billing at once.
        assert_eq!(
            next_event(&mut ws).await["event_type"],
            "interaction.complete"
        );
    });
    let run = async {
        let LiveSession { sender, mut events } = connect_gemini_duplex(config(Some(base)))
            .await
            .expect("connect");
        let mut seen = Vec::new();
        while let Some(ev) = events.recv().await {
            let ev = ev.expect("event");
            if let LiveServerEvent::ToolCall(calls) = &ev {
                assert_eq!(calls[0].name, "live.run_task");
                let started = LiveToolResponseItem {
                    id: calls[0].id.clone(),
                    name: calls[0].name.clone(),
                    response: json!({ "task_id": "t-9", "status": "running" }),
                };
                sender
                    .send(LiveCommand::ToolResponses(vec![started]))
                    .await
                    .expect("send");
                sender
                    .send(LiveCommand::Note("task t-9: 7 files".into()))
                    .await
                    .expect("send");
                continue;
            }
            let last = ev == LiveServerEvent::OutputTranscript("Back".into());
            seen.push(ev);
            if last {
                break;
            }
        }
        assert_eq!(
            seen,
            [
                LiveServerEvent::SetupComplete,
                LiveServerEvent::InputTranscript("Hallo".into()),
                LiveServerEvent::OutputTranscript("Hi".into()),
                LiveServerEvent::TurnComplete,
                LiveServerEvent::OutputTranscript("Back".into()),
            ]
        );
        drop((sender, events));
        server.await.expect("server");
    };
    tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("in time");
}

#[tokio::test]
async fn a_refused_session_says_why() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let server = tokio::spawn(async move {
        // Google wraps some errors in a list.
        let answer = json!([{ "error": { "message": "Permission denied" } }]);
        http(&listener, "403 Forbidden", &answer).await;
    });
    let error = connect_gemini_duplex(config(Some(base)))
        .await
        .err()
        .expect("refused");
    assert!(
        error.to_string().contains("HTTP 403: Permission denied"),
        "{error}"
    );
    server.await.expect("server");
}

#[tokio::test]
async fn silence_fills_gaps_and_is_dropped_when_playback_is_behind() {
    let mut state = Duplex::new(&config(None));
    let start = state.fed;
    // 300 ms from the microphone: nothing to fill until they are over.
    let pcm = encode_pcm16(&[900; 4800]);
    let (sent, _) = state.command(LiveCommand::Audio(pcm), start);
    assert_eq!(sent.len(), 1);
    assert!(state.tick(start + Duration::from_millis(200)).is_empty());
    assert_eq!(state.tick(start + Duration::from_millis(460)).len(), 2);
    // Speech is always played, silence only while the player keeps up.
    let speech = encode_pcm16(&[4000; 24_000]);
    let quiet = encode_pcm16(&[3; 2400]);
    let late = start + Duration::from_secs(1);
    assert!(state.plays(&quiet, late));
    assert!(state.plays(&speech, late));
    assert!(!state.plays(&quiet, late));
    assert!(state.plays(&speech, late));
    assert!(state.plays(&quiet, late + Duration::from_secs(3)));
}

#[tokio::test]
async fn a_long_task_is_answered_before_the_model_invents_a_result() {
    let mut state = Duplex::new(&config(None));
    let now = Instant::now();
    let item = LiveToolResponseItem {
        id: "c1".into(),
        name: "live.run_task".into(),
        response: json!({ "task_id": "t-1" }),
    };
    assert!(
        state
            .command(LiveCommand::ToolResponses(vec![item]), now)
            .0
            .is_empty()
    );
    let answers = |events: Vec<Value>| {
        let results = events
            .into_iter()
            .filter(|e| e["event_type"] == "function_result");
        results.collect::<Vec<_>>()
    };
    assert!(answers(state.tick(now + Duration::from_secs(5))).is_empty());
    let sent = answers(state.tick(now + HOLD));
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]["result"]["message"]
            .as_str()
            .expect("text")
            .contains("Still running")
    );
    // The result comes later: the model asks for it.
    let (sent, _) = state.command(LiveCommand::Note("task t-1 done".into()), now + HOLD);
    assert!(sent.is_empty());
}
