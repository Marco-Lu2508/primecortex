//! T55 side-call budget policy: reasoning models burn small
//! `max_tokens` caps entirely on reasoning tokens, leaving
//! empty visible text. Every side call (reflection, distill,
//! compaction, profile, titles, auto-review…) therefore uses
//! one floor (`4096` default, `PRIMECORTEX_SIDE_CALL_MAX_TOKENS`
//! override), `reasoning_effort = "low"` where supported, and
//! ONE empty-output retry at 2× (cap `16384`) when the first
//! reply is empty at/near the cap or finished on length.

use std::sync::Arc;

use crate::{CompletionRequest, Provider, ProviderEvent};

/// Hard floor for side-call output budgets (tokens).
pub const SIDE_CALL_FLOOR: u32 = 4096;
/// Retry budget ceiling (tokens).
pub const SIDE_CALL_RETRY_CAP: u32 = 16384;

/// Configured side-call budget: env override
/// `PRIMECORTEX_SIDE_CALL_MAX_TOKENS` (positive integer), else
/// the floor. Never returns 0 (a 0 cap empties every reply).
#[must_use]
pub fn side_call_budget() -> u32 {
    match std::env::var("PRIMECORTEX_SIDE_CALL_MAX_TOKENS") {
        Ok(v) => v
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| *n >= 256)
            .unwrap_or(SIDE_CALL_FLOOR),
        Err(_) => SIDE_CALL_FLOOR,
    }
}

/// Effective budget for one purpose: the policy floor (callers
/// pass their old soft target only via prompt wording, never as
/// the hard cap).
#[must_use]
pub fn side_call_budget_for(_purpose: &str) -> u32 {
    side_call_budget()
}

/// Result of one side-call attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideCallOutcome {
    /// Visible text accumulated (may be empty).
    pub text: String,
    /// Provider-reported completion tokens of the LAST attempt.
    pub completion_tokens: u32,
    /// Provider-reported prompt tokens of the last attempt.
    pub prompt_tokens: u32,
    /// Budget of the last attempt.
    pub max_tokens: u32,
    /// Whether a retry happened.
    pub retried: bool,
}

/// Whether completion was exhausted by reasoning: no visible
/// text AND (finish = length OR completion >= 90% of cap).
fn exhausted(text: &str, completion: u32, cap: u32, finish_length: bool) -> bool {
    text.trim().is_empty() && (finish_length || (cap > 0 && completion * 10 >= cap * 9))
}

/// Run one side call with the T55 policy: first attempt at the
/// configured budget; on empty-at-cap output, ONE retry at 2×
/// (cap 16384) with a `side_call_budget_exhausted` stderr event.
/// Provider errors yield today's behaviour per call site: the
/// caller sees empty text (callers already treat that as
/// "nothing persisted / escalate").
pub async fn run_side_call(
    provider: &Arc<dyn Provider>,
    mut req: CompletionRequest,
    purpose: &str,
) -> SideCallOutcome {
    let budget = side_call_budget_for(purpose);
    req.max_tokens = Some(budget);
    if req.reasoning_effort.is_empty() {
        req.reasoning_effort = "low".to_owned();
    }
    let attempt = collect(provider, req.clone()).await;
    let cap = budget;
    if !exhausted(
        &attempt.text,
        attempt.completion,
        cap,
        attempt.finish_length,
    ) {
        return SideCallOutcome {
            text: attempt.text,
            completion_tokens: attempt.completion,
            prompt_tokens: attempt.prompt,
            max_tokens: cap,
            retried: false,
        };
    }
    let retry_budget = (cap.saturating_mul(2)).min(SIDE_CALL_RETRY_CAP).max(cap);
    eprintln!(
        "primecortex: side_call_budget_exhausted {{purpose: {purpose}, max_tokens: {cap}, completion_tokens: {}, retried: true}}",
        attempt.completion
    );
    let mut retry_req = req;
    retry_req.max_tokens = Some(retry_budget);
    let second = collect(provider, retry_req).await;
    if second.text.trim().is_empty() {
        eprintln!(
            "primecortex: side_call_budget_exhausted {{purpose: {purpose}, max_tokens: {retry_budget}, completion_tokens: {}, retried: false}}",
            second.completion
        );
    }
    SideCallOutcome {
        text: second.text,
        completion_tokens: second.completion,
        prompt_tokens: second.prompt,
        max_tokens: retry_budget,
        retried: true,
    }
}

struct Attempt {
    text: String,
    completion: u32,
    prompt: u32,
    finish_length: bool,
}

async fn collect(provider: &Arc<dyn Provider>, req: CompletionRequest) -> Attempt {
    use futures::StreamExt as _;
    match provider.stream(req).await {
        Ok(mut stream) => {
            let mut text = String::new();
            let mut completion: u32 = 0;
            let mut prompt: u32 = 0;
            let mut finish_length = false;
            while let Some(event) = stream.next().await {
                match event {
                    Ok(ProviderEvent::TextDelta(t)) => text.push_str(&t),
                    Ok(ProviderEvent::Done {
                        prompt_tokens,
                        completion_tokens,
                        finish_reason,
                        ..
                    }) => {
                        prompt = prompt_tokens.unwrap_or(0);
                        completion = completion_tokens.unwrap_or(0);
                        finish_length = finish_reason == "length";
                    }
                    Ok(_) => {}
                    Err(_) => {
                        text.clear();
                        break;
                    }
                }
            }
            Attempt {
                text,
                completion,
                prompt,
                finish_length,
            }
        }
        Err(_) => Attempt {
            text: String::new(),
            completion: 0,
            prompt: 0,
            finish_length: false,
        },
    }
}
