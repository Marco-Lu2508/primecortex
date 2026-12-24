use super::*;
use primecortex_core::SessionStore;
use std::io::{Read as _, Write as _};

/// A chat model that answers every request with one learned fact.
fn model() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}/v1", listener.local_addr().expect("addr"));
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    std::thread::spawn(move || {
        for tcp in listener.incoming() {
            let Ok(mut tcp) = tcp else { continue };
            let mut raw = Vec::new();
            let mut buf = [0; 8192];
            let body = loop {
                let n = tcp.read(&mut buf).unwrap_or(0);
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).into_owned();
                let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_owned());
                match body {
                    Some(b) if serde_json::from_str::<serde_json::Value>(&b).is_ok() => break b,
                    _ if n == 0 => break String::new(),
                    _ => {}
                }
            };
            let learns = body.contains("long-term memory of a personal assistant");
            log.lock().expect("log").push(body);
            let text = if learns {
                r#"{"facts":[{"kind":"fact","text":"Vergleicht Angebote fuer KI-Server","entities":[],"importance":7,"supersedes":null}]}"#
            } else {
                "Erledigt."
            };
            let chunk = serde_json::json!({ "choices": [
                { "index": 0, "delta": { "content": text }, "finish_reason": "stop" }
            ]});
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let _ = write!(
                tcp,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\
                 content-length: {}\r\n\r\n{sse}",
                sse.len()
            );
        }
    });
    (base, asked)
}

struct App {
    state: Arc<WebState>,
    dir: std::path::PathBuf,
}

/// The app as `primecortex web` builds it, with a model chosen in the UI
/// and only a stand-in at start.
fn app(base: &str) -> App {
    let dir = std::env::temp_dir().join(format!("pc-learn-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let config = serde_json::json!({
        "active_provider": "t", "active_model": "m",
        "custom_providers": { "t": {
            "id": "t", "name": "T", "base_url": base, "api_key": "k",
            "wire": "chat_completions", "default_model": "m", "enabled": true
        }}
    });
    std::fs::write(dir.join("providers.json"), config.to_string()).expect("providers");
    let store = Arc::new(SessionStore::in_memory().expect("store"));
    let memory = Arc::new(std::sync::Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let start: Arc<dyn Provider> =
        Arc::new(primecortex_provider::fake::FakeProvider::text_only("start"));
    let cfg = primecortex_core::AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        reflector_provider: Some(Arc::clone(&start)),
        learn_from_tasks: true,
        ..Default::default()
    };
    let tools = Arc::new(ToolRegistry::new());
    let runner = AgentTurnRunner::new(Arc::clone(&start), Arc::clone(&tools), cfg.clone())
        .with_store(Arc::clone(&store))
        .with_data_dir(dir.clone());
    let state = WebState::new(store, Arc::new(runner), "fake", "m", None, ".")
        .with_delegation_runtime(start, tools, cfg)
        .with_data_dir(dir.clone())
        .with_memory(memory);
    App {
        state: Arc::new(state),
        dir,
    }
}

impl App {
    async fn turn(&self, chat: SessionId, text: &str) {
        let (tx, mut rx) = mpsc::channel(256);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let mut history = self
            .state
            .store
            .load(chat)
            .map(|(_, m)| m)
            .unwrap_or_default();
        let approvals = Arc::clone(&self.state.approvals);
        let runner = Arc::clone(&self.state.runner);
        runner
            .run_turn(chat, &mut history, text.into(), tx, approvals, ".", true)
            .await
            .expect("turn");
    }

    fn known(&self) -> Vec<String> {
        let memory = self.state.memory.as_ref().expect("memory");
        let all = memory.lock().expect("lock").recall("", 50).expect("recall");
        all.into_iter().map(|e| e.text).collect()
    }
}

#[tokio::test]
async fn the_first_message_teaches_with_the_model_of_the_chat() {
    let (base, asked) = model();
    let app = app(&base);
    let chat = SessionId::new_v4();
    app.turn(
        chat,
        "Vergleiche die drei Angebote in meinem Download-Ordner",
    )
    .await;
    assert_eq!(app.known(), ["Vergleicht Angebote fuer KI-Server"]);
    assert!(asked.lock().expect("log")[0].contains("You learn by yourself"));
    // Nothing is left to read later.
    assert!(!unread_chats(&app.state).contains(&chat));
    let _ = std::fs::remove_dir_all(&app.dir);
}

#[tokio::test]
async fn switched_off_nothing_is_learned() {
    let (base, asked) = model();
    let app = app(&base);
    let settings = settings_api::AppSettings {
        learn_from_chats: false,
        ..Default::default()
    };
    let raw = serde_json::to_vec(&settings).expect("json");
    std::fs::write(app.dir.join(settings_api::APP_SETTINGS_FILE), raw).expect("settings");
    app.turn(SessionId::new_v4(), "Vergleiche die drei Angebote")
        .await;
    assert!(app.known().is_empty());
    let asked = asked.lock().expect("log");
    assert!(
        !asked
            .iter()
            .any(|b| b.contains("long-term memory of a personal"))
    );
    assert!(asked[0].contains("switched learning from chats off"));
    drop(asked);
    let _ = std::fs::remove_dir_all(&app.dir);
}

#[tokio::test]
async fn old_chats_are_read_once() {
    let (base, asked) = model();
    let app = app(&base);
    for text in ["Vergleiche die Angebote von gestern", "ok"] {
        let session = Session::new_draft("t", "m", ".");
        let messages = [Message::user(text)];
        app.state.store.save(&session, &messages).expect("save");
    }
    assert_eq!(unread_chats(&app.state).len(), 2);
    let started = learn_from_old_chats(State(Arc::clone(&app.state))).await;
    assert!(started.is_ok());
    for _ in 0..200 {
        if !progress(&app.state).running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let run = progress(&app.state).clone();
    assert!(!run.running && run.error.is_empty(), "{run:?}");
    assert_eq!((run.done, run.total, run.learned), (2, 2, 1));
    // The "ok" cost nothing.
    assert_eq!(asked.lock().expect("log").len(), 1);
    assert!(unread_chats(&app.state).is_empty());
    let status = learning_status(State(Arc::clone(&app.state))).await.0;
    assert_eq!(
        (&status["unread"], &status["enabled"]),
        (&0.into(), &true.into())
    );
    let _ = std::fs::remove_dir_all(&app.dir);
}
