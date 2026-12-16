//! The critic call at final-answer acceptance (W6 T45): one
//! fresh-context provider round, plus the revision probe the
//! turn loop continues with when the verdict is `issues`.

use primecortex_tools::ToolContext;
use primecortex_types::Message;
use tokio_util::sync::CancellationToken;

use super::critic::{
    ChangedFile, DEFAULT_REVIEW_DIFF_TOKEN_BUDGET, ReviewDecision, ReviewTrace, ReviewVerdict,
    TurnChangeFacts, build_critic_request, has_json_object, parse_critic_verdict,
    render_revision_note, review_decision, CRITIC_SYSTEM_PROMPT, MAX_REVIEW_ROUNDS,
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
        DEFAULT_REVIEW_DIFF_TOKEN_BUDGET,
    );
    // Fresh context by construction: ONLY the built request
    // (task + diffs + commands) — never the solver's history,
    // system prompt, or prose.
    let before = usage.usage().total();
    let spent = |usage: &UsageAccounting| usage.usage().total().saturating_sub(before);
    let reply = match agent
        .collect_model_text(messages, ctx, cancel, CRITIC_SYSTEM_PROMPT, usage)
        .await
    {
        Ok(Some(text)) => text,
        Ok(None) => {
            return (
                ReviewVerdict::Ok,
                ReviewTrace {
                    verdict: "ok".to_owned(),
                    issues: Vec::new(),
                    tokens: spent(usage),
                    truncated,
                    skipped_reason: "cancelled".to_owned(),
                },
            );
        }
        Err(e) => {
            eprintln!("primecortex: review critic failed, accepting answer: {e}");
            return (
                ReviewVerdict::Ok,
                ReviewTrace {
                    verdict: "ok".to_owned(),
                    issues: Vec::new(),
                    tokens: spent(usage),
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
    let trace = match &verdict {
        ReviewVerdict::Ok => ReviewTrace {
            verdict: "ok".to_owned(),
            issues: Vec::new(),
            tokens: spent(usage),
            truncated,
            skipped_reason: String::new(),
        },
        ReviewVerdict::Issues(issues) => ReviewTrace {
            verdict: "issues".to_owned(),
            issues: issues.clone(),
            tokens: spent(usage),
            truncated,
            skipped_reason: String::new(),
        },
    };
    (verdict, trace)
}

/// What the acceptance hook in `turn.rs` should do next.
pub(super) enum ReviewStep {
    /// Accept the current answer with this trace; the bool is a
    /// budget hit during a critic call (the turn reports
    /// `budget_exhausted`, never a revision).
    Accept(ReviewTrace, bool),
    /// Findings were injected into history: run one more agent
    /// round (the loop's `continue`).
    Revise,
}

/// The review decision + critic rounds at final-answer
/// acceptance (W6 T45 §2–4). `history` is mutated only on
/// `Revise` (the system-style findings note). Critic tokens fold
/// into `usage`/`folded` exactly like Self-Refine sub-calls.
#[allow(clippy::too_many_arguments)]
pub(super) async fn review_step(
    agent: &Agent,
    history: &mut Vec<Message>,
    ctx: &ToolContext,
    cancel: &CancellationToken,
    task: &str,
    snapshot: &critic_facts::TurnSnapshot,
    usage: &mut UsageAccounting,
    folded: &mut Usage,
) -> ReviewStep {
    let facts = gather_review_facts(history, snapshot);
    let evidence = agent.turn_verification(history);
    match review_decision(agent.cfg.review, &facts.facts, evidence, true, false) {
        ReviewDecision::Skip(reason) => {
            return ReviewStep::Accept(
                ReviewTrace {
                    verdict: reason.to_owned(),
                    skipped_reason: reason.to_owned(),
                    ..ReviewTrace::default()
                },
                false,
            );
        }
        ReviewDecision::Run => {}
    }
    let rounds = agent.cfg.review_rounds.clamp(1, MAX_REVIEW_ROUNDS);
    let mut done = 0usize;
    loop {
        let (verdict, trace) = run_critic(agent, ctx, cancel, task, &facts, usage).await;
        done += 1;
        if let Some(observer) = &agent.observer {
            observer.on_review_finished(&ReviewFacts {
                verdict: trace.verdict.clone(),
                issues: trace.issues.len(),
                tokens: trace.tokens,
                truncated: trace.truncated,
            });
        }
        let budget_hit = agent.record_turn_usage(&usage.usage(), folded);
        match verdict {
            ReviewVerdict::Ok => return ReviewStep::Accept(trace, budget_hit),
            ReviewVerdict::Issues(issues) => {
                if budget_hit || done >= rounds {
                    return ReviewStep::Accept(trace, budget_hit);
                }
                history.push(Message::system(render_revision_note(&issues)));
                return ReviewStep::Revise;
            }
        }
    }
}

/// Acceptance entry point for the turn loop: `Some(trace)` =
/// accept with this trace (a budget hit folds into
/// `budget_hit`); `None` = findings injected, run another round.
#[allow(clippy::too_many_arguments)]
pub(super) async fn review_at_acceptance(
    agent: &Agent,
    history: &mut Vec<Message>,
    ctx: &ToolContext,
    cancel: &CancellationToken,
    task: &str,
    snapshot: &critic_facts::TurnSnapshot,
    usage: &mut UsageAccounting,
    folded: &mut Usage,
    budget_hit: &mut bool,
) -> Option<ReviewTrace> {
    match review_step(agent, history, ctx, cancel, task, snapshot, usage, folded).await {
        ReviewStep::Accept(trace, hit) => {
            *budget_hit |= hit;
            Some(trace)
        }
        ReviewStep::Revise => None,
    }
}
