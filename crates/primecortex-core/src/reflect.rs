//! Episodic reflection buffer + reflector (Reflexion, arXiv:2303.11366;
//! Generative-Agents periodic reflection, Park et al.).
//!
//! - [`crate::session_store::SessionStore`] persists reflections in its
//!   `reflections` table
//!   `reflections` table (`session_id, trigger, text, evidence_ids,
//!   created_at`). Evidence ids cite the memory entries (or message
//!   indices) the reflection draws on.
//! - [`Reflector`] runs after a turn with a known outcome
//!   (`success`/`failure` from [`TurnSignal`]): it asks the Reviewer
//!   provider to write a short verbal reflection and stores it. The
//!   next turns inject recent reflections into the system prompt
//!   (token-capped, [`render_reflections`]).
//! - **Generative-agents trigger**: [`importance_sum_recent`] sums the
//!   importance of the newest N memory entries; when the sum crosses
//!   [`REFLECTION_IMPORTANCE_THRESHOLD`], a reflection over those
//!   entries is due (`memory reflect` CLI + library path). Importance
//!   is rated by the reflector at creation or by heuristic
//!   (failures high, successes medium — see `MemoryEntry`).
//!
//! Honest split: the *prompting* of the reflector is model-assisted
//! (free text from the configured Reviewer); the *triggering*
//! (outcome signal, importance sum, caps) is deterministic code.

use primecortex_types::{Message, PrimeCortexError, Result};
use std::sync::Arc;

/// Default importance-sum threshold for periodic reflection
/// (Generative Agents use ~150 cumulative importance points).
pub const REFLECTION_IMPORTANCE_THRESHOLD: i32 = 100;
/// Max reflections injected into one system prompt.
pub const MAX_REFLECTIONS_IN_PROMPT: usize = 3;
/// Char cap for the injected reflection block.
pub const MAX_REFLECTION_CHARS: usize = 4_000;

/// What triggered a reflection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReflectionTrigger {
    /// After a turn with a known outcome.
    TurnOutcome {
        /// `success` or `failure`.
        outcome: &'static str,
    },
    /// Importance sum over recent memories crossed the threshold.
    ImportanceSum {
        /// The summed importance that fired.
        sum: i32,
        /// How many newest entries were summed.
        window: usize,
    },
    /// Explicitly requested (`memory reflect` / `reflect` CLI).
    Manual,
    /// ACE reflector distilled lessons into the playbook.
    PlaybookDistill,
}

impl ReflectionTrigger {
    /// Full trigger context as JSON (outcome / sum / window), so the
    /// read path can restore the trigger losslessly instead of only
    /// the label. Stored in the `evidence_json`-adjacent `trigger_json`
    /// column (additive).
    #[must_use]
    pub fn to_json(&self) -> String {
        match self {
            Self::TurnOutcome { outcome } => {
                serde_json::json!({ "kind": "turn_outcome", "outcome": outcome }).to_string()
            }
            Self::ImportanceSum { sum, window } => {
                serde_json::json!({ "kind": "importance_sum", "sum": sum, "window": window })
                    .to_string()
            }
            Self::Manual => serde_json::json!({ "kind": "manual" }).to_string(),
            Self::PlaybookDistill => serde_json::json!({ "kind": "playbook_distill" }).to_string(),
        }
    }

    /// Restore from [`ReflectionTrigger::to_json`] output; falls back
    /// to the label-only parse for legacy rows.
    #[must_use]
    pub fn from_json(json: &str, label: &str) -> Self {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(json) {
            return match v.get("kind").and_then(|k| k.as_str()) {
                Some("turn_outcome") => Self::TurnOutcome {
                    outcome: match v.get("outcome").and_then(|o| o.as_str()) {
                        Some("success") => "success",
                        Some("neutral") => "neutral",
                        _ => "failure",
                    },
                },
                Some("importance_sum") => Self::ImportanceSum {
                    sum: v.get("sum").and_then(|s| s.as_i64()).unwrap_or(0) as i32,
                    window: v.get("window").and_then(|s| s.as_u64()).unwrap_or(0) as usize,
                },
                Some("playbook_distill") => Self::PlaybookDistill,
                Some("manual") => Self::Manual,
                _ => Self::from_label(label),
            };
        }
        Self::from_label(label)
    }

    /// Label-only restore (legacy rows written before `trigger_json`).
    #[must_use]
    pub fn from_label(label: &str) -> Self {
        match label {
            "turn_outcome" => Self::TurnOutcome { outcome: "failure" },
            "importance_sum" => Self::ImportanceSum { sum: 0, window: 0 },
            "playbook_distill" => Self::PlaybookDistill,
            _ => Self::Manual,
        }
    }

    /// Stable storage label.
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::TurnOutcome { .. } => "turn_outcome",
            Self::ImportanceSum { .. } => "importance_sum",
            Self::Manual => "manual",
            Self::PlaybookDistill => "playbook_distill",
        }
    }
}

/// One persisted reflection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reflection {
    /// Owning session id (string form; empty = global buffer).
    pub session_id: String,
    /// What triggered it.
    pub trigger: ReflectionTrigger,
    /// Verbal reflection text.
    pub text: String,
    /// Evidence ids (memory entry ids / message refs) it cites.
    pub evidence_ids: Vec<String>,
    /// Unix seconds of creation.
    pub created_at: i64,
}

/// Outcome signal for one finished turn (from eval/truth signal in
/// `AgentConfig::outcome_signal` callers, or explicit marking).
///
/// Success is deliberately hard to earn (Neon crosscheck): a turn is
/// `success` ONLY when it finished cleanly, saw no tool error, and
/// has positive evidence of substance — at least one executed tool
/// call or an explicit outcome signal. A clean text-only turn (the
/// normal chat case) is `neutral`: neither a success to pool nor a
/// failure to learn from — and it triggers NO reflection. Everything
/// not-clean (truncation, quiet stop, loop guard, steps exhausted,
/// cancelled) is `failure`.
pub fn turn_outcome_label(
    finished_cleanly: bool,
    cancelled: bool,
    steps_exhausted: bool,
    tool_errors: bool,
    tools_executed: usize,
    explicit_outcome: Option<bool>,
) -> &'static str {
    if cancelled || steps_exhausted {
        return "failure";
    }
    if explicit_outcome == Some(false) {
        return "failure";
    }
    if tool_errors {
        // Tool errors saw the turn fail partially: a clean finish
        // with tool errors is evidence-poor (neutral, but it DOES
        // trigger reflection via `reflection_needed`); a non-clean
        // finish is a plain failure.
        return if finished_cleanly {
            "neutral"
        } else {
            "failure"
        };
    }
    if finished_cleanly && (tools_executed > 0 || explicit_outcome == Some(true)) {
        "success"
    } else if finished_cleanly {
        "neutral"
    } else {
        "failure"
    }
}

/// Everything the post-turn learning path needs to know about one
/// finished turn: the honest outcome classification and whether a
/// reflection is due at all. Built by the agent loop at each turn
/// exit (clean finish, loop-guard abort, step exhaustion).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnSignal {
    /// Model stopped cleanly (canonical `stop` seen via `Done`).
    pub finished_cleanly: bool,
    /// Caller cancelled the turn (learning is skipped entirely).
    pub cancelled: bool,
    /// Turn ended by exhausting the step budget.
    pub steps_exhausted: bool,
    /// At least one tool result in this turn was an error (denied,
    /// blocked, malformed, nudged, or a failed dispatch).
    pub tool_errors: bool,
    /// Number of tools actually executed this turn (`tools_run` len).
    pub tools_executed: usize,
    /// Turn aborted by the loop guard.
    pub loop_guard_stopped: bool,
    /// Turn ended empty with nothing executed (quiet stop).
    pub quiet_stop: bool,
    /// Explicit caller outcome signal (`Some(true)` = verified
    /// success evidence, `Some(false)` = verified failure).
    pub explicit_outcome: Option<bool>,
    /// The user's message opening this turn was a correction
    /// (see [`is_user_correction`]): a real signal that the previous
    /// approach failed, counted as a reflection trigger for this
    /// turn's learning pass (its transcript tail includes the
    /// correction, so the reflection can still name the bad move).
    pub user_correction: bool,
}

impl TurnSignal {
    /// `success` / `neutral` / `failure` for this turn.
    #[must_use]
    pub fn label(&self) -> &'static str {
        turn_outcome_label(
            self.finished_cleanly,
            self.cancelled,
            self.steps_exhausted,
            self.tool_errors,
            self.tools_executed,
            self.explicit_outcome,
        )
    }
}

/// Whether a post-turn reflection is due for this signal. Reflection
/// is an expensive Reviewer call and fires ONLY on real signal: a
/// failure outcome, any tool error, a loop-guard abort, a quiet
/// stop, or a user correction at turn start. A normal clean turn
/// (even a `success` with executed tools) triggers NO reflector
/// call — success is recorded (ExpeL pool / playbook counters) but
/// not narrated.
#[must_use]
pub fn reflection_needed(signal: &TurnSignal) -> bool {
    signal.label() == "failure"
        || signal.tool_errors
        || signal.loop_guard_stopped
        || signal.quiet_stop
        || signal.user_correction
}

/// Whether a user message OPENS with a correction marker (`nein`,
/// `falsch`, `stop`, `wrong`, `no`, `nicht so` — case-insensitive,
/// leading punctuation/whitespace ignored). Such a message means
/// the previous approach failed: the agent counts it as a
/// reflection trigger for the (still to be written) reflection of
/// the turn it opens, whose transcript tail contains the corrected
/// exchange. Keep this token list small and explicit — over-firing
/// here costs a Reviewer call per turn.
#[must_use]
pub fn is_user_correction(text: &str) -> bool {
    let normalized = text
        .trim_start()
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    if let Some(rest) = normalized.strip_prefix("nicht so") {
        // Word boundary after the two-word marker.
        return rest.is_empty() || rest.starts_with(|c: char| !c.is_alphanumeric());
    }
    let first = normalized
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or_default();
    matches!(first, "nein" | "falsch" | "stop" | "wrong" | "no")
}

/// Sum of effective importance over the newest `window` entries.
/// The Generative-Agents reflection trigger input.
#[must_use]
pub fn importance_sum_recent(entries: &[primecortex_types::MemoryEntry], window: usize) -> i32 {
    let mut sorted: Vec<i32> = entries.iter().map(|e| e.effective_importance()).collect();
    // Entries arrive newest-first from the store; take the window as-is
    // (callers pass store order). Sum without re-sorting by importance.
    sorted.truncate(window);
    sorted.iter().sum()
}

/// Whether a periodic reflection is due for `entries`
/// (importance sum over the newest `window` crosses `threshold`).
#[must_use]
pub fn reflection_due(
    entries: &[primecortex_types::MemoryEntry],
    window: usize,
    threshold: i32,
) -> Option<(i32, usize)> {
    let sum = importance_sum_recent(entries, window);
    if sum >= threshold && threshold > 0 {
        Some((sum, window.min(entries.len())))
    } else {
        None
    }
}

/// Render recent reflections as a prompt section (newest last,
/// capped at [`MAX_REFLECTION_CHARS`]; the agent injects it into the
/// transient dynamic user suffix, not the stable system prompt).
/// Empty input → empty string.
#[must_use]
pub fn render_reflections(reflections: &[Reflection]) -> String {
    if reflections.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n## Reflections from earlier turns\n");
    let take = reflections.len().min(MAX_REFLECTIONS_IN_PROMPT);
    for reflection in &reflections[reflections.len() - take..] {
        out.push_str(&format!(
            "- [{}] {}\n",
            reflection.trigger.label(),
            reflection.text
        ));
        if out.len() >= MAX_REFLECTION_CHARS {
            break;
        }
    }
    if out.len() > MAX_REFLECTION_CHARS {
        out.truncate(MAX_REFLECTION_CHARS);
    }
    out
}

/// The reflector: writes verbal reflections via a provider and
/// persists them. Provider failure falls back to a deterministic
/// template (honest: labelled as such in the text).
pub struct Reflector {
    provider: Arc<dyn primecortex_provider::Provider>,
    /// Reasoning effort for Reviewer calls. Empty (the default) =
    /// provider default — deliberately NOT a hardcoded `max`:
    /// reflection is a cheap narrating call and must not burn the
    /// main turn's reasoning budget. Callers pass their configured
    /// Reviewer effort via [`Reflector::with_reasoning_effort`].
    reasoning_effort: String,
}

impl Reflector {
    /// Build from a resolved provider (the CLI resolves the Reviewer
    /// role through routing; tests inject a fake).
    #[must_use]
    pub fn new(provider: Arc<dyn primecortex_provider::Provider>) -> Self {
        Self {
            provider,
            reasoning_effort: String::new(),
        }
    }

    /// Set the reasoning effort sent on Reviewer calls (empty =
    /// provider default). Returns `self` for chaining.
    #[must_use]
    pub fn with_reasoning_effort(mut self, reasoning_effort: impl Into<String>) -> Self {
        self.reasoning_effort = reasoning_effort.into();
        self
    }

    /// Reflect on one finished turn: prompt the provider with the
    /// turn's transcript tail + outcome, store the result.
    pub async fn reflect_on_turn(
        &self,
        store: &crate::session_store::SessionStore,
        session_id: &str,
        outcome: &str,
        history: &[Message],
        evidence_ids: Vec<String>,
    ) -> Result<Reflection> {
        let tail = render_tail(history, 6);
        let req = primecortex_provider::CompletionRequest {
            system: "You write short episodic reflections (Reflexion style). \
                     In at most 3 sentences, name what worked, what failed, \
                     and the concrete adjustment for next time. Output only \
                     the reflection text."
                .to_owned(),
            messages: vec![Message::user(format!(
                "Outcome: {outcome}\nTranscript tail:\n{tail}"
            ))],
            tools: Vec::new(),
            reasoning_effort: self.reasoning_effort.clone(),
            max_tokens: None,
            response_format: None,
        };
        let text = match self.provider.stream(req).await {
            Ok(mut stream) => {
                use futures::StreamExt as _;
                let mut acc = String::new();
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => acc.push_str(&t),
                        Ok(_) => {}
                        Err(_) => {
                            acc.clear();
                            break;
                        }
                    }
                }
                acc
            }
            Err(_) => String::new(),
        };
        let text = if text.trim().is_empty() {
            format!(
                "[heuristic reflection] turn outcome={outcome}; review the transcript tail \
                 and avoid repeating the failing move."
            )
        } else {
            text.trim().chars().take(2_000).collect()
        };
        let reflection = Reflection {
            session_id: session_id.to_owned(),
            trigger: ReflectionTrigger::TurnOutcome {
                outcome: match outcome {
                    "success" => "success",
                    "neutral" => "neutral",
                    _ => "failure",
                },
            },
            text,
            evidence_ids,
            created_at: chrono::Utc::now().timestamp(),
        };
        store.add_reflection(&reflection)?;
        Ok(reflection)
    }

    /// Reflect over recent memories when the importance trigger fires
    /// (or unconditionally for `manual`). Returns the reflection when
    /// one was written.
    pub async fn reflect_on_memories(
        &self,
        store: &crate::session_store::SessionStore,
        memory: &primecortex_memory::MemoryStore,
        session_id: &str,
        trigger: ReflectionTrigger,
        window: usize,
    ) -> Result<Option<Reflection>> {
        let recent = memory.recent_entries(window)?;
        if recent.is_empty() {
            return Ok(None);
        }
        let mut body = String::new();
        let mut evidence = Vec::new();
        for entry in &recent {
            body.push_str(&format!(
                "- (importance {}) {}\n",
                entry.effective_importance(),
                entry.text
            ));
            evidence.push(entry.id.to_string());
        }
        let req = primecortex_provider::CompletionRequest {
            system: "You write short episodic reflections (Generative Agents style) over \
                     recent memories. Name the 2-3 most important patterns and what to \
                     do differently. Output only the reflection text."
                .to_owned(),
            messages: vec![Message::user(format!("Recent memories:\n{body}"))],
            tools: Vec::new(),
            reasoning_effort: self.reasoning_effort.clone(),
            max_tokens: None,
            response_format: None,
        };
        let text = match self.provider.stream(req).await {
            Ok(mut stream) => {
                use futures::StreamExt as _;
                let mut acc = String::new();
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => acc.push_str(&t),
                        Ok(_) => {}
                        Err(_) => {
                            acc.clear();
                            break;
                        }
                    }
                }
                acc
            }
            Err(_) => String::new(),
        };
        let text = if text.trim().is_empty() {
            let label = trigger.label();
            format!(
                "[heuristic reflection:{label}] reviewed {} recent memories; highest-importance entries should shape the next turns.",
                recent.len()
            )
        } else {
            text.trim().chars().take(2_000).collect()
        };
        let reflection = Reflection {
            session_id: session_id.to_owned(),
            trigger,
            text,
            evidence_ids: evidence,
            created_at: chrono::Utc::now().timestamp(),
        };
        store.add_reflection(&reflection)?;
        Ok(Some(reflection))
    }
}

fn render_tail(history: &[Message], max_messages: usize) -> String {
    let start = history.len().saturating_sub(max_messages);
    let mut out = String::new();
    for message in &history[start..] {
        let role = match message.role {
            primecortex_types::Role::User => "user",
            primecortex_types::Role::Assistant => "assistant",
            primecortex_types::Role::System => "system",
            primecortex_types::Role::Tool => "tool",
        };
        let text: String = message.plain_text().chars().take(500).collect();
        if !text.is_empty() {
            out.push_str(&format!("[{role}] {text}\n"));
        }
    }
    out
}

///-injection helper on the session store (kept here so the SQL lives
/// next to the reflection semantics; delegates to `SessionStore`).
pub fn recent_reflections_for_prompt(
    store: &crate::session_store::SessionStore,
    session_id: &str,
) -> Result<Vec<Reflection>> {
    store.list_reflections(session_id, MAX_REFLECTIONS_IN_PROMPT * 2)
}

/// Error helper mirroring the crate taxonomy (no unwrap in library code).
pub fn reflection_error(message: impl Into<String>) -> PrimeCortexError {
    PrimeCortexError::Storage(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_types::{MemoryEntry, MemoryKind};

    #[tokio::test]
    async fn fake_reflector_writes_text_and_next_turn_sees_it() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let session = primecortex_types::Session::new_draft("fake", "fake-model", "/tmp");
        store.save(&session, &[Message::user("hi")]).expect("save");
        let reflector = Reflector::new(Arc::new(FakeProvider::text_only(
            "Reproduce races before patching; blind fixes failed twice.",
        )));
        let history = vec![
            Message::user("fix the flaky test"),
            Message {
                role: primecortex_types::Role::Assistant,
                content: vec![primecortex_types::ContentPart::Text {
                    text: "patched blindly".to_owned(),
                }],
            },
        ];
        let reflection = reflector
            .reflect_on_turn(
                &store,
                &session.id.to_string(),
                "failure",
                &history,
                vec!["mem-1".to_owned()],
            )
            .await
            .expect("reflect");
        assert!(
            reflection.text.contains("Reproduce races"),
            "{}",
            reflection.text
        );
        assert_eq!(reflection.evidence_ids, vec!["mem-1".to_owned()]);

        let listed = store
            .list_reflections(&session.id.to_string(), 10)
            .expect("list");
        assert_eq!(listed.len(), 1);
        let section = render_reflections(&listed);
        assert!(section.contains("Reproduce races"), "{section}");
        assert!(section.contains("turn_outcome"), "{section}");
    }

    #[test]
    fn importance_threshold_triggers_reflection_with_evidence() {
        let mut entries = Vec::new();
        for i in 0..12 {
            let mut e = MemoryEntry::new(MemoryKind::Lesson, format!("lesson {i}"));
            e.importance = Some(9);
            e.last_used_at = 1_700_000_000 - i;
            entries.push(e);
        }
        // 12 * 9 = 108 >= 100 over a window of 12.
        let due = reflection_due(&entries, 12, REFLECTION_IMPORTANCE_THRESHOLD);
        assert_eq!(due, Some((108, 12)));
        assert_eq!(importance_sum_recent(&entries, 12), 108);
        // Below threshold: no reflection due.
        assert_eq!(
            reflection_due(&entries, 5, REFLECTION_IMPORTANCE_THRESHOLD),
            None
        );
    }

    #[tokio::test]
    async fn memory_reflection_cites_evidence_ids() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let memory = primecortex_memory::MemoryStore::in_memory().expect("memory");
        let mut e = MemoryEntry::new(MemoryKind::Lesson, "always run clippy first");
        e.importance = Some(9);
        let kept = memory.upsert(&e).expect("upsert");
        let reflector = Reflector::new(Arc::new(FakeProvider::text_only(
            "Clippy-first is the dominant pattern; keep it.",
        )));
        let reflection = reflector
            .reflect_on_memories(
                &store,
                &memory,
                "s-mem",
                ReflectionTrigger::ImportanceSum {
                    sum: 108,
                    window: 12,
                },
                12,
            )
            .await
            .expect("reflect")
            .expect("some reflection");
        assert_eq!(reflection.evidence_ids, vec![kept]);
        assert!(
            reflection.text.contains("Clippy-first"),
            "{}",
            reflection.text
        );
    }
    #[test]
    fn trigger_json_round_trips_losslessly() {
        let outcome = ReflectionTrigger::TurnOutcome { outcome: "success" };
        assert_eq!(
            ReflectionTrigger::from_json(&outcome.to_json(), outcome.label()),
            outcome
        );
        let neutral = ReflectionTrigger::TurnOutcome { outcome: "neutral" };
        assert_eq!(
            ReflectionTrigger::from_json(&neutral.to_json(), neutral.label()),
            neutral
        );
        let sum = ReflectionTrigger::ImportanceSum {
            sum: 108,
            window: 12,
        };
        assert_eq!(
            ReflectionTrigger::from_json(&sum.to_json(), sum.label()),
            sum
        );
        // Legacy rows (no JSON) fall back to the label parse.
        assert_eq!(
            ReflectionTrigger::from_json("{}", "importance_sum"),
            ReflectionTrigger::ImportanceSum { sum: 0, window: 0 }
        );
        assert_eq!(
            ReflectionTrigger::from_label("manual"),
            ReflectionTrigger::Manual
        );
    }

    #[test]
    fn outcome_label_success_needs_evidence_neutral_is_default_clean() {
        // Clean text-only turn: no executed tool, no explicit signal.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 0, None),
            "neutral"
        );
        // Clean + executed tool -> success.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 2, None),
            "success"
        );
        // Clean + explicit signal -> success without tools.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 0, Some(true)),
            "success"
        );
        // Explicit failure signal wins over everything clean.
        assert_eq!(
            turn_outcome_label(true, false, false, false, 3, Some(false)),
            "failure"
        );
        // Tool errors block success even with executed tools.
        assert_eq!(
            turn_outcome_label(true, false, false, true, 3, Some(true)),
            "neutral"
        );
        // Not clean / cancelled / exhausted -> failure.
        assert_eq!(
            turn_outcome_label(false, false, false, false, 5, Some(true)),
            "failure"
        );
        assert_eq!(
            turn_outcome_label(true, true, false, false, 5, Some(true)),
            "failure"
        );
        assert_eq!(
            turn_outcome_label(true, false, true, false, 5, None),
            "failure"
        );
    }

    #[test]
    fn reflection_needed_only_on_real_signal() {
        let clean_text = TurnSignal {
            finished_cleanly: true,
            ..Default::default()
        };
        assert!(!reflection_needed(&clean_text), "normal chat: no reflect");
        let clean_tool_success = TurnSignal {
            finished_cleanly: true,
            tools_executed: 2,
            ..Default::default()
        };
        assert_eq!(clean_tool_success.label(), "success");
        assert!(
            !reflection_needed(&clean_tool_success),
            "success is recorded, not narrated"
        );
        let tool_error = TurnSignal {
            finished_cleanly: true,
            tool_errors: true,
            tools_executed: 1,
            ..Default::default()
        };
        assert!(reflection_needed(&tool_error));
        let quiet = TurnSignal {
            quiet_stop: true,
            ..Default::default()
        };
        assert!(reflection_needed(&quiet));
        let loop_guard = TurnSignal {
            loop_guard_stopped: true,
            ..Default::default()
        };
        assert!(reflection_needed(&loop_guard));
        let correction = TurnSignal {
            finished_cleanly: true,
            tools_executed: 1,
            user_correction: true,
            ..Default::default()
        };
        assert!(
            reflection_needed(&correction),
            "user correction is a signal even on a success turn"
        );
        let failure = TurnSignal::default();
        assert_eq!(failure.label(), "failure");
        assert!(reflection_needed(&failure));
    }

    #[test]
    fn user_correction_prefix_detection() {
        for yes in [
            "nein, so nicht",
            "Falsch gemacht",
            "stop that",
            "wrong approach",
            "no, use the other file",
            "nicht so, bitte anders",
            "  Nein!",
        ] {
            assert!(is_user_correction(yes), "{yes}");
        }
        for no in [
            "fix the parser",
            "nobody panic",    // "no" must be a whole first word
            "nichtsdestotroh", // "nicht so" needs its word boundary
            "stopover in Berlin",
            "",
        ] {
            assert!(!is_user_correction(no), "{no}");
        }
    }

    /// Provider that records the reasoning effort of its request.
    struct EffortCapture(std::sync::Mutex<Vec<String>>);
    #[async_trait::async_trait]
    impl primecortex_provider::Provider for EffortCapture {
        fn slug(&self) -> &str {
            "effort-cap"
        }
        fn default_model(&self) -> &str {
            "effort-model"
        }
        async fn stream(
            &self,
            req: primecortex_provider::CompletionRequest,
        ) -> primecortex_types::Result<
            std::pin::Pin<
                Box<
                    dyn futures::Stream<
                            Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                        > + Send,
                >,
            >,
        > {
            self.0
                .lock()
                .expect("lock")
                .push(req.reasoning_effort.clone());
            Ok(Box::pin(futures::stream::iter(vec![Ok(
                primecortex_provider::ProviderEvent::TextDelta("drei Saetze.".to_owned()),
            )])))
        }
    }

    #[tokio::test]
    async fn reflector_effort_defaults_empty_not_max() {
        let store = crate::session_store::SessionStore::in_memory().expect("store");
        let history = vec![Message::user("hi")];
        let cap = Arc::new(EffortCapture(std::sync::Mutex::new(Vec::new())));
        let reflector = Reflector::new(cap.clone());
        let _ = reflector
            .reflect_on_turn(&store, "s", "failure", &history, Vec::new())
            .await
            .expect("reflect");
        let reflector = Reflector::new(cap.clone()).with_reasoning_effort("low".to_owned());
        let _ = reflector
            .reflect_on_turn(&store, "s", "failure", &history, Vec::new())
            .await
            .expect("reflect");
        let seen = cap.0.lock().expect("lock").clone();
        assert_eq!(seen, vec![String::new(), "low".to_owned()]);
    }
}
