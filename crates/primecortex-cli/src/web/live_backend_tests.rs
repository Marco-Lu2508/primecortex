use super::*;
use crate::web::{WebState, router};
use futures::{SinkExt as _, StreamExt as _};
use primecortex_core::SessionStore;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as Ws;

#[test]
fn automatic_prefers_the_chosen_model_then_live_then_chat() {
    let all = |_: Kind| true;
    let order = |backend, model, connected: fn(Kind) -> bool| -> Vec<Kind> {
        plan(backend, model, connected)
            .into_iter()
            .map(|(k, _)| k)
            .collect()
    };
    assert_eq!(
        plan(None, Some("gpt-realtime-2.1"), all)[0],
        (Kind::OpenAi, Some("gpt-realtime-2.1".into()))
    );
    assert_eq!(
        order(None, Some("claude-x"), |_| true),
        [Kind::Standard, Kind::Vertex, Kind::GeminiApi, Kind::OpenAi]
    );
    assert_eq!(
        order(None, None, |k| k != Kind::Vertex),
        [Kind::GeminiApi, Kind::OpenAi, Kind::Standard]
    );
    // A picked backend is never replaced, and a model left over from
    // another one is ignored.
    assert_eq!(
        plan(Some(Kind::OpenAi), Some("gemini-live-1"), all),
        [(Kind::OpenAi, None)]
    );
    assert!(Kind::parse(Some("nonsense")).is_err());
}

struct Server {
    addr: std::net::SocketAddr,
    dir: std::path::PathBuf,
}

/// The app with `providers` saved.
async fn app(providers: Value) -> Server {
    let dir = std::env::temp_dir().join(format!("pc-call-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("providers.json"), providers.to_string()).expect("providers");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let runner = Arc::new(crate::web::live::tests::DummyRunner);
    let mut state = WebState::new(store, runner, "fake", "fake", None, ".");
    state.data_dir = Some(dir.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(Arc::new(state))).await;
    });
    Server { addr, dir }
}

/// Start a call, type `text`, and collect messages until `last`.
async fn talk(server: &Server, start: Value, text: &str, last: &str) -> Vec<Value> {
    let url = format!("ws://{}/api/live/ws", server.addr);
    let (mut ws, _) = tokio_tungstenite::connect_async(url).await.expect("ws");
    ws.send(Ws::Text(start.to_string().into()))
        .await
        .expect("start");
    let mut seen = Vec::new();
    let run = async {
        while let Some(Ok(msg)) = ws.next().await {
            let Ok(raw) = msg.into_text() else { continue };
            let Ok(v) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let kind = v["type"].as_str().unwrap_or_default().to_owned();
            seen.push(v);
            if kind == "ready" {
                let say = json!({ "type": "text", "text": text });
                ws.send(Ws::Text(say.to_string().into()))
                    .await
                    .expect("say");
            }
            if kind == last {
                return;
            }
        }
    };
    let done = tokio::time::timeout(Duration::from_secs(20), run).await;
    assert!(done.is_ok(), "no {last}: {seen:?}");
    let _ = std::fs::remove_dir_all(&server.dir);
    seen
}

fn find<'a>(seen: &'a [Value], kind: &str) -> &'a Value {
    seen.iter()
        .find(|v| v["type"] == kind)
        .unwrap_or_else(|| panic!("no {kind}: {seen:?}"))
}

#[tokio::test]
async fn openai_realtime_runs_a_call_and_delegates_tasks() {
    let openai = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = openai.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = openai.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("ws");
        let mut got = Vec::new();
        while let Some(Ok(Ws::Text(t))) = ws.next().await {
            let v: Value = serde_json::from_str(&t).expect("json");
            let answer = match v["type"].as_str().unwrap_or_default() {
                "session.update" => Some(json!({ "type": "session.updated" })),
                "response.create" if got.iter().all(|g: &Value| g["item"]["call_id"].is_null()) => {
                    Some(json!({ "type": "response.done", "response": {
                        "status": "completed",
                        "output": [{ "type": "function_call", "call_id": "c1",
                            "name": "live__run_task", "arguments": "{\"goal\":\"list files\"}" }],
                    }}))
                }
                _ => None,
            };
            got.push(v);
            if let Some(a) = answer {
                let _ = ws.send(Ws::Text(a.to_string().into())).await;
            }
            if got
                .iter()
                .any(|g| g["item"]["type"] == "function_call_output")
            {
                break;
            }
        }
        got
    });
    let app = app(json!({ "providers": { "openai": {
        "api_key": "test", "base_url": format!("http://{addr}/v1")
    }}}))
    .await;
    let start = json!({ "type": "start", "backend": "openai", "voice": "cedar" });
    let seen = talk(&app, start, "list my files", "task_status").await;
    let ready = find(&seen, "ready");
    assert_eq!(ready["backend"], "openai");
    assert_eq!(ready["voice"], "cedar");
    assert_eq!(ready["speak"], false);
    let got = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server")
        .expect("join");
    let names: Vec<&str> = got[0]["session"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"live__run_task"), "{names:?}");
}

/// Chat model that calls `live.run_task` once, then answers.
async fn chat_server() -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<Value>>>) {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let handler = move |axum::Json(body): axum::Json<Value>| {
        let log = Arc::clone(&log);
        async move {
            let first = {
                let mut log = log.lock().expect("log");
                log.push(body);
                log.len() == 1
            };
            let delta = if first {
                json!({ "tool_calls": [{ "index": 0, "id": "c1", "function": {
                    "name": "live__task_status", "arguments": "{\"task_id\":\"x\"}" } }] })
            } else {
                json!({ "content": "Alles erledigt." })
            };
            let finish = if first { "tool_calls" } else { "stop" };
            let chunk = json!({ "choices": [{ "delta": delta, "finish_reason": finish }] });
            (
                [("content-type", "text/event-stream")],
                format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            )
        }
    };
    let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(handler));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, seen)
}

#[tokio::test]
async fn a_failing_live_model_falls_back_to_the_chat_model() {
    // OpenAI refuses the model right after connecting.
    let openai = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let openai_addr = openai.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((tcp, _)) = openai.accept().await {
            let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                continue;
            };
            let e = json!({ "type": "error", "error": { "message": "no access to this model" } });
            let _ = ws.send(Ws::Text(e.to_string().into())).await;
            while let Some(Ok(_)) = ws.next().await {}
        }
    });
    let (chat, requests) = chat_server().await;
    let app = app(json!({
        "active_provider": "mine", "active_model": "some-model",
        "providers": { "openai": {
            "api_key": "test", "base_url": format!("http://{openai_addr}/v1") } },
        "custom_providers": { "mine": {
            "id": "mine", "name": "Mine", "base_url": format!("http://{chat}/v1"),
            "api_key": "k", "wire": "chat_completions", "default_model": "some-model",
            "enabled": true } },
    }))
    .await;
    let start = json!({ "type": "start", "model": "gpt-realtime-2.1" });
    let seen = talk(&app, start, "is it done?", "turn_complete").await;
    let ready = find(&seen, "ready");
    assert_eq!(ready["backend"], "standard", "{seen:?}");
    assert_eq!(ready["model"], "some-model");
    assert_eq!(ready["speak"], true);
    let notice = find(&seen, "notice")["message"]
        .as_str()
        .unwrap_or_default();
    assert!(notice.contains("no access to this model"), "{notice}");
    assert_eq!(find(&seen, "text")["text"], "Alles erledigt.");
    // Names are valid for strict providers, and the result came back.
    let requests = requests.lock().expect("log");
    let tools = requests[0]["tools"].as_array().expect("tools");
    for t in tools {
        let name = t["function"]["name"].as_str().expect("name");
        assert!(!name.contains('.'), "{name}");
    }
    let last = requests[1]["messages"].to_string();
    assert!(last.contains("unknown task_id"), "{last}");
}

/// Two crypto libraries are linked. Without a choice between them every
/// encrypted live connection panicked, and the call just ended.
#[tokio::test]
async fn an_encrypted_connection_fails_with_a_reason() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move { while listener.accept().await.is_ok() {} });
    let app = app(json!({ "providers": { "openai": {
        "api_key": "test", "base_url": format!("https://{addr}/v1")
    }}}))
    .await;
    let start = json!({ "type": "start", "backend": "openai" });
    let seen = talk(&app, start, "", "error").await;
    let why = find(&seen, "error")["message"].as_str().unwrap_or_default();
    assert!(why.contains("OpenAI Realtime"), "{why}");
}

#[test]
fn the_new_google_models_are_offered_without_a_refresh() {
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let runner = Arc::new(crate::web::live::tests::DummyRunner);
    let state = WebState::new(store, runner, "fake", "fake", None, ".");
    let models = live_models(&state, Kind::GeminiApi);
    assert_eq!(models[0], "gemini-live-1", "{models:?}");
    assert!(
        models.contains(&"gemini-live-duplex-1".to_owned()),
        "{models:?}"
    );
    let duplex = Some("gemini-live-duplex-1");
    assert_eq!(
        plan(None, duplex, |_| true)[0],
        (Kind::GeminiApi, duplex.map(ToOwned::to_owned))
    );
}
