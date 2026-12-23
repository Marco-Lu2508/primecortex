use super::*;
use crate::web::app_gate::{Answer, Question};
use std::collections::VecDeque;

const SCREEN: ScreenRect = ScreenRect {
    left: -1920,
    top: 0,
    width: 1920,
    height: 1080,
};

pub(in crate::web) struct FakeDesktop {
    performed: Mutex<Vec<(Action, ScreenRect)>>,
    /// Results of the next actions; empty = success.
    results: Mutex<VecDeque<ControlError>>,
    /// Checks that still report an active user.
    busy_checks: AtomicU64,
    delay: Duration,
    stopped: std::sync::atomic::AtomicBool,
    /// The user presses Esc a second time when a step fails.
    esc_follows: bool,
    /// Program the gate sees: kind + id for every lookup.
    app_kind: Mutex<Option<(String, String)>>,
    /// Control text the gate sees.
    control_text: Mutex<Option<String>>,
}

impl Default for FakeDesktop {
    fn default() -> Self {
        // A benign program by default, so existing tests pass the gate.
        Self {
            performed: Mutex::new(Vec::new()),
            results: Mutex::new(VecDeque::new()),
            busy_checks: AtomicU64::new(0),
            delay: Duration::ZERO,
            stopped: std::sync::atomic::AtomicBool::new(false),
            esc_follows: false,
            app_kind: Mutex::new(Some(("target.exe".to_owned(), "target.exe".to_owned()))),
            control_text: Mutex::new(None),
        }
    }
}

impl Desktop for FakeDesktop {
    fn capture(&self) -> Result<Frame, ControlError> {
        Ok(Frame {
            jpeg: vec![1, 2, 3],
            width: 1280,
            height: 720,
            screen: SCREEN,
        })
    }
    fn check(&self) -> Result<(), ControlError> {
        let left = self.busy_checks.load(Ordering::SeqCst);
        if left > 0 {
            self.busy_checks.store(left - 1, Ordering::SeqCst);
            return Err(ControlError::UserActive);
        }
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ControlError::Stopped);
        }
        Ok(())
    }
    fn perform(&self, action: &Action, screen: ScreenRect, _: u32) -> Result<(), ControlError> {
        std::thread::sleep(self.delay);
        if let Some(e) = self.results.lock().expect("results").pop_front() {
            if self.esc_follows {
                self.stop();
            }
            return Err(e);
        }
        self.performed
            .lock()
            .expect("performed")
            .push((action.clone(), screen));
        Ok(())
    }
    fn app_at(&self, _pixel: (i32, i32)) -> Option<AppId> {
        self.app_id()
    }
    fn focused_app(&self) -> Option<AppId> {
        self.app_id()
    }
    fn control_text_at(&self, _pixel: (i32, i32)) -> Option<String> {
        self.control_text.lock().expect("text").clone()
    }
    fn focused_control_text(&self) -> Option<String> {
        self.control_text.lock().expect("text").clone()
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
    fn resume(&self) {
        self.stopped.store(false, Ordering::SeqCst);
    }
}

impl FakeDesktop {
    fn app_id(&self) -> Option<AppId> {
        let (id, display) = self.app_kind.lock().expect("app").clone()?;
        Some(AppId {
            id,
            exe_path: Some(format!(r"C:\Apps\{display}")),
            display,
            elevated: false,
            focused: true,
        })
    }

    /// Everything the gate must see, in one call.
    pub(in crate::web) fn gated(app_id: &str, explain: Option<&str>) -> Self {
        Self {
            app_kind: Mutex::new(Some((app_id.to_owned(), app_id.to_owned()))),
            control_text: Mutex::new(explain.map(ToOwned::to_owned)),
            ..Self::default()
        }
    }

    /// No identifiable program (the gate must refuse).
    pub(in crate::web) fn unknown() -> Self {
        Self {
            app_kind: Mutex::new(None),
            ..Self::default()
        }
    }
}

async fn engine(desktop: FakeDesktop) -> (Arc<FakeDesktop>, Arc<Skydive>, mpsc::Receiver<Output>) {
    engine_gated(desktop, true, gate_answering(YES).0).await
}

type Asked = Arc<Mutex<Vec<Question>>>;

/// A gate whose questions all get `answer`, and what it asked.
fn gate_answering(answer: Answer) -> (Arc<Gate>, Asked) {
    let asked = Asked::default();
    let log = Arc::clone(&asked);
    let gate = Gate::with_ask(
        None,
        Arc::new(move |q| {
            log.lock().expect("asked").push(q);
            Box::pin(async move { answer })
        }),
    );
    (Arc::new(gate), asked)
}

async fn engine_gated(
    desktop: FakeDesktop,
    full_access: bool,
    gate: Arc<Gate>,
) -> (Arc<FakeDesktop>, Arc<Skydive>, mpsc::Receiver<Output>) {
    let desktop = Arc::new(desktop);
    let (tx, mut rx) = mpsc::channel(64);
    let engine = Skydive::with_desktop(
        Arc::clone(&desktop) as Arc<dyn Desktop>,
        0,
        gate,
        full_access,
        tx,
    );
    // The first frame defines what the model's points refer to.
    assert!(matches!(rx.recv().await, Some(Output::Frame(_))));
    (desktop, engine, rx)
}

const YES: Answer = Answer {
    approved: true,
    always: false,
};
const NO: Answer = Answer {
    approved: false,
    always: false,
};

/// One click in `app` on a control named `control`: how often it was
/// performed, the reply, and what was asked.
async fn click_in(
    app: &str,
    control: Option<&str>,
    say: &str,
    full_access: bool,
    answer: Answer,
) -> (usize, serde_json::Value, Vec<Question>) {
    let (gate, asked) = gate_answering(answer);
    let (desktop, engine, mut rx) =
        engine_gated(FakeDesktop::gated(app, control), full_access, gate).await;
    let steps = serde_json::json!([{ "action": "click", "x": 500, "y": 500, "say": say }]);
    engine.submit(call("a", steps)).await;
    let (_, response) = until_response(&mut rx, "a").await;
    let clicks = desktop.performed.lock().expect("performed").len();
    let asked = asked.lock().expect("asked").clone();
    (clicks, response, asked)
}

fn call(id: &str, steps: serde_json::Value) -> ToolCallRequest {
    ToolCallRequest {
        id: id.to_owned(),
        name: ACT_TOOL.to_owned(),
        arguments: serde_json::json!({ "steps": steps }),
    }
}

/// Outputs up to and including the response to `id`.
async fn until_response(
    rx: &mut mpsc::Receiver<Output>,
    id: &str,
) -> (Vec<Output>, serde_json::Value) {
    let mut seen = Vec::new();
    let collect = async {
        while let Some(out) = rx.recv().await {
            if let Output::Response(r) = &out
                && r.id == id
            {
                return r.response.clone();
            }
            seen.push(out);
        }
        panic!("engine ended");
    };
    let response = tokio::time::timeout(Duration::from_secs(5), collect)
        .await
        .expect("response");
    (seen, response)
}

#[tokio::test]
async fn steps_run_in_order_and_a_fresh_frame_precedes_the_answer() {
    let (desktop, engine, mut rx) = engine(FakeDesktop::default()).await;
    engine
        .submit(call(
            "a",
            serde_json::json!([
                { "action": "click", "x": 500, "y": 500, "text": null },
                { "action": "type", "text": "hallo" }
            ]),
        ))
        .await;
    let (seen, response) = until_response(&mut rx, "a").await;
    assert_eq!(response["status"], "done");
    assert_eq!(response["steps_done"], 2);
    assert!(seen.iter().any(|o| matches!(o, Output::Frame(_))));
    let performed = desktop.performed.lock().expect("performed");
    assert!(matches!(performed[0].0, Action::Click { .. }));
    assert!(matches!(performed[1].0, Action::Type { .. }));
    assert_eq!(performed[0].1, SCREEN);
}

#[tokio::test]
async fn one_bad_step_means_nothing_is_executed() {
    let (desktop, engine, mut rx) = engine(FakeDesktop::default()).await;
    engine
        .submit(call(
            "a",
            serde_json::json!([
                { "action": "click", "x": 5, "y": 5 },
                { "action": "click", "x": 5000, "y": 5 }
            ]),
        ))
        .await;
    let (_, response) = until_response(&mut rx, "a").await;
    assert!(
        response["error"]
            .as_str()
            .expect("error")
            .contains("step 2")
    );
    assert!(desktop.performed.lock().expect("performed").is_empty());
}

#[tokio::test]
async fn speaking_over_it_drops_running_and_queued_steps() {
    let (desktop, engine, mut rx) = engine(FakeDesktop {
        delay: Duration::from_millis(80),
        ..FakeDesktop::default()
    })
    .await;
    let step = serde_json::json!({ "action": "keys", "keys": "a" });
    engine
        .submit(call("a", serde_json::json!([step, step, step, step])))
        .await;
    engine.submit(call("b", serde_json::json!([step]))).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    engine.interrupt();
    let (_, a) = until_response(&mut rx, "a").await;
    let (_, b) = until_response(&mut rx, "b").await;
    assert_eq!(
        (&a["status"], &b["status"]),
        (&"cancelled".into(), &"cancelled".into())
    );
    assert_eq!(desktop.performed.lock().expect("performed").len(), 1);
    // New requests work again.
    engine.submit(call("c", serde_json::json!([step]))).await;
    assert_eq!(until_response(&mut rx, "c").await.1["status"], "done");
}

#[tokio::test]
async fn a_takeover_waits_for_the_user_and_skips_the_rest() {
    let (desktop, engine, mut rx) = engine(FakeDesktop {
        results: Mutex::new([ControlError::UserActive].into()),
        busy_checks: AtomicU64::new(2),
        ..FakeDesktop::default()
    })
    .await;
    let step = serde_json::json!({ "action": "keys", "keys": "a" });
    engine
        .submit(call("a", serde_json::json!([step, step])))
        .await;
    let (seen, response) = until_response(&mut rx, "a").await;
    assert_eq!(response["status"], "user_took_over");
    assert!(desktop.performed.lock().expect("performed").is_empty());
    assert_eq!(desktop.busy_checks.load(Ordering::SeqCst), 0);
    assert_eq!(states(&seen), ["acting", "user", "watching"]);
}

fn states(seen: &[Output]) -> Vec<String> {
    seen.iter()
        .filter_map(|o| match o {
            Output::Ui(v) => v["state"].as_str().map(str::to_owned),
            _ => None,
        })
        .collect()
}

/// The first Esc looks like the user taking over, the second one stops.
#[tokio::test]
async fn a_stop_during_a_take_over_is_shown_as_stopped() {
    let (_, engine, mut rx) = engine(FakeDesktop {
        results: Mutex::new([ControlError::UserActive].into()),
        esc_follows: true,
        ..FakeDesktop::default()
    })
    .await;
    let step = serde_json::json!([{ "action": "keys", "keys": "a" }]);
    engine.submit(call("a", step)).await;
    let (seen, response) = until_response(&mut rx, "a").await;
    assert_eq!(response["status"], "stopped");
    assert_eq!(states(&seen).last().map(String::as_str), Some("stopped"));
}

#[tokio::test]
async fn an_emergency_stop_is_reported_and_clears_the_queue() {
    let (_, engine, mut rx) = engine(FakeDesktop {
        results: Mutex::new([ControlError::Stopped].into()),
        delay: Duration::from_millis(50),
        ..FakeDesktop::default()
    })
    .await;
    let step = serde_json::json!({ "action": "keys", "keys": "a" });
    engine.submit(call("a", serde_json::json!([step]))).await;
    engine.submit(call("b", serde_json::json!([step]))).await;
    assert_eq!(until_response(&mut rx, "a").await.1["status"], "stopped");
    assert_eq!(until_response(&mut rx, "b").await.1["status"], "cancelled");
}

#[tokio::test]
async fn a_stopped_session_stays_stopped_until_it_is_resumed() {
    let (desktop, engine, mut rx) = engine(FakeDesktop::default()).await;
    let step = serde_json::json!([{ "action": "keys", "keys": "a" }]);
    engine.stop();
    engine.submit(call("a", step.clone())).await;
    let (seen, response) = until_response(&mut rx, "a").await;
    assert_eq!(response["status"], "stopped");
    assert!(states(&seen).iter().all(|s| s == "stopped"));
    assert!(desktop.performed.lock().expect("performed").is_empty());
    engine.resume();
    engine.submit(call("b", step)).await;
    assert_eq!(until_response(&mut rx, "b").await.1["status"], "done");
}

#[tokio::test]
async fn drawings_are_checked_and_carry_their_screen() {
    let (_, engine, mut rx) = engine(FakeDesktop::default()).await;
    let annotate = |id: &str, items: serde_json::Value| ToolCallRequest {
        id: id.to_owned(),
        name: ANNOTATE_TOOL.to_owned(),
        arguments: serde_json::json!({ "items": items, "seconds": 900 }),
    };
    engine
        .submit(annotate(
            "a",
            serde_json::json!([{ "kind": "arrow", "x": 2000, "y": 10, "text": "Hier" }]),
        ))
        .await;
    let (seen, response) = until_response(&mut rx, "a").await;
    assert_eq!(response["status"], "shown");
    let drawing = seen
        .iter()
        .find_map(|o| match o {
            Output::Overlay(v) => Some(v),
            _ => None,
        })
        .expect("overlay");
    assert_eq!(drawing["screen"], serde_json::json!([-1920, 0, 1920, 1080]));
    assert_eq!(drawing["items"][0]["x"], 1000.0);
    assert_eq!(drawing["seconds"], 60);
    engine
        .submit(annotate(
            "b",
            serde_json::json!([{ "kind": "script", "x": 1, "y": 1 }]),
        ))
        .await;
    assert!(until_response(&mut rx, "b").await.1["error"].is_string());
}

#[tokio::test]
async fn control_ends_with_the_call() {
    let (desktop, engine, rx) = engine(FakeDesktop::default()).await;
    drop((engine, rx));
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert_eq!(Arc::strong_count(&desktop), 1, "engine must be gone");
}

#[test]
fn a_missing_point_means_where_the_pointer_is() {
    let steps = parse_steps(&serde_json::json!({ "steps": [
        { "action": "move", "x": 227, "y": 267 },
        { "action": "scroll", "dy": 3 },
        { "action": "drag", "to_x": 300, "to_y": 310 },
        { "action": "click" },
    ]}))
    .expect("steps");
    assert_eq!(
        steps[1],
        Action::Scroll {
            x: 227.0,
            y: 267.0,
            dx: 0,
            dy: 3
        }
    );
    assert!(matches!(steps[3], Action::Click { x, y, .. } if x == 300.0 && y == 310.0));
    let lost = serde_json::json!({ "steps": [{ "action": "click" }] });
    assert!(parse_steps(&lost).is_err());
}

#[tokio::test]
async fn a_forbidden_program_is_never_touched_even_in_full_access() {
    let (clicks, response, asked) = click_in("WindowsTerminal.exe", None, "", true, YES).await;
    assert_eq!((clicks, asked.len()), (0, 0));
    assert_eq!(response["status"], "denied");
}

#[tokio::test]
async fn an_app_needs_a_yes_once_and_full_access_asks_nothing() {
    let app = || Question::App("mail.exe".to_owned());
    let (clicks, response, asked) = click_in("mail.exe", None, "", false, NO).await;
    assert_eq!((clicks, asked), (0, vec![app()]));
    assert_eq!(response["status"], "denied");
    let (clicks, _, asked) = click_in("mail.exe", None, "", false, YES).await;
    assert_eq!((clicks, asked), (1, vec![app()]));
    let (clicks, _, asked) = click_in("mail.exe", Some("Send"), "send", true, NO).await;
    assert_eq!((clicks, asked.len()), (1, 0));
}

#[tokio::test]
async fn an_answer_counts_for_the_next_step_and_can_be_taken_back() {
    let (gate, asked) = gate_answering(YES);
    let (_, engine, mut rx) = engine_gated(
        FakeDesktop::gated("mail.exe", None),
        false,
        Arc::clone(&gate),
    )
    .await;
    let click = || serde_json::json!([{ "action": "click", "x": 5, "y": 5 }]);
    for id in ["a", "b"] {
        engine.submit(call(id, click())).await;
        until_response(&mut rx, id).await;
    }
    assert_eq!(asked.lock().expect("asked").len(), 1);
    gate.forget("mail.exe");
    engine.submit(call("c", click())).await;
    until_response(&mut rx, "c").await;
    assert_eq!(asked.lock().expect("asked").len(), 2);
}

#[tokio::test]
async fn waiting_and_moving_need_no_permission() {
    let (gate, asked) = gate_answering(NO);
    let (_, engine, mut rx) =
        engine_gated(FakeDesktop::gated("PrimeCortex.exe", None), false, gate).await;
    let steps = serde_json::json!([
        { "action": "wait", "ms": 1 }, { "action": "move", "x": 1, "y": 1 }
    ]);
    engine.submit(call("a", steps)).await;
    let (_, response) = until_response(&mut rx, "a").await;
    assert_eq!(response["status"], "done");
    assert!(asked.lock().expect("asked").is_empty());
}

#[tokio::test]
async fn an_unknown_program_is_refused() {
    let (desktop, engine, mut rx) = engine(FakeDesktop::unknown()).await;
    engine
        .submit(call(
            "a",
            serde_json::json!([
                { "action": "click", "x": 500, "y": 500 }
            ]),
        ))
        .await;
    let (_, response) = until_response(&mut rx, "a").await;
    assert_eq!(response["status"], "denied");
    assert!(desktop.performed.lock().expect("performed").is_empty());
}

#[tokio::test]
async fn a_send_pauses_whether_the_model_or_the_button_says_so() {
    for (control, say) in [(None, "send the mail"), (Some("Senden"), "")] {
        let (clicks, _, asked) = click_in("mail.exe", control, say, false, YES).await;
        assert_eq!(clicks, 1);
        assert_eq!(asked.last(), Some(&Question::Review("send")));
    }
}

#[test]
fn screen_text_and_colours_are_checked() {
    let good = parse_screen_text(&serde_json::json!({
        "text": "Hallo", "color": "#ff0000", "background": "#101010"
    }))
    .expect("good");
    assert_eq!(good["items"][0]["color"], "#ff0000");
    assert_eq!(good["items"][0]["kind"], "screen_text");
    assert_eq!(good["seconds"], 8);
    assert!(parse_screen_text(&serde_json::json!({ "text": "  " })).is_err());
    let injected = parse_screen_text(&serde_json::json!({
        "text": "x", "color": "red; background:url(evil)"
    }))
    .expect("injected colour is dropped, not passed through");
    assert_eq!(injected["items"][0]["color"], serde_json::Value::Null);
}
