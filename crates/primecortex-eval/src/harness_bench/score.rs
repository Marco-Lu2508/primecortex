//! Scoring/report rendering for harness-bench rows (T18 item 4).
//!
//! Aggregates per `(harness, arm)`: tasks solved, pass rate, mean
//! score, tokens/task (only over rows reporting tokens, with the
//! coverage count printed), wall/task and cost/task (only over
//! rows reporting cost). `arm = "fake"` rows render in a separate
//! clearly-labelled block and never merge into live rows.

use super::schema::BenchRow;
use std::collections::BTreeMap;

/// Render the markdown report for `rows`.
///
/// Non-fake groups first (sorted by harness, then arm), then — when
/// any fake rows exist — a block headed "offline contract run — not
/// model quality". Column shape extends the `docs/BENCHMARKS.md`
/// cross-harness table (Harness / Tasks solved / Tokens / Wall /
/// Cost) with the arm, pass-rate and mean-score columns item 4
/// requires.
#[must_use]
pub fn render_report(rows: &[BenchRow]) -> String {
    let mut groups: BTreeMap<(String, String), Vec<&BenchRow>> = BTreeMap::new();
    for r in rows {
        groups
            .entry((r.harness.clone(), r.arm.clone()))
            .or_default()
            .push(r);
    }
    let mut out = String::new();
    let live: Vec<_> = groups
        .iter()
        .filter(|((_, arm), _)| arm != "fake")
        .collect();
    let fake: Vec<_> = groups
        .iter()
        .filter(|((_, arm), _)| arm == "fake")
        .collect();
    if !live.is_empty() {
        out.push_str(&render_table(&live, false));
    }
    if !fake.is_empty() {
        if !live.is_empty() {
            out.push('\n');
        }
        out.push_str("### Offline contract run — not model quality\n\n");
        out.push_str(
            "Fake-provider rows measure harness mechanics only; they are never \
             merged into the live rows above.\n\n",
        );
        out.push_str(&render_table(&fake, true));
    }
    if live.is_empty() && fake.is_empty() {
        out.push_str("No bench rows.\n");
    }
    out
}

fn render_table(groups: &[(&(String, String), &Vec<&BenchRow>)], fake: bool) -> String {
    let mut out = String::from(
        "| Harness | Arm | Tasks solved | Pass rate | Mean score | Tokens / task | Wall / task | Cost / task | Status |\n\
         | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for ((harness, arm), members) in groups {
        let status = if fake {
            "offline contract (fake provider) — not model quality"
        } else {
            "gemessen"
        };
        let solved = solved_cell(members);
        let rate = pct(members.iter().filter(|r| r.passed).count(), members.len());
        let mean = format!("{:.3}", mean_score(members));
        let tokens = tokens_cell(members);
        let wall = format!("{} ms", mean_wall_ms(members));
        let cost = cost_cell(members);
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            harness, arm, solved, rate, mean, tokens, wall, cost, status,
        ));
    }
    out
}

fn solved_cell(rows: &[&BenchRow]) -> String {
    format!(
        "{}/{}",
        rows.iter().filter(|r| r.passed).count(),
        rows.len()
    )
}

fn pct(passed: usize, total: usize) -> String {
    if total == 0 {
        return "—".to_owned();
    }
    format!("{:.1}%", passed as f64 * 100.0 / total as f64)
}

fn mean_score(rows: &[&BenchRow]) -> f64 {
    if rows.is_empty() {
        0.0
    } else {
        rows.iter().map(|r| r.score).sum::<f64>() / rows.len() as f64
    }
}

fn mean_wall_ms(rows: &[&BenchRow]) -> u64 {
    if rows.is_empty() {
        0
    } else {
        rows.iter().map(|r| r.wall_ms).sum::<u64>() / rows.len() as u64
    }
}

fn tokens_cell(rows: &[&BenchRow]) -> String {
    let reporting: Vec<&BenchRow> = rows
        .iter()
        .filter(|r| r.input_tokens.is_some() || r.output_tokens.is_some())
        .copied()
        .collect();
    if reporting.is_empty() {
        return format!("— (0/{})", rows.len());
    }
    let total: u64 = reporting
        .iter()
        .map(|r| r.input_tokens.unwrap_or(0) + r.output_tokens.unwrap_or(0))
        .sum();
    format!(
        "{} ({}/{} reported)",
        total / reporting.len() as u64,
        reporting.len(),
        rows.len()
    )
}

fn cost_cell(rows: &[&BenchRow]) -> String {
    let reporting: Vec<&BenchRow> = rows
        .iter()
        .filter(|r| r.cost_usd.is_some())
        .copied()
        .collect();
    if reporting.is_empty() {
        return format!("— (0/{})", rows.len());
    }
    let total: f64 = reporting.iter().filter_map(|r| r.cost_usd).sum();
    format!(
        "${:.4} ({}/{} reported)",
        total / reporting.len() as f64,
        reporting.len(),
        rows.len()
    )
}
