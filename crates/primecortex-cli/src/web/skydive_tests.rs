use super::*;
use std::collections::VecDeque;

const SCREEN: ScreenRect = ScreenRect {
    left: -1920,
    top: 0,
    width: 1920,
    height: 1080,
};

#[derive(Default)]
pub(in crate::web) struct FakeDesktop {
    performed: Mutex<Vec<(Action, ScreenRect)>>,
    /// Results of the next actions; empty = success.
    results: Mutex<VecDeque<ControlError>>,
    /// Checks that still report an active user.
    busy_checks: AtomicU64,
    delay: Duration,
    stopped: std::sync::atomic::AtomicBool,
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
        Ok(())
    }
    fn perform(&self, action: &Action, screen: ScreenRect, _: u32) -> Result<(), ControlError> {
        std::thread::sleep(self.delay);
        if let Some(e) = self.results.lock().expect("results").pop_front() {
            return Err(e);
        }
        self.performed
            .lock()
            .expect("performed")
            .push((action.clone(), screen));
        Ok(())
    }
    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
    fn resume(&self) {
        self.stopped.store(false, Ordering::SeqCst);
    }
}

async fn engine(desktop: FakeDesktop) -> (Arc<FakeDesktop>, Arc<Skydive>, mpsc::Receiver<Output>) {
    let desktop = Arc::new(desktop);
    let (tx, mut rx) = mpsc::channel(64);
    let engine = Skydive::with_desktop(Arc::clone(&desktop) as Arc<dyn Desktop>, 0, tx);
    // The first frame defines what the model's points refer to.
    assert!(matches!(rx.recv().await, Some(Output::Frame(_))));
    (desktop, engine, rx)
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
    let states: Vec<String> = seen
        .iter()
        .filter_map(|o| match o {
            Output::Ui(v) => v["state"].as_str().map(str::to_owned),
            _ => None,
        })
        .collect();
    assert_eq!(states, ["acting", "user", "watching"]);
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
