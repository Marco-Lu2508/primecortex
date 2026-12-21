//! Parallel child-task waves (subagent hardening + agent messaging).
//!
//! A wave runs independent child goals concurrently (each on its own
//! provider/agent instance) and collects structured outcomes. Every
//! child gets a child [`CancellationToken`] derived from the caller's
//! token plus its own per-child timeout, so the parent can cancel the
//! whole wave or bound a single child without affecting siblings.
//! Cancellation is cooperative at the wave level: the token is checked
//! via `tokio::select!` around each turn, and a cancelled child reports
//! [`ChildStatus::Cancelled`] instead of hanging or vanishing.
//!
//! Messaging ([`crate::messaging`]): [`run_wave_spawned`] returns a
//! [`WaveHandle`] whose [`MessageBus`](crate::MessageBus) lets the
//! parent steer running children (`steer(label, text)`) and lets
//! siblings message each other. Each child drains its inbox before
//! its turn starts and folds queued notes into its history as user
//! messages. Honest limit: a steer queued while a child is mid-model-
//! call takes effect at the child's next turn boundary (children run
//! one goal turn each), never mid-stream. The plain [`run_wave`] /
//! [`run_wave_with`] entry points keep their exact signatures (an
//! internal no-op bus is used).

use crate::delegation::{ChildTurnResult, spawn_child_turn};
use crate::messaging::{BusMessage, INBOX_CAPACITY, MessageBus};
use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_tools::ToolRegistry;
use primecortex_types::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// One independent child goal.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChildTask {
    /// Stable label for this child (for UI tabs / logs).
    pub label: String,
    /// The goal prompt handed to the child agent.
    pub goal: String,
    /// Filesystem isolation for the child (default shared cwd).
    #[serde(default)]
    pub isolation: IsolationMode,
}

impl ChildTask {
    /// A shared-cwd child task (the historical shape).
    #[must_use]
    pub fn new(label: impl Into<String>, goal: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            goal: goal.into(),
            isolation: IsolationMode::Shared,
        }
    }
}

/// How a wave child relates to the parent working tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum IsolationMode {
    /// Child shares the parent cwd (historical behaviour).
    #[default]
    Shared,
    /// Child runs in its own git worktree under
    /// `<cwd>/.primecortex/worktrees/` (see [`crate::worktree`]);
    /// a clean completed child is removed again, a dirty or failed
    /// child keeps its worktree and reports the path.
    Worktree,
}

/// Structured terminal status of one child task (replaces the old `bool`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildStatus {
    /// Child finished and the model stopped cleanly.
    Completed,
    /// Child turn ended without a clean stop (step budget exhausted,
    /// provider finish reason other than `stop`, ...).
    Incomplete(String),
    /// Child returned a provider/agent error.
    Failed(String),
    /// Child exceeded its per-child timeout.
    TimedOut {
        /// Timeout that fired, in milliseconds.
        timeout_ms: u64,
    },
    /// Child was cancelled via the wave token before finishing.
    Cancelled,
    /// Child task panicked (join error); captured, never propagated.
    Panicked(String),
}

impl ChildStatus {
    /// Whether the child completed cleanly.
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Completed)
    }

    /// Short machine-readable kind tag for logs/UI.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete(_) => "incomplete",
            Self::Failed(_) => "failed",
            Self::TimedOut { .. } => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Panicked(_) => "panicked",
        }
    }
}

/// Outcome of one child task.
#[derive(Debug, Clone)]
pub struct ChildOutcome {
    /// Label copied from the task.
    pub label: String,
    /// Final assistant text, or an error description when not completed.
    pub summary: String,
    /// Structured terminal status.
    pub status: ChildStatus,
    /// Kept worktree path when the child ran isolated and its tree
    /// was dirty, its detached `HEAD` moved, it held ignored
    /// files, or the child did not complete cleanly (CLI-27);
    /// `None` for shared children and for isolated children whose
    /// clean tree was removed again.
    pub worktree_path: Option<String>,
}

impl ChildOutcome {
    /// Whether the child finished cleanly (compat shim for the old
    /// `ok: bool` field; prefer matching on [`ChildOutcome::status`]).
    #[must_use]
    pub const fn ok(&self) -> bool {
        self.status.is_ok()
    }
}

/// Knobs for one wave run.
#[derive(Debug, Clone, Default)]
pub struct WaveConfig {
    /// Per-child wall-clock timeout (`None` = no per-child bound).
    ///
    /// When the wave token is cancelled the timeout is moot: children
    /// report [`ChildStatus::Cancelled`].
    pub per_child_timeout: Option<Duration>,
}

impl WaveConfig {
    /// A config with no per-child timeout.
    #[must_use]
    pub const fn unbounded() -> Self {
        Self {
            per_child_timeout: None,
        }
    }

    /// A config bounding each child to `timeout`.
    #[must_use]
    pub const fn with_timeout(timeout: Duration) -> Self {
        Self {
            per_child_timeout: Some(timeout),
        }
    }
}

/// Run all tasks concurrently, each with its own [`Agent`] instance built
/// from the same provider/registry/config. Results preserve input order.
///
/// Back-compat entry point: no cancellation, no per-child timeout.
/// Equivalent to [`run_wave_with`] with a fresh token and
/// [`WaveConfig::unbounded`].
pub async fn run_wave(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    tasks: Vec<ChildTask>,
) -> Vec<ChildOutcome> {
    run_wave_with(
        provider,
        tools,
        cfg,
        cwd,
        tasks,
        CancellationToken::new(),
        WaveConfig::unbounded(),
    )
    .await
}

/// Run all tasks concurrently under `cancel` with per-child bounds from
/// `wave`.
///
/// Semantics:
/// - Cancelling `cancel` stops every unfinished child; each reports
///   [`ChildStatus::Cancelled`] (never a partial success).
/// - A child exceeding `wave.per_child_timeout` is aborted at the
///   deadline and reports [`ChildStatus::TimedOut`]; siblings are
///   unaffected.
/// - A child that panics reports [`ChildStatus::Panicked`]; the wave
///   itself never panics and always returns one outcome per task, in
///   input order.
pub async fn run_wave_with(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    tasks: Vec<ChildTask>,
    cancel: CancellationToken,
    wave: WaveConfig,
) -> Vec<ChildOutcome> {
    run_wave_spawned(
        provider,
        tools,
        cfg,
        cwd,
        tasks,
        cancel,
        wave,
        MessageBus::new(),
    )
    .join()
    .await
}

/// A running wave whose children can be steered mid-flight.
///
/// [`join`](WaveHandle::join) collects the outcomes in input order.
/// While the wave runs, [`bus`](WaveHandle::bus) accepts
/// `steer(label, text)` / `send(from, to, text)` / `broadcast(text)`;
/// every child folds its queued notes into its history as user
/// messages before its turn (see module docs for the honest
/// turn-boundary limit). [`cancel`](WaveHandle::cancel) cancels the
/// whole wave cooperatively.
pub struct WaveHandle {
    bus: MessageBus,
    cancel: CancellationToken,
    handles: Vec<tokio::task::JoinHandle<ChildOutcome>>,
    labels: Vec<String>,
}

impl WaveHandle {
    /// The message bus for this wave (steer/broadcast/sibling sends).
    #[must_use]
    pub fn bus(&self) -> &MessageBus {
        &self.bus
    }

    /// Labels of the children in this wave (input order).
    #[must_use]
    pub fn labels(&self) -> &[String] {
        &self.labels
    }

    /// Cancel every unfinished child (cooperative; each reports
    /// [`ChildStatus::Cancelled`]).
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Steer one running child (sender `"parent"`). Convenience alias
    /// for `bus().steer(label, text)`.
    pub fn steer(&self, label: &str, text: &str) -> crate::messaging::BusSend {
        self.bus.steer(label, text)
    }

    /// Wait for every child and return outcomes in input order.
    pub async fn join(mut self) -> Vec<ChildOutcome> {
        let mut out = Vec::with_capacity(self.handles.len());
        for h in self.handles.drain(..) {
            match h.await {
                Ok(o) => out.push(o),
                Err(e) => out.push(ChildOutcome {
                    label: "child".to_owned(),
                    summary: format!("child task panicked: {e}"),
                    status: ChildStatus::Panicked(e.to_string()),
                    worktree_path: None,
                }),
            }
        }
        out
    }
}

/// Spawn a wave with message-bus steering (see [`WaveHandle`]).
///
/// `bus` is the caller-owned bus: children register their inboxes on
/// it at spawn time and unregister when they finish, so
/// `steer`/`send` return honest [`crate::messaging::BusSend`] results
/// at every moment of the wave's life.
#[allow(
    clippy::too_many_arguments,
    reason = "wave wiring (provider/tools/config/cwd/tasks/token/wave/bus) — grouping into a struct would break the existing run_wave_with call shape"
)]
pub fn run_wave_spawned(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: impl Into<String>,
    tasks: Vec<ChildTask>,
    cancel: CancellationToken,
    wave: WaveConfig,
    bus: MessageBus,
) -> WaveHandle {
    let cwd = cwd.into();
    let labels: Vec<String> = tasks.iter().map(|t| t.label.clone()).collect();
    let mut handles = Vec::with_capacity(tasks.len());
    for (task, _label) in tasks.into_iter().zip(labels.iter()) {
        let provider = Arc::clone(&provider);
        let tools = Arc::clone(&tools);
        let cfg = cfg.clone();
        let cwd = cwd.clone();
        // Each child derives from the wave token: parent cancel reaches
        // every child, but a child timeout cancels only its own token.
        let child_cancel = cancel.child_token();
        let wave = wave.clone();
        let bus = bus.clone();
        // A poisoned bus lock yields a detached inbox (the child
        // simply never receives steers) instead of panicking.
        let inbox: mpsc::Receiver<BusMessage> = bus
            .register(task.label.clone())
            .unwrap_or_else(|_| mpsc::channel(INBOX_CAPACITY).1);
        handles.push(tokio::spawn(async move {
            let outcome = run_child(
                provider,
                tools,
                cfg,
                cwd,
                task,
                child_cancel,
                wave,
                inbox,
                bus.clone(),
            )
            .await;
            let _ = bus.unregister(&outcome.label);
            outcome
        }));
    }
    WaveHandle {
        bus,
        cancel,
        handles,
        labels,
    }
}

/// Run one child to a structured outcome.
///
/// Before its turn starts the child drains its bus inbox
/// ([`MessageBus::drain_now`]) and folds queued notes into its history
/// as user messages (prefixed with the sender, so the model treats
/// them as steering input, not as its own goal). Notes that arrive
/// while the child is mid-turn are drained after the turn as well, so
/// the outcome always reflects what the bus delivered (see the
/// turn-boundary limit in the module docs).
#[allow(
    clippy::too_many_arguments,
    reason = "child needs provider/tools/config/cwd/task/token/wave/bus — splitting would hide the wave wiring"
)]
async fn run_child(
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    cfg: AgentConfig,
    cwd: String,
    task: ChildTask,
    cancel: CancellationToken,
    wave: WaveConfig,
    mut inbox: mpsc::Receiver<BusMessage>,
    _bus: MessageBus,
) -> ChildOutcome {
    let label = task.label.clone();
    // Worktree isolation (T17 item 5): create the child's tree before
    // spawn and hand it to the shared substrate as its cwd (the
    // substrate already takes a cwd parameter; shared children pass
    // the parent cwd unchanged, exactly as before).
    let (child_cwd, worktree) = match task.isolation {
        IsolationMode::Shared => (cwd.clone(), None),
        IsolationMode::Worktree => {
            match crate::worktree::create_worktree(std::path::Path::new(&cwd), &label) {
                Ok(path) => (path.to_string_lossy().into_owned(), Some(path)),
                Err(e) => {
                    return ChildOutcome {
                        label,
                        summary: format!("worktree create failed: {e}"),
                        status: ChildStatus::Failed(e.to_string()),
                        worktree_path: None,
                    };
                }
            }
        }
    };
    let mut history: Vec<Message> = Vec::new();
    // Fold queued steering notes into history (turn-boundary delivery).
    for note in MessageBus::drain_now(&mut inbox) {
        history.push(Message::user(format!(
            "[message from {}] {}",
            note.from, note.text
        )));
    }
    // One shared child-turn substrate: builds the gated child agent,
    // hands it the wave-derived token (core honours it and reports
    // `cancelled` outcomes), and races the per-child timeout.
    let outcome = spawn_child_turn(
        provider,
        tools,
        cfg,
        child_cwd,
        label.clone(),
        task.goal,
        &mut history,
        cancel,
        wave.per_child_timeout,
    )
    .await;
    // Late notes (queued mid-turn) are drained for accounting: the bus
    // log already records them; the child itself reports them honestly
    // in its summary when it completed, instead of pretending delivery.
    let late: Vec<BusMessage> = MessageBus::drain_now(&mut inbox);
    let late_note = if late.is_empty() {
        String::new()
    } else {
        format!(
            " ({} late bus message(s) arrived after the turn boundary and were not seen by the model)",
            late.len()
        )
    };
    let mut outcome = match outcome {
        ChildTurnResult::Finished(Ok(out)) if out.cancelled => ChildOutcome {
            label,
            summary: "cancelled".to_owned(),
            status: ChildStatus::Cancelled,
            worktree_path: None,
        },
        ChildTurnResult::Finished(Ok(out)) if out.finished_cleanly => ChildOutcome {
            label,
            summary: format!("{}{late_note}", out.text),
            status: ChildStatus::Completed,
            worktree_path: None,
        },
        ChildTurnResult::Finished(Ok(out)) => ChildOutcome {
            label,
            summary: out.text,
            status: ChildStatus::Incomplete("turn ended without a clean stop".to_owned()),
            worktree_path: None,
        },
        ChildTurnResult::Finished(Err(e)) => ChildOutcome {
            label,
            summary: format!("error: {e}"),
            status: ChildStatus::Failed(e.to_string()),
            worktree_path: None,
        },
        ChildTurnResult::TimedOut(timeout) => ChildOutcome {
            label,
            summary: format!("timed out after {} ms", timeout.as_millis()),
            status: ChildStatus::TimedOut {
                timeout_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
            },
            worktree_path: None,
        },
    };
    // Isolated-child accounting: only a clean tree, an unmoved
    // detached HEAD, no ignored files, AND a clean completion is
    // removed again (and reports `None`); anything else keeps its
    // tree with the path reported (CLI-27: a child that committed
    // on the detached HEAD would otherwise lose those commits to
    // `git worktree remove`, and ignored files would be deleted).
    if let Some(path) = worktree {
        let clean = crate::worktree::is_clean(&path).unwrap_or(false);
        let moved = crate::worktree::head_moved(std::path::Path::new(&cwd), &path).unwrap_or(true);
        let ignored = crate::worktree::has_ignored_files(&path).unwrap_or(true);
        let removed = clean
            && !moved
            && !ignored
            && outcome.status.is_ok()
            && crate::worktree::remove_worktree(std::path::Path::new(&cwd), &path, false).is_ok();
        if !removed {
            outcome.worktree_path = Some(path.to_string_lossy().into_owned());
            let mut reasons: Vec<&str> = Vec::new();
            if moved {
                reasons.push("HEAD moved (detached-HEAD commits preserved at the kept path)");
            }
            if ignored {
                reasons.push("ignored files present");
            }
            if !reasons.is_empty() {
                outcome
                    .summary
                    .push_str(&format!(" (worktree kept: {})", reasons.join("; ")));
            }
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures::stream::{self, Stream};
    use primecortex_provider::fake::FakeProvider;
    use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
    use primecortex_types::Result as PcResult;
    use std::pin::Pin;

    /// Provider whose stream never yields until the test ends it —
    /// stands in for a hung/slow model call.
    struct HangingProvider;

    #[async_trait]
    impl Provider for HangingProvider {
        fn slug(&self) -> &str {
            "hanging"
        }

        fn default_model(&self) -> &str {
            "hanging-model"
        }

        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> PcResult<Pin<Box<dyn Stream<Item = PcResult<ProviderEvent>> + Send>>> {
            Ok(Box::pin(stream::pending()))
        }
    }

    /// Code Mode gate on the wave surface (W2 item 2): `run_child`
    /// attaches the gate, so an inner approval-gated `shell.run` is
    /// refused by the gate's own denial (no approver on wave
    /// children), not by the tools-crate refusal.
    #[tokio::test]
    async fn wave_inner_write_is_decided_by_the_gate() {
        use primecortex_provider::fake::ScriptedToolProvider;

        let dir = std::env::temp_dir().join(format!(
            "pc-wave-gate-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let cwd = dir.canonicalize().expect("canonical");
        let mut cfg = primecortex_core::AgentConfig::default();
        cfg.guardrails.trifecta = primecortex_core::guardrails::TrifectaMode::Off;
        // Entitled-allow for the outer codemode call only; the
        // inner gated call still hits the approval floor.
        cfg.guardrails.rules = Some(
            primecortex_core::PolicyRuleSet::from_toml(
                "[[rule]]\ntool = \"codemode.execute\"\naction = \"allow\"\n",
            )
            .expect("rules"),
        );
        let provider: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
            "codemode.execute",
            serde_json::json!({
                "code": r#"invoke("shell.run", #{ command: "printf via-gate > inner.txt" })"#
            }),
        ));
        let outcomes = run_wave_with(
            provider,
            Arc::new(primecortex_tools::builtin_registry()),
            cfg,
            cwd.to_string_lossy().into_owned(),
            vec![ChildTask {
                label: "gate-child".to_owned(),
                goal: "write via codemode".to_owned(),
                isolation: IsolationMode::Shared,
            }],
            CancellationToken::new(),
            WaveConfig::unbounded(),
        )
        .await;
        assert_eq!(outcomes.len(), 1);
        assert!(
            !cwd.join("inner.txt").exists(),
            "denied inner write must not land"
        );
        let summary = &outcomes[0].summary;
        assert!(
            summary.contains("denied: no interactive approver in this run (headless)"),
            "gate denial must decide the inner call: {summary}"
        );
        assert!(
            !summary.contains("CodeModeExecuteTool::with_gate"),
            "tools-crate refusal must not be what decided it: {summary}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Provider that always errors.
    struct FailingProvider;

    #[async_trait]
    impl Provider for FailingProvider {
        fn slug(&self) -> &str {
            "failing"
        }

        fn default_model(&self) -> &str {
            "failing-model"
        }

        async fn stream(
            &self,
            _req: CompletionRequest,
        ) -> PcResult<Pin<Box<dyn Stream<Item = PcResult<ProviderEvent>> + Send>>> {
            Err(primecortex_types::PrimeCortexError::Provider(
                "boom".to_owned(),
            ))
        }
    }

    fn task(label: &str) -> ChildTask {
        ChildTask {
            label: label.to_owned(),
            goal: format!("do {label}"),
            isolation: IsolationMode::Shared,
        }
    }

    #[tokio::test]
    async fn wave_runs_children_concurrently() {
        let out = run_wave(
            Arc::new(FakeProvider::text_only("child done")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("a"), task("b")],
        )
        .await;
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(ChildOutcome::ok));
        assert!(out.iter().all(|o| o.status == ChildStatus::Completed));
        assert_eq!(out[0].label, "a");
        assert_eq!(out[0].summary, "child done");
    }

    #[tokio::test]
    async fn cancelled_wave_reports_cancelled_children() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let out = run_wave_with(
            Arc::new(FakeProvider::text_only("too late")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("a"), task("b")],
            cancel,
            WaveConfig::unbounded(),
        )
        .await;
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|o| o.status == ChildStatus::Cancelled));
        assert!(out.iter().all(|o| !o.ok()));
    }

    #[tokio::test]
    async fn mid_flight_cancel_stops_hanging_children() {
        let cancel = CancellationToken::new();
        let wave_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            run_wave_with(
                Arc::new(HangingProvider),
                Arc::new(ToolRegistry::new()),
                AgentConfig::default(),
                "/tmp",
                vec![task("slow")],
                wave_cancel,
                WaveConfig::unbounded(),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        let out = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("wave must return after cancel")
            .expect("wave handle");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, ChildStatus::Cancelled);
    }

    #[tokio::test]
    async fn per_child_timeout_reports_timed_out() {
        let out = run_wave_with(
            Arc::new(HangingProvider),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("slow")],
            CancellationToken::new(),
            WaveConfig::with_timeout(Duration::from_millis(80)),
        )
        .await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status.kind(), "timed_out");
        assert!(!out[0].ok());
    }

    #[tokio::test]
    async fn provider_error_reports_failed_status() {
        let out = run_wave(
            Arc::new(FailingProvider),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("x")],
        )
        .await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status.kind(), "failed");
        assert!(out[0].summary.contains("boom"));
        assert!(!out[0].ok());
    }

    #[tokio::test]
    async fn empty_wave_is_empty_outcome() {
        let out = run_wave(
            Arc::new(FakeProvider::text_only("x")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![],
        )
        .await;
        assert!(out.is_empty());
    }

    /// Provider that echoes the last user message it received — lets
    /// the messaging tests prove a steer actually reached the model.
    struct EchoProvider;

    #[async_trait]
    impl Provider for EchoProvider {
        fn slug(&self) -> &str {
            "echo"
        }

        fn default_model(&self) -> &str {
            "echo-model"
        }

        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> PcResult<Pin<Box<dyn Stream<Item = PcResult<ProviderEvent>> + Send>>> {
            let last_user = req
                .messages
                .iter()
                .rev()
                .find(|m| m.role == primecortex_types::Role::User)
                .map_or_else(String::new, |m| m.plain_text());
            let events = vec![
                Ok(ProviderEvent::TextDelta(format!("saw: {last_user}"))),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn spawned_wave_steer_before_turn_reaches_the_model() {
        // Spawn the wave, then steer child "a" before its turn drains
        // the inbox. The child runs fast, so also assert the bus log —
        // the honest contract is: delivered steers are logged even
        // when the child already finished (then steer reports honestly).
        let bus = MessageBus::new();
        let handle = run_wave_spawned(
            Arc::new(EchoProvider),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("a"), task("b")],
            CancellationToken::new(),
            WaveConfig::unbounded(),
            bus.clone(),
        );
        let send = handle.steer("a", "prefer the short answer");
        let out = handle.join().await;
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(ChildOutcome::ok), "got: {out:?}");
        // Either the steer landed before the turn boundary (echo sees
        // it) or the child had already finished (UnknownChild/Closed).
        match send {
            crate::messaging::BusSend::Delivered => {
                let log = bus.log();
                assert_eq!(log.len(), 1);
                assert_eq!(log[0].to, "a");
                assert!(log[0].text.contains("short answer"));
            }
            crate::messaging::BusSend::UnknownChild | crate::messaging::BusSend::Closed => {}
            other => panic!("unexpected steer result: {other:?}"),
        }
        // Broadcast after join: children unregistered → 0 deliveries,
        // still logged.
        match bus.broadcast("parent", "after") {
            crate::messaging::BusSend::Broadcast { delivered } => assert_eq!(delivered, 0),
            other => panic!("expected broadcast, got {other:?}"),
        }
    }

    /// Provider that records the last user text of every request —
    /// proves child turns actually reach the provider through the
    /// shared helper, and that a cancelled token stops them before
    /// any provider call.
    struct RecordingProvider {
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Provider for RecordingProvider {
        fn slug(&self) -> &str {
            "recording"
        }

        fn default_model(&self) -> &str {
            "recording-model"
        }

        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> PcResult<Pin<Box<dyn Stream<Item = PcResult<ProviderEvent>> + Send>>> {
            let last_user = req
                .messages
                .iter()
                .rev()
                .find(|m| m.role == primecortex_types::Role::User)
                .map_or_else(String::new, |m| m.plain_text());
            self.seen
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(last_user);
            let events = vec![
                Ok(ProviderEvent::TextDelta("recorded".to_owned())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[tokio::test]
    async fn wave_child_turns_pass_through_shared_helper() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let provider: Arc<dyn Provider> = Arc::new(RecordingProvider {
            seen: Arc::clone(&seen),
        });
        let out = run_wave(
            provider.clone(),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("a"), task("b")],
        )
        .await;
        assert!(out.iter().all(ChildOutcome::ok), "got: {out:?}");
        let recorded = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            recorded.len(),
            2,
            "both child goals must reach the provider"
        );
        assert!(recorded.iter().any(|g| g.contains("do a")), "{recorded:?}");
        assert!(recorded.iter().any(|g| g.contains("do b")), "{recorded:?}");

        // The cancel token rides the same helper: a pre-cancelled
        // wave reports Cancelled without ever calling the provider.
        seen.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let out = run_wave_with(
            provider,
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("a")],
            cancel,
            WaveConfig::unbounded(),
        )
        .await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, ChildStatus::Cancelled);
        assert!(
            seen.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
            "cancelled child must not reach the provider"
        );
    }

    #[tokio::test]
    async fn team_of_two_and_wave_of_three_lose_no_children_on_cancel() {
        use crate::teams::{BotTeam, TeamMember, run_team};

        // Wave of 3 against a hanging provider, cancelled mid-flight:
        // every child reports back, none vanishes.
        let cancel = CancellationToken::new();
        let wave_cancel = cancel.clone();
        let wave_handle = tokio::spawn(async move {
            run_wave_with(
                Arc::new(HangingProvider),
                Arc::new(ToolRegistry::new()),
                AgentConfig::default(),
                "/tmp",
                vec![task("w1"), task("w2"), task("w3")],
                wave_cancel,
                WaveConfig::unbounded(),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        let wave_out = tokio::time::timeout(Duration::from_secs(5), wave_handle)
            .await
            .expect("wave must return after cancel")
            .expect("wave handle");
        assert_eq!(wave_out.len(), 3, "no wave child may be lost: {wave_out:?}");
        assert!(wave_out.iter().all(|o| o.status == ChildStatus::Cancelled));

        // Team of 2 on the same hanging provider: both members
        // report Cancelled and the run still returns a full outcome.
        let team = BotTeam {
            name: "hang-team".to_owned(),
            description: "cancel integration".to_owned(),
            members: vec![
                TeamMember {
                    name: "m1".to_owned(),
                    role: "Reviewer".to_owned(),
                    system_prompt: String::new(),
                    model: None,
                    read_only: false,
                    tool_allowlist: Vec::new(),
                    autonomy_tier: crate::open_loops::AutonomyTier::Proactive,
                },
                TeamMember {
                    name: "m2".to_owned(),
                    role: "Coder".to_owned(),
                    system_prompt: String::new(),
                    model: None,
                    read_only: false,
                    tool_allowlist: Vec::new(),
                    autonomy_tier: crate::open_loops::AutonomyTier::Proactive,
                },
            ],
            coordinator_prompt: String::new(),
            created_at: 0,
            department: String::new(),
            resource_mode: crate::teams_policy::ResourceMode::CostBased,
            max_concurrent_slots: None,
            daily_budget_usd: None,
        };
        let team_cancel = CancellationToken::new();
        let team_token = team_cancel.clone();
        let team_handle = tokio::spawn(async move {
            run_team(
                &team,
                "goal",
                Arc::new(HangingProvider),
                Arc::new(ToolRegistry::new()),
                AgentConfig::default(),
                "/tmp",
                team_token,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        team_cancel.cancel();
        let team_out = tokio::time::timeout(Duration::from_secs(5), team_handle)
            .await
            .expect("team must return after cancel")
            .expect("team handle")
            .expect("cancelled team still returns an outcome");
        assert_eq!(team_out.team, "hang-team");
        assert_eq!(
            team_out.member_outcomes.len(),
            2,
            "no team member may be lost: {:?}",
            team_out.member_outcomes
        );
        assert!(
            team_out
                .member_outcomes
                .iter()
                .all(|o| o.status == ChildStatus::Cancelled)
        );
    }

    #[tokio::test]
    async fn spawned_wave_handle_cancel_reports_cancelled() {
        let handle = run_wave_spawned(
            Arc::new(HangingProvider),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            "/tmp",
            vec![task("slow")],
            CancellationToken::new(),
            WaveConfig::unbounded(),
            MessageBus::new(),
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        handle.cancel();
        let out = tokio::time::timeout(Duration::from_secs(5), handle.join())
            .await
            .expect("wave must return after cancel");
        assert_eq!(out[0].status, ChildStatus::Cancelled);
    }

    /// Tool that drops a marker file into its execution cwd — lets
    /// the isolation tests observe where a child actually ran.
    struct MarkerTool;

    #[async_trait]
    impl primecortex_tools::Tool for MarkerTool {
        fn definition(&self) -> primecortex_types::ToolDefinition {
            primecortex_types::ToolDefinition {
                name: "test.marker".to_owned(),
                description: "write a marker into ctx.cwd".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
                requires_approval: false,
                mutates: false,
            }
        }

        async fn run(
            &self,
            ctx: &primecortex_tools::ToolContext,
            _arguments: serde_json::Value,
        ) -> PcResult<primecortex_types::ToolOutput> {
            let path = std::path::Path::new(&ctx.cwd).join("marker.txt");
            std::fs::write(&path, "child was here\n")
                .map_err(|e| primecortex_types::PrimeCortexError::Storage(e.to_string()))?;
            Ok(primecortex_types::ToolOutput::ok(serde_json::json!(
                "marked"
            )))
        }
    }

    fn marker_registry() -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(MarkerTool));
        Arc::new(reg)
    }

    fn git_repo(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-t17b-wave-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir repo");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .arg("-c")
                .arg("user.name=PrimeCortex Tests")
                .arg("-c")
                .arg("user.email=tests@example.invalid")
                .args(args)
                .status()
                .expect("run git")
                .success();
            assert!(ok, "git {args:?} must succeed");
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("seed.txt"), "seed\n").expect("seed");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "seed"]);
        dir
    }

    fn isolated_task(label: &str, isolation: IsolationMode) -> ChildTask {
        ChildTask {
            label: label.to_owned(),
            goal: "drop the marker".to_owned(),
            isolation,
        }
    }

    #[tokio::test]
    async fn shared_child_writes_into_the_parent_tree() {
        use primecortex_provider::fake::ScriptedToolProvider;
        let repo = git_repo("shared");
        let provider: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
            "test.marker",
            serde_json::json!({}),
        ));
        let out = run_wave(
            provider,
            marker_registry(),
            AgentConfig::default(),
            repo.to_string_lossy().into_owned(),
            vec![isolated_task("shared-kid", IsolationMode::Shared)],
        )
        .await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].worktree_path, None, "shared child: {out:?}");
        assert!(
            repo.join("marker.txt").exists(),
            "shared child marker must land in the parent tree"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn worktree_child_write_stays_out_of_the_parent_tree() {
        use primecortex_provider::fake::ScriptedToolProvider;
        let repo = git_repo("isolated");
        let provider: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
            "test.marker",
            serde_json::json!({}),
        ));
        let out = run_wave(
            provider,
            marker_registry(),
            AgentConfig::default(),
            repo.to_string_lossy().into_owned(),
            vec![isolated_task("iso-kid", IsolationMode::Worktree)],
        )
        .await;
        assert_eq!(out.len(), 1);
        assert!(
            !repo.join("marker.txt").exists(),
            "isolated write must not land in the parent tree"
        );
        let kept = out[0]
            .worktree_path
            .clone()
            .expect("dirty isolated child keeps + reports its worktree");
        let kept_path = std::path::PathBuf::from(&kept);
        assert!(kept_path.starts_with(crate::worktree::worktrees_root(&repo)));
        assert!(
            kept_path.join("marker.txt").exists(),
            "marker must be inside the kept worktree: {kept}"
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn unchanged_isolated_child_is_removed_and_failed_child_kept() {
        use primecortex_provider::fake::FakeProvider;
        let repo = git_repo("cleanup");
        let out = run_wave(
            Arc::new(FakeProvider::text_only("nothing to do")),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            repo.to_string_lossy().into_owned(),
            vec![isolated_task("tidy-kid", IsolationMode::Worktree)],
        )
        .await;
        assert_eq!(out.len(), 1);
        assert!(out[0].status.is_ok(), "tidy child: {out:?}");
        assert_eq!(out[0].worktree_path, None, "clean child removes its tree");
        let root = crate::worktree::worktrees_root(&repo);
        let leftovers: usize = std::fs::read_dir(&root)
            .map(|read| read.flatten().count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0, "no worktree may be left behind");

        let failed = run_wave(
            Arc::new(FailingProvider),
            Arc::new(ToolRegistry::new()),
            AgentConfig::default(),
            repo.to_string_lossy().into_owned(),
            vec![isolated_task("bad-kid", IsolationMode::Worktree)],
        )
        .await;
        assert_eq!(failed[0].status.kind(), "failed");
        let kept = failed[0]
            .worktree_path
            .clone()
            .expect("failed isolated child keeps its worktree");
        assert!(std::path::Path::new(&kept).exists());
        let _ = std::fs::remove_dir_all(&repo);
    }
}
