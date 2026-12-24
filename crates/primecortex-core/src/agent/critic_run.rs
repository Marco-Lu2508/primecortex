//! The critic call at final-answer acceptance (W6 T45): one
//! fresh-context provider round, plus the revision probe the
//! turn loop continues with when the verdict is `issues`.

use primecortex_tools::ToolContext;
use primecortex_types::Message;
use tokio_util::sync::CancellationToken;

use super::critic::{
    CRITIC_SYSTEM_PROMPT, ChangedFile, DEFAULT_REVIEW_DIFF_TOKEN_BUDGET, MAX_REVIEW_ROUNDS,
    ReviewDecision, ReviewTrace, ReviewVerdict, TurnChangeFacts, build_critic_request,
    has_json_object, parse_critic_verdict, render_revision_note, review_decision,
};
use super::*;

/// Facts the trigger and the critic request are built from:
/// transcript-derived change facts plus the snapshot diffs.
pub(super) struct GatheredReview {
    pub facts: TurnChangeFacts,
    pub changed: Vec<ChangedFile>,
}

/// Gather change facts + diffs for the current turn. `created`
/// and snapshot-only paths (shell-made files) are filled in
/// from the diffs — the transcript alone cannot prove either.
pub(super) fn gather_review_facts(
    history: &[Message],
    snapshot: &critic_facts::TurnSnapshot,
) -> GatheredReview {
    let mut facts = critic_facts::turn_change_facts(history);
    let changed = snapshot.diffs();
    facts.fs_created = changed
        .iter()
        .filter(|f| f.created)
        .map(|f| f.path.clone())
        .collect();
    for file in &changed {
        if !facts.fs_changed.contains(&file.path) {
            facts.fs_changed.push(file.path.clone());
        }
    }
    GatheredReview { facts, changed }
}

/// Run the critic once. Returns the verdict and its trace
/// (tokens measured around the call). Provider errors and
/// cancellation accept the answer (`Ok`) — review never fails
/// or hangs a turn; both are recorded in the trace.
pub(super) async fn run_critic(
    agent: &Agent,
    ctx: &ToolContext,
    cancel: &CancellationToken,
    task: &str,
    facts: &GatheredReview,
    usage: &mut UsageAccounting,
) -> (ReviewVerdict, ReviewTrace) {
    let (messages, truncated) = build_critic_request(
        task,
        &facts.changed,
        &facts.facts.commands,
        &facts.facts.failed_steps,
        DEFAULT_REVIEW_DIFF_TOKEN_BUDGET,
    );
    // Fresh context by construction: ONLY the built request
    // (task + diffs + commands) — never the solver's history,
    // system prompt, or prose.
    let before = usage.usage();
    // (total, prompt, completion) spent by the critic call.
    let spent = |usage: &UsageAccounting| {
        let now = usage.usage();
        (
            now.total().saturating_sub(before.total()),
            now.prompt_tokens.saturating_sub(before.prompt_tokens),
            now.completion_tokens
                .saturating_sub(before.completion_tokens),
        )
    };
    let reply = match agent
        .collect_model_text(messages, ctx, cancel, CRITIC_SYSTEM_PROMPT, usage)
        .await
    {
        Ok(Some(text)) => text,
        Ok(None) => {
            let (tokens, prompt_tokens, completion_tokens) = spent(usage);
            return (
                ReviewVerdict::Ok,
                ReviewTrace {
                    verdict: "ok".to_owned(),
                    issues: Vec::new(),
                    tokens,
                    prompt_tokens,
                    completion_tokens,
                    truncated,
                    skipped_reason: "cancelled".to_owned(),
                },
            );
        }
        Err(e) => {
            eprintln!("primecortex: review critic failed, accepting answer: {e}");
            let (tokens, prompt_tokens, completion_tokens) = spent(usage);
            return (
                ReviewVerdict::Ok,
                ReviewTrace {
                    verdict: "ok".to_owned(),
                    issues: Vec::new(),
                    tokens,
                    prompt_tokens,
                    completion_tokens,
                    truncated,
                    skipped_reason: "provider_error".to_owned(),
                },
            );
        }
    };
    let verdict = parse_critic_verdict(&reply);
    if matches!(verdict, ReviewVerdict::Ok) && !has_json_object(&reply) {
        eprintln!("primecortex: review critic reply malformed, accepting answer");
    }
    let (tokens, prompt_tokens, completion_tokens) = spent(usage);
    let trace = match &verdict {
        ReviewVerdict::Ok => ReviewTrace {
            verdict: "ok".to_owned(),
            issues: Vec::new(),
            tokens,
            prompt_tokens,
            completion_tokens,
            truncated,
            skipped_reason: String::new(),
        },
        ReviewVerdict::Issues(issues) => ReviewTrace {
            verdict: "issues".to_owned(),
            issues: issues.clone(),
            tokens,
            prompt_tokens,
            completion_tokens,
            truncated,
            skipped_reason: String::new(),
        },
    };
    (verdict, trace)
}

/// Turn-scoped review state (W6 T45): the turn-start snapshot,
/// the last review trace, completed revision count and the
/// critic budget-hit flag, plus the fixed call context (cwd,
/// session, cancel token, task text) the critic needs.
pub(super) struct ReviewTurnState {
    pub snapshot: critic_facts::TurnSnapshot,
    pub trace: ReviewTrace,
    pub revisions: usize,
    pub budget_hit: bool,
    cwd: String,
    session_id: String,
    cancel: CancellationToken,
    task: String,
}

impl ReviewTurnState {
    /// Fresh state for one turn.
    pub(super) fn new(ctx: &ToolContext, cancel: &CancellationToken, task: &str) -> Self {
        Self {
            snapshot: critic_facts::TurnSnapshot::new(&ctx.cwd),
            trace: ReviewTrace::default(),
            revisions: 0,
            budget_hit: false,
            cwd: ctx.cwd.clone(),
            session_id: ctx.session_id.clone(),
            cancel: cancel.clone(),
            task: task.to_owned(),
        }
    }
}

/// Snapshot the turn-start content of every path a mutating
/// fs/git call in this batch may change (first sighting wins;
/// non-fs tools resolve to no paths). Called in Phase 1, before
/// any dispatch of the batch.
pub(super) fn note_review_baseline(
    snapshot: &mut critic_facts::TurnSnapshot,
    call: &primecortex_types::ToolCall,
) {
    for p in crate::checkpoint::affected_paths(&call.name, &call.arguments) {
        snapshot.note_path(&p);
    }
}

impl Agent {
    /// Review at final-answer acceptance (W6 T45 §2–4), called
    /// once per clean finish from the acceptance site (which
    /// guarantees a clean stop; the live cancel token is
    /// re-checked here). Returns `true` when findings were
    /// injected and the loop must run one more round. With
    /// `review_rounds = 1` one critic pass may trigger one
    /// revision and the post-revision acceptance never re-runs
    /// the critic (the `issues` trace is kept); `rounds = 2`
    /// allows a second critic→revision cycle. Critic tokens
    /// fold into `usage`/`folded` like Self-Refine sub-calls.
    pub(super) async fn review_at_acceptance(
        &self,
        history: &mut Vec<Message>,
        state: &mut ReviewTurnState,
        usage: &mut UsageAccounting,
        folded: &mut Usage,
    ) -> bool {
        if state.cancel.is_cancelled() || self.cfg.review == ReviewMode::Off {
            return false;
        }
        let rounds = self.cfg.review_rounds.clamp(1, MAX_REVIEW_ROUNDS);
        if state.revisions >= rounds && state.trace.verdict == "issues" {
            return false; // cycles exhausted: accept, keep the trace
        }
        let facts = gather_review_facts(history, &state.snapshot);
        match review_decision(
            self.cfg.review,
            &facts.facts,
            self.turn_verification(history),
            true,
            false,
        ) {
            ReviewDecision::Skip(reason) => {
                if state.revisions == 0 {
                    state.trace = ReviewTrace {
                        verdict: reason.to_owned(),
                        skipped_reason: reason.to_owned(),
                        ..ReviewTrace::default()
                    };
                }
                false
            }
            ReviewDecision::Run => {
                let ctx = ToolContext {
                    cwd: state.cwd.clone(),
                    session_id: state.session_id.clone(),
                };
                let task = state.task.clone();
                let cancel = state.cancel.clone();
                let (verdict, critic_trace) =
                    run_critic(self, &ctx, &cancel, &task, &facts, usage).await;
                if let Some(observer) = &self.observer {
                    observer.on_review_finished(&ReviewFacts {
                        verdict: critic_trace.verdict.clone(),
                        issues: critic_trace.issues.clone(),
                        tokens: critic_trace.tokens,
                        prompt_tokens: critic_trace.prompt_tokens,
                        completion_tokens: critic_trace.completion_tokens,
                        truncated: critic_trace.truncated,
                        skipped_reason: critic_trace.skipped_reason.clone(),
                    });
                }
                let hit = self.record_turn_usage(&usage.usage(), folded);
                state.budget_hit |= hit;
                state.trace = critic_trace;
                match verdict {
                    ReviewVerdict::Ok => false,
                    ReviewVerdict::Issues(issues) => {
                        if hit || state.revisions >= rounds {
                            false
                        } else {
                            state.revisions += 1;
                            history.push(Message::system(render_revision_note(&issues)));
                            true
                        }
                    }
                }
            }
        }
    }
}
