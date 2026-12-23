//! The per-step gate in front of every desktop-control action.
//!
//! Before a step runs it finds the program the step would land in
//! (under the pointer, or with the focus) by executable path or app
//! user model id, refuses what must never be controlled
//! (terminals, this app, elevated windows, security prompts — in
//! every mode), and asks once per app whether PrimeCortex may use
//! it. Full access skips the question but never the refusal.
//!
//! One gate serves both engines: the live `screen.act` worker and
//! the `computer.use` tool. Questions go to the floating bar in the
//! desktop app, so the user can answer while the main window is
//! minimized.

use super::computer_use_policy::AppPolicy;
use primecortex_desktop_control::{Action, AppId, Point, ScreenRect};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, oneshot};

/// How long a review pause lasts before a sensitive step runs.
pub const REVIEW_SECONDS: u64 = 3;
/// How long an app question may wait for an answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(120);

/// One question to the floating bar.
#[derive(Debug, Clone)]
pub struct Ask {
    /// Correlates the answer back to this gate call.
    pub id: String,
    /// `app` or `review`.
    pub kind: String,
    /// Human-readable app name for the question.
    pub app: String,
    /// App identifier to remember ("always allow").
    pub app_id: String,
    /// `send` / `delete` / `buy` / `security` for a review.
    pub sensitive: String,
    /// English sentence for the review card.
    pub description: String,
}

/// Sink for questions: the live engine forwards them to its UI
/// channel; `computer.use` sends them to the desktop app directly.
/// Shared behind an `Arc` so the gate can hold it and call it
/// without owning a boxed closure.
pub type AskSink = Arc<dyn Fn(Ask) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

/// What the gate decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Run the step.
    Allow,
    /// Refused; the string is safe to show the model.
    Deny(String),
}

/// Shared gate state.
pub struct Gate {
    data_dir: Option<std::path::PathBuf>,
    /// Apps allowed in this session ("allow once" answers).
    session_allowed: Mutex<HashSet<String>>,
    /// Questions waiting for the bar's answer, by id.
    pending: AsyncMutex<HashMap<String, oneshot::Sender<bool>>>,
    /// App identifier per pending app question (for "always allow").
    pending_apps: AsyncMutex<HashMap<String, String>>,
    /// Questions ever asked (tests observe the gate through this).
    asked: Mutex<Vec<String>>,
    sink: AsyncMutex<Option<AskSink>>,
    counter: Mutex<u64>,
}

impl Default for Gate {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Gate {
    /// A gate without a data dir (tests, web-only runs): nothing is
    /// remembered between sessions.
    #[must_use]
    pub fn new(data_dir: Option<std::path::PathBuf>) -> Self {
        Self {
            data_dir,
            session_allowed: Mutex::new(HashSet::new()),
            pending: AsyncMutex::new(HashMap::new()),
            pending_apps: AsyncMutex::new(HashMap::new()),
            asked: Mutex::new(Vec::new()),
            sink: AsyncMutex::new(None),
            counter: Mutex::new(0),
        }
    }

    /// Where questions go.
    pub async fn set_sink(&self, sink: AskSink) {
        *self.sink.lock().await = Some(sink);
    }

    /// The data dir this gate persists to, if any.
    #[must_use]
    pub fn data_dir(&self) -> Option<&Path> {
        self.data_dir.as_deref()
    }

    /// The saved always-allowed apps.
    fn saved(&self) -> AppPolicy {
        self.data_dir
            .as_deref()
            .map(AppPolicy::load)
            .unwrap_or_default()
    }

    /// Remember an app for this session only.
    pub fn allow_once(&self, id: &str) {
        if let Ok(mut set) = self.session_allowed.lock() {
            set.insert(id.to_owned());
        }
    }

    /// Remember an app on disk ("always allow").
    pub fn allow_always(&self, id: &str) {
        self.allow_once(id);
        if let Some(dir) = self.data_dir.as_deref() {
            let mut policy = AppPolicy::load(dir);
            policy.allow(id);
            let _ = policy.save(dir);
        }
    }

    /// Whether the app needs no question (saved or allowed once).
    #[must_use]
    pub fn is_allowed(&self, id: &str) -> bool {
        self.saved().allows(id)
            || self
                .session_allowed
                .lock()
                .is_ok_and(|set| set.contains(id))
    }

    fn next_id(&self) -> String {
        let n = self.counter.lock().map_or(1, |mut c| {
            *c += 1;
            *c
        });
        format!("gate-{n}-{}", uuid::Uuid::new_v4().simple())
    }

    /// Whether a review question was ever asked (tests).
    #[must_use]
    pub fn saw_review(&self) -> bool {
        self.asked
            .lock()
            .is_ok_and(|kinds| kinds.iter().any(|k| k == "review"))
    }

    /// How many questions are waiting right now (tests).
    pub async fn pending_count_for_test(&self) -> usize {
        self.pending.lock().await.len()
    }

    /// Ask the bar and wait for the answer. `false` also on timeout
    /// or when no bar is wired (fail closed, except in full access
    /// where the caller never asks).
    pub async fn ask(&self, ask: Ask) -> bool {
        if let Ok(mut kinds) = self.asked.lock() {
            kinds.push(ask.kind.clone());
        }
        let (tx, rx) = oneshot::channel();
        let id = ask.id.clone();
        self.pending.lock().await.insert(id.clone(), tx);
        if !ask.app_id.is_empty() {
            self.pending_apps
                .lock()
                .await
                .insert(id.clone(), ask.app_id.clone());
        }
        let sink = self.sink.lock().await.clone();
        let Some(sink) = sink else {
            self.pending.lock().await.remove(&id);
            self.pending_apps.lock().await.remove(&id);
            return false;
        };
        sink(ask).await;
        match tokio::time::timeout(ASK_TIMEOUT, rx).await {
            Ok(Ok(approved)) => approved,
            // The user never answered, or the bar went away: deny.
            _ => {
                self.pending.lock().await.remove(&id);
                self.pending_apps.lock().await.remove(&id);
                false
            }
        }
    }

    /// Answer a question from the bar (or a test).
    pub async fn answer(&self, id: &str, approved: bool) -> bool {
        match self.pending.lock().await.remove(id) {
            Some(sender) => sender.send(approved).is_ok(),
            None => false,
        }
    }

    /// The app identifier of a pending app question, if still open.
    /// Pending entries carry only their sender; the identifier is
    /// kept alongside in `pending_apps`.
    pub async fn pending_app(&self, id: &str) -> Option<String> {
        self.pending_apps.lock().await.get(id).cloned()
    }

    /// The app question for `app`, asked once and remembered
    /// according to the answer. Full access never reaches here.
    pub async fn ask_app(&self, app: &AppId) -> bool {
        if self.is_allowed(&app.id) {
            return true;
        }
        let approved = self
            .ask(Ask {
                id: self.next_id(),
                kind: "app".to_owned(),
                app: app.display.clone(),
                app_id: app.id.clone(),
                sensitive: String::new(),
                description: String::new(),
            })
            .await;
        if approved {
            self.allow_once(&app.id);
        }
        approved
    }

    /// The review pause before a sensitive step. Resolves `true`
    /// when the countdown ran out without a cancel, `false` when
    /// the user cancelled in the bar.
    pub async fn review(&self, kind: &str, description: &str) -> bool {
        if let Ok(mut kinds) = self.asked.lock() {
            kinds.push("review".to_owned());
        }
        let id = self.next_id();
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        let sink = self.sink.lock().await.clone();
        let Some(sink) = sink else {
            // No bar to cancel in: wait the pause out here.
            tokio::time::sleep(Duration::from_secs(REVIEW_SECONDS)).await;
            self.pending.lock().await.remove(&id);
            return true;
        };
        sink(Ask {
            id: id.clone(),
            kind: "review".to_owned(),
            app: String::new(),
            app_id: String::new(),
            sensitive: kind.to_owned(),
            description: description.to_owned(),
        })
        .await;
        match tokio::time::timeout(Duration::from_secs(REVIEW_SECONDS), rx).await {
            // Cancelled inside the window.
            Ok(Ok(false)) => false,
            // Countdown finished, or an approve arrived early.
            _ => {
                self.pending.lock().await.remove(&id);
                true
            }
        }
    }
}

/// Where a step lands: the pointer for pointing actions, the focus
/// for typing and keys.
pub fn landing_pixel(action: &Action, screen: ScreenRect) -> Option<(i32, i32)> {
    let point = match action {
        Action::Move { x, y } | Action::Click { x, y, .. } | Action::Scroll { x, y, .. } => {
            Some(Point { x: *x, y: *y })
        }
        Action::Drag {
            to_x: x, to_y: y, ..
        } => Some(Point { x: *x, y: *y }),
        Action::Type { .. } | Action::Keys { .. } | Action::Wait { .. } => None,
    };
    point.map(|p| p.to_pixel(screen))
}

/// JSON the bar understands for a question.
pub fn ask_json(ask: &Ask) -> Value {
    serde_json::json!({
        "type": "control_question",
        "id": ask.id,
        "kind": ask.kind,
        "app": ask.app,
        "app_id": ask.app_id,
        "sensitive": ask.sensitive,
        "description": ask.description,
        "seconds": REVIEW_SECONDS,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_desktop_control::{AppId, Refusal, refuse};

    fn app(id: &str) -> AppId {
        AppId {
            id: id.to_owned(),
            exe_path: Some(format!(r"C:\Apps\{id}")),
            display: id.to_owned(),
            elevated: false,
            focused: false,
        }
    }

    #[test]
    fn refusal_comes_before_permission() {
        let own = r"C:\Apps\PrimeCortex.exe";
        let term = app("WindowsTerminal.exe");
        assert_eq!(refuse(&term, own), Some(Refusal::Forbidden));
        let mut admin = app("regedit.exe");
        admin.elevated = true;
        assert_eq!(refuse(&admin, own), Some(Refusal::Elevated));
    }

    #[tokio::test]
    async fn an_answer_reaches_the_waiter_and_always_allow_saves() {
        let dir = std::env::temp_dir().join(format!("pc-gate-{}", uuid::Uuid::new_v4()));
        let gate = Arc::new(Gate::new(Some(dir.clone())));
        // No sink wired: the question fails closed.
        assert!(!gate.ask_app(&app("mspaint.exe")).await);
        // With a sink that answers every question at once.
        let answering = Arc::clone(&gate);
        gate.set_sink(Arc::new(move |ask: Ask| {
            let gate = Arc::clone(&answering);
            Box::pin(async move {
                let _ = gate.answer(&ask.id, true).await;
            })
        }))
        .await;
        // The sink answers; a second ask is allowed once.
        assert!(gate.ask_app(&app("mspaint.exe")).await);
        assert!(gate.is_allowed("mspaint.exe"));
        gate.allow_always("mspaint.exe");
        assert!(AppPolicy::load(&dir).allows("mspaint.exe"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_review_cancel_stops_the_step() {
        let gate = Arc::new(Gate::new(None));
        let cancelling = Arc::clone(&gate);
        gate.set_sink(Arc::new(move |ask: Ask| {
            let gate = Arc::clone(&cancelling);
            Box::pin(async move {
                let _ = gate.answer(&ask.id, false).await;
            })
        }))
        .await;
        assert!(!gate.review("delete", "This step deletes something.").await);
    }
}
