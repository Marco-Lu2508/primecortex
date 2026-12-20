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

/// Render one compact prior observation line (request + outcome/feedback,
/// omitting `Attempt` so older turns contribute raw observations without
/// echoing stale guesses).
#[must_use]
pub fn render_prior_observation(ep: &Episode) -> String {
    let raw = ep
        .request
        .split_once("\n...\n")
        .filter(|(_, tail)| !tail.trim().is_empty())
        .map_or(ep.request.as_str(), |(_, tail)| tail);
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let req: String = if collapsed.chars().count() <= 340 {
        collapsed
    } else {
        let total = collapsed.chars().count();
        collapsed.chars().skip(total.saturating_sub(340)).collect()
    };
    let fb: String = ep
        .feedback
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(100)
        .collect();
    format!("- [prior] {req} -> {}: {fb}\n", ep.outcome.as_str())
}

/// Render the compact prior-observations block (empty when none).
#[must_use]
pub fn render_prior_observations(observations: &[Episode]) -> String {
    if observations.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\nEarlier observations in this environment (raw requests & feedback, oldest to newest):\n",
    );
    for ep in observations {
        out.push_str(&render_prior_observation(ep));
    }
    out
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
