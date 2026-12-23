//! The check in front of every desktop-control step, shared by Skydive
//! and `computer.use`.
//!
//! It finds the program the step would land in, refuses what is never
//! controlled (terminals, this app, administrator windows, security
//! prompts, in every mode), asks once per app, and pauses before steps
//! that send, delete, buy or change security settings. Full access skips
//! the question and the pause, never the refusal.
//!
//! Questions appear in the floating bar of the desktop app. The request
//! stays open until the user answers, so an answer cannot get lost or
//! come from anywhere else.

use super::computer_use_policy::AppPolicy;
use super::skydive::Desktop;
use primecortex_desktop_control::{Action, AppId, Point, ScreenRect, classify};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Length of the pause before a sensitive step.
const REVIEW_SECONDS: u64 = 3;
const ASK_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
    /// May this program be used?
    App(String),
    /// The step runs when the countdown ends, unless cancelled.
    Review(&'static str),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Answer {
    pub approved: bool,
    pub always: bool,
}

type Ask = Arc<dyn Fn(Question) -> futures::future::BoxFuture<'static, Answer> + Send + Sync>;

pub struct Gate {
    data_dir: Option<PathBuf>,
    /// Allowed until the server ends.
    session: Mutex<HashSet<String>>,
    ask: Ask,
    /// One question at a time.
    asking: tokio::sync::Mutex<()>,
}

/// No answer means no.
async fn ask_in_the_app(question: Question) -> Answer {
    let (body, limit) = match question {
        Question::App(app) => (
            serde_json::json!({ "op": "ask", "kind": "app", "app": app }),
            ASK_TIMEOUT,
        ),
        Question::Review(what) => (
            serde_json::json!({
                "op": "ask", "kind": "review", "sensitive": what, "seconds": REVIEW_SECONDS,
            }),
            Duration::from_secs(REVIEW_SECONDS + 10),
        ),
    };
    match primecortex_tools::desktop_app_request_within(body, limit).await {
        Ok(reply) => Answer {
            approved: reply["approved"] == true,
            always: reply["always"] == true,
        },
        Err(e) => {
            tracing::warn!("desktop question: {e}");
            Answer::default()
        }
    }
}

impl Gate {
    #[must_use]
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        Self::with_ask(data_dir, Arc::new(|q| Box::pin(ask_in_the_app(q))))
    }

    pub(super) fn with_ask(data_dir: Option<PathBuf>, ask: Ask) -> Self {
        Self {
            data_dir,
            session: Mutex::new(HashSet::new()),
            ask,
            asking: tokio::sync::Mutex::new(()),
        }
    }

    pub(super) const fn has_data_dir(&self) -> bool {
        self.data_dir.is_some()
    }

    fn is_allowed(&self, id: &str) -> bool {
        let saved = self.data_dir.as_deref().map(AppPolicy::load);
        saved.is_some_and(|p| p.allows(id)) || self.session.lock().is_ok_and(|s| s.contains(id))
    }

    /// The user took the permission back in the settings.
    pub(super) fn forget(&self, id: &str) {
        if let Ok(mut session) = self.session.lock() {
            session.remove(id);
        }
    }

    async fn may_use(&self, app: &AppId) -> bool {
        let _one = self.asking.lock().await;
        if self.is_allowed(&app.id) {
            return true;
        }
        let answer = (self.ask)(Question::App(app.display.clone())).await;
        if !answer.approved {
            return false;
        }
        if let Ok(mut session) = self.session.lock() {
            session.insert(app.id.clone());
        }
        if answer.always
            && let Some(dir) = self.data_dir.as_deref()
        {
            let mut policy = AppPolicy::load(dir);
            policy.allow(&app.id);
            if let Err(e) = policy.save(dir) {
                tracing::warn!("allowed apps: {e}");
            }
        }
        true
    }

    /// `Err` says why the step must not run; the model may read it.
    pub(super) async fn check(
        &self,
        desktop: &Arc<dyn Desktop>,
        action: &Action,
        declared: Option<&str>,
        screen: ScreenRect,
        full_access: bool,
    ) -> Result<(), String> {
        // Neither changes anything in a program.
        if matches!(action, Action::Move { .. } | Action::Wait { .. }) {
            return Ok(());
        }
        let points = landing_points(action, screen);
        let clicks = matches!(action, Action::Click { .. } | Action::Drag { .. });
        let commits = matches!(action, Action::Keys { .. });
        let (d, at) = (Arc::clone(desktop), points.clone());
        let look = tokio::task::spawn_blocking(move || {
            let apps: Vec<Option<AppId>> = if at.is_empty() {
                vec![d.focused_app()]
            } else {
                at.iter().map(|p| d.app_at(*p)).collect()
            };
            let control = match at.first() {
                Some(p) if clicks && !full_access => d.control_text_at(*p),
                None if commits && !full_access => d.focused_control_text(),
                _ => None,
            };
            let secure = primecortex_desktop_control::on_secure_desktop();
            (apps, control, secure)
        });
        let Ok((apps, control, secure)) = look.await else {
            return Err("the screen could not be checked; nothing was done".to_owned());
        };
        if secure {
            return Err(
                "Windows shows a security prompt or is locked; nothing was done".to_owned(),
            );
        }
        for app in apps {
            let Some(app) = app else {
                return Err(
                    "the program this step would use could not be identified; nothing was done"
                        .to_owned(),
                );
            };
            let own = primecortex_desktop_control::own_exe();
            if let Some(refusal) = primecortex_desktop_control::refuse(&app, &own) {
                return Err(format!("nothing was done: {}", refusal.reason()));
            }
            if !full_access && !self.may_use(&app).await {
                return Err(format!(
                    "the user did not allow PrimeCortex to use {}; nothing was done",
                    app.display
                ));
            }
        }
        if !full_access && let Some(what) = classify(action, declared, control.as_deref()) {
            let _one = self.asking.lock().await;
            if !(self.ask)(Question::Review(what.name())).await.approved {
                return Err("the user cancelled this step; nothing was done".to_owned());
            }
        }
        Ok(())
    }
}

/// Pixels a step touches; empty when it goes to the keyboard focus.
fn landing_points(action: &Action, screen: ScreenRect) -> Vec<(i32, i32)> {
    let pixel = |x: f64, y: f64| Point { x, y }.to_pixel(screen);
    match action {
        Action::Move { x, y } | Action::Click { x, y, .. } | Action::Scroll { x, y, .. } => {
            vec![pixel(*x, *y)]
        }
        Action::Drag { x, y, to_x, to_y } => vec![pixel(*x, *y), pixel(*to_x, *to_y)],
        Action::Type { .. } | Action::Keys { .. } | Action::Wait { .. } => Vec::new(),
    }
}
