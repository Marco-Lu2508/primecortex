use super::*;
use crate::live_session::encode_pcm16;
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Mutex;

/// Replays one list of events per step and records the requests.
#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Vec<ProviderEvent>>>,
    seen: Mutex<Vec<CompletionRequest>>,
    delay: Duration,
}

#[async_trait::async_trait]
impl Provider for Script {
    fn slug(&self) -> &str {
        "script"
    }
    fn default_model(&self) -> &str {
        "script"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        self.seen.lock().unwrap().push(req);
        tokio::time::sleep(self.delay).await;
        let step = self.steps.lock().unwrap().pop_front();
        let step = step.ok_or_else(|| PrimeCortexError::Provider("script is over".into()))?;
        Ok(Box::pin(futures::stream::iter(step.into_iter().map(Ok))))
    }
}

fn text(t: &str) -> ProviderEvent {
    ProviderEvent::TextDelta(t.into())
}

fn click(id: &str) -> ProviderEvent {
    ProviderEvent::ToolCall(ToolCallRequest {
        id: id.into(),
        name: "screen.act".into(),
        arguments: serde_json::json!({ "steps": [] }),
    })
}

fn start(
    steps: Vec<Vec<ProviderEvent>>,
    delay_ms: u64,
    transcribe: Option<Transcribe>,
) -> (Arc<Script>, LiveSession) {
    let script = Arc::new(Script {
        steps: Mutex::new(steps.into()),
        delay: Duration::from_millis(delay_ms),
        ..Script::default()
    });
    let session = start_standard_live(StandardLiveConfig {
        provider: Arc::clone(&script) as Arc<dyn Provider>,
        system_instruction: "sys".into(),
        reasoning_effort: String::new(),
        tools: vec![],
        transcribe,
        silence_ms: 300,
        needs_vision: false,
    });
    (script, session)
}

/// Events until `last` matches.
async fn until(
    session: &mut LiveSession,
    last: impl Fn(&LiveServerEvent) -> bool,
) -> Vec<LiveServerEvent> {
    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = session.events.recv().await.expect("open").expect("ok");
            seen.push(event);
            if last(seen.last().unwrap()) {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only saw {seen:?}"));
    seen
}

fn done(id: &str) -> LiveCommand {
    LiveCommand::ToolResponses(vec![LiveToolResponseItem {
        id: id.into(),
        name: "screen.act".into(),
        response: serde_json::json!({ "status": "done" }),
    }])
}

fn pictures(req: &CompletionRequest) -> Vec<String> {
    req.messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|p| match p {
            ContentPart::Media { data_base64, .. } => Some(data_base64.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn it_works_step_by_step_with_only_the_newest_picture() {
    let (script, mut s) = start(vec![vec![click("c1")], vec![text("Fertig")]], 0, None);
    s.sender
        .send(LiveCommand::Frame("old".into()))
        .await
        .unwrap();
    s.sender
        .send(LiveCommand::Text("save it".into()))
        .await
        .unwrap();
    until(&mut s, |e| matches!(e, LiveServerEvent::ToolCall(_))).await;
    s.sender
        .send(LiveCommand::Frame("new".into()))
        .await
        .unwrap();
    s.sender.send(done("c1")).await.unwrap();
    let seen = until(&mut s, |e| *e == LiveServerEvent::TurnComplete).await;
    assert!(seen.contains(&LiveServerEvent::TextDelta("Fertig".into())));
    let requests = script.seen.lock().unwrap();
    assert_eq!(pictures(&requests[0]), ["old"]);
    assert_eq!(pictures(&requests[1]), ["new"]);
    let roles: Vec<Role> = requests[1].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User, Role::Assistant, Role::Tool, Role::User]);
}

#[tokio::test]
async fn a_new_request_replaces_a_thinking_model() {
    let (script, mut s) = start(vec![vec![text("a")], vec![text("b")]], 150, None);
    s.sender
        .send(LiveCommand::Text("first".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    s.sender
        .send(LiveCommand::Text("second".into()))
        .await
        .unwrap();
    let seen = until(&mut s, |e| *e == LiveServerEvent::TurnComplete).await;
    assert!(seen.contains(&LiveServerEvent::Interrupted));
    let last = script.seen.lock().unwrap().last().unwrap().messages.clone();
    assert_eq!(last.last().unwrap().plain_text(), "second");
}

#[tokio::test]
async fn an_interrupted_call_still_gets_its_result() {
    let (script, mut s) = start(vec![vec![click("c1")], vec![text("ok")]], 0, None);
    s.sender
        .send(LiveCommand::Text("first".into()))
        .await
        .unwrap();
    until(&mut s, |e| matches!(e, LiveServerEvent::ToolCall(_))).await;
    s.sender
        .send(LiveCommand::Text("stop, other one".into()))
        .await
        .unwrap();
    until(&mut s, |e| *e == LiveServerEvent::Interrupted).await;
    s.sender.send(done("c1")).await.unwrap();
    until(&mut s, |e| *e == LiveServerEvent::TurnComplete).await;
    let requests = script.seen.lock().unwrap();
    let roles: Vec<Role> = requests[1].messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User, Role::Assistant, Role::Tool, Role::User]);
}

#[tokio::test]
async fn a_failing_model_is_reported_and_the_session_goes_on() {
    let (script, mut s) = start(vec![], 0, None);
    s.sender.send(LiveCommand::Text("x".into())).await.unwrap();
    let seen = until(&mut s, |e| *e == LiveServerEvent::TurnComplete).await;
    assert!(seen.iter().any(|e| matches!(e, LiveServerEvent::Notice(_))));
    script.steps.lock().unwrap().push_back(vec![text("ok")]);
    s.sender
        .send(LiveCommand::Text("again".into()))
        .await
        .unwrap();
    until(&mut s, |e| *e == LiveServerEvent::TextDelta("ok".into())).await;
}

#[tokio::test]
async fn speech_is_cut_transcribed_and_answered() {
    let transcribe: Transcribe = Arc::new(|wav| {
        Box::pin(async move {
            assert_eq!(&wav[..4], b"RIFF");
            Ok("open the editor".to_owned())
        })
    });
    let (_, mut s) = start(vec![vec![text("ok")]], 0, Some(transcribe));
    let tone: Vec<i16> = (0..1600)
        .map(|i| if i % 20 < 10 { 6000 } else { -6000 })
        .collect();
    let quiet = vec![20i16; 1600];
    for chunk in std::iter::repeat_n(&quiet, 5)
        .chain(std::iter::repeat_n(&tone, 6))
        .chain(std::iter::repeat_n(&quiet, 5))
    {
        s.sender
            .send(LiveCommand::Audio(encode_pcm16(chunk)))
            .await
            .unwrap();
    }
    let seen = until(&mut s, |e| *e == LiveServerEvent::TurnComplete).await;
    assert!(seen.contains(&LiveServerEvent::InputTranscript("open the editor".into())));
}

#[test]
fn short_noises_are_not_speech() {
    let mut ears = Ears::new(300);
    assert!(ears.hear(&[8000; 1600]).is_none());
    for _ in 0..6 {
        assert!(ears.hear(&[0; 1600]).is_none());
    }
    assert!(ears.recording.is_empty());
}

#[tokio::test]
async fn background_news_waits_until_the_model_is_free() {
    let (script, mut s) = start(vec![vec![text("a")], vec![text("b")]], 100, None);
    s.sender
        .send(LiveCommand::Text("first".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    s.sender
        .send(LiveCommand::Note("task finished".into()))
        .await
        .unwrap();
    let first = until(&mut s, |e| *e == LiveServerEvent::TurnComplete).await;
    assert!(!first.contains(&LiveServerEvent::Interrupted));
    until(&mut s, |e| *e == LiveServerEvent::TurnComplete).await;
    let last = script.seen.lock().unwrap().last().unwrap().messages.clone();
    assert_eq!(last.last().unwrap().plain_text(), "task finished");
}
