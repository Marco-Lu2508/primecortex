//! T57 episode rendering (split from `episodes.rs`).

use primecortex_memory::Episode;

/// Render one episode as its injection lines.
#[must_use]
pub fn render_episode(ep: &Episode) -> String {
    format!(
        "- Request: {}\n  Attempt: {}\n  Outcome: {} {}\n  Feedback: {}\n",
        ep.request,
        ep.attempt,
        ep.outcome.as_str(),
        ep.judged
            .map(|j| format!("(judged {})", if j { "passed" } else { "failed" }))
            .unwrap_or_default(),
        ep.feedback
    )
}

/// Render the labelled episode block (empty when no episodes).
#[must_use]
pub fn render_episodes(episodes: &[Episode]) -> String {
    if episodes.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\nSimilar earlier requests in this environment, with their outcome and feedback:\n\
         (These are earlier, separate requests — not the current one. Their feedback is \
         authoritative for those requests.)\n",
    );
    for ep in episodes {
        out.push_str(&render_episode(ep));
    }
    out
}
