//! Guarded-live-mode rules + spend ledger I/O (T18 item 5).
//!
//! Pure decision core: [`resolve_mode`] refuses (with the printed
//! estimate in the error text) before any provider is built or
//! called. Live mode always requires the explicit `--live` flag
//! plus `--i-understand-cost`; there is no default budget cap (the
//! live benchmark model is free via its provider, priced 0 in
//! [`model_price_per_1m`]) — an operator may still pass
//! `--budget-usd N` (or set `PRIMECORTEX_BENCH_BUDGET_USD`) to refuse
//! when the estimate for a paid model exceeds that cap.
//!
//! The estimate prices every token at the HIGHER of the effective
//! input/output per-1M rates because the in/out split is unknowable
//! pre-run — an upper-bound estimate, never a guess at the split.
//! Effective prices come from the caller's price flags when both are
//! given, else from the small per-model price table; unknown models
//! without caller prices have unknown cost (printed as such, and
//! rows record `cost_usd = None`).
//!
//! Spend file shape: JSONL of [`BenchRow`]s (appended after each
//! live run; the human ledger mirrors it in `spend.md`). Rows whose
//! provider reported no usage carry `cost_usd = None`; under a
//! budget cap such history refuses (fail closed, PROV-4).

use super::schema::BenchRow;
use std::path::Path;

/// Planning figure for the live estimate: BENCHMARKS measured
/// ~55k tokens/run; 60_000 is the round planning number named here
/// so the estimate is auditable in one place.
pub const EST_TOKENS_PER_TASK: u64 = 60_000;

/// Per-model price table: `(input, output)` USD per 1M tokens.
/// Only models with a known price belong here; the live benchmark
/// model (Muse Ember 1.1 via the LutzRouter provider) costs
/// nothing, so it is priced 0 in both directions.
#[must_use]
pub fn model_price_per_1m(model: &str) -> Option<(f64, f64)> {
    let m = model.to_lowercase();
    if m.contains("muse-ember-1.1") {
        Some((0.0, 0.0))
    } else {
        None
    }
}

/// Effective prices: caller flags when both are given, else the
/// per-model table. Exactly one caller price is an error upstream
/// (see [`resolve_mode`]); here it falls through to the table.
/// Non-finite or negative caller prices are invalid and yield
/// `None` (unknown cost — under a cap that refuses, PROV-4).
#[must_use]
pub fn effective_prices(
    model: &str,
    price_in: Option<f64>,
    price_out: Option<f64>,
) -> Option<(f64, f64)> {
    match (price_in, price_out) {
        (Some(i), Some(o)) if i.is_finite() && o.is_finite() && i >= 0.0 && o >= 0.0 => {
            Some((i, o))
        }
        (Some(_), Some(_)) => None,
        _ => model_price_per_1m(model),
    }
}

/// Optional budget cap from `PRIMECORTEX_BENCH_BUDGET_USD`.
/// `None` (unset/unparseable/non-finite/negative) = no cap, the
/// default (PROV-4: `inf`/`NaN` caps are refused, not honoured).
#[must_use]
pub fn budget_cap_usd() -> Option<f64> {
    std::env::var("PRIMECORTEX_BENCH_BUDGET_USD")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// Expected tokens: tasks × arms × repeats × [`EST_TOKENS_PER_TASK`].
/// Checked multiplication saturating at `u64::MAX` (PROV-4): a
/// huge `--runs` saturates the estimate (and thus trips any cap)
/// instead of wrapping to a small number in release.
#[must_use]
pub fn estimate_tokens(tasks: usize, arms: usize, runs: usize) -> u64 {
    let sat = |a: u64, b: u64| a.checked_mul(b).unwrap_or(u64::MAX);
    sat(
        sat(sat(tasks as u64, arms.max(1) as u64), runs as u64),
        EST_TOKENS_PER_TASK,
    )
}

/// Upper-bound cost for `tokens` at the higher of the two rates.
#[must_use]
pub fn estimate_cost_for_tokens(tokens: u64, price_in: f64, price_out: f64) -> f64 {
    tokens as f64 * price_in.max(price_out) / 1_000_000.0
}

/// Upper-bound estimate: tasks × runs × [`EST_TOKENS_PER_TASK`]
/// priced at the higher per-1M rate (single-arm convenience).
#[must_use]
pub fn estimate_cost_usd(tasks: usize, runs: usize, price_in: f64, price_out: f64) -> f64 {
    estimate_cost_for_tokens(estimate_tokens(tasks, 1, runs), price_in, price_out)
}

/// Human-readable estimate block printed before any provider call.
/// Cost is `None`-honest: unknown-price models print the token
/// expectation and say the cost is unknown.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn format_estimate(
    tasks: usize,
    arms: usize,
    runs: usize,
    model: &str,
    prices: Option<(f64, f64)>,
    spent_usd: f64,
    unknown_rows: usize,
    cap_usd: Option<f64>,
) -> String {
    let tokens = estimate_tokens(tasks, arms, runs);
    let mut out = format!(
        "live cost estimate: {tasks} tasks x {arms} arms x {runs} repeats x \
         {EST_TOKENS_PER_TASK} est. tokens = {tokens} tokens (model {model})"
    );
    match prices {
        Some((pi, po)) => {
            let est = estimate_cost_for_tokens(tokens, pi, po);
            out.push_str(&format!(
                "\nprice: input ${pi:.4}/1M, output ${po:.4}/1M; higher rate used \
                 (upper-bound estimate; the in/out split is unknowable pre-run) \
                 = ${est:.2}"
            ));
        }
        None => {
            out.push_str(
                "\ncost estimate: unknown (no price-table entry for this model and \
                 no --price-input-per-1m/--price-output-per-1m flags given)",
            );
        }
    }
    out.push_str(&format!("\nspent so far (ledger): ${spent_usd:.2}"));
    if unknown_rows > 0 {
        out.push_str(&format!(
            "; {unknown_rows} ledger row(s) with unknown cost (not counted as 0 spend)"
        ));
    }
    match cap_usd {
        Some(cap) => out.push_str(&format!("; budget cap ${cap:.2}")),
        None => out.push_str("; no budget cap set"),
    }
    out
}

/// Aggregated spend over a set of ledger rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpendSummary {
    /// Σ `cost_usd` over rows reporting a cost.
    pub spent_usd: f64,
    /// Rows with unknown cost (`None`/non-finite/negative): counter
    /// for [`resolve_mode`]'s fail-closed cap check (PROV-4).
    pub unknown_rows: usize,
    /// Total rows seen.
    pub rows: usize,
}

/// Sum ledger rows into a [`SpendSummary`]. Rows with a
/// non-finite or negative `cost_usd` count as unknown (PROV-4),
/// never as negative/NaN spend reducing the total.
#[must_use]
pub fn summarise_spend(rows: &[BenchRow]) -> SpendSummary {
    let mut spent = 0.0;
    let mut unknown = 0;
    for r in rows {
        match r.cost_usd {
            Some(c) if c.is_finite() && c >= 0.0 => spent += c,
            _ => unknown += 1,
        }
    }
    SpendSummary {
        spent_usd: spent,
        unknown_rows: unknown,
        rows: rows.len(),
    }
}

/// Resolved bench mode after the guard checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchMode {
    /// Offline fake-provider run (CI-safe default).
    Fake,
    /// Guarded live run (acknowledged; within cap when one is set).
    Live,
}

/// Live-mode guard (item 5a–d, as updated: no default cap).
/// Returns `Err` carrying the refusal text (including the estimate)
/// — callers print it and exit 2 having run nothing.
///
/// - `--fake` + `--live` together: refuse.
/// - neither flag: [`BenchMode::Fake`].
/// - exactly one price flag: refuse (pass both or neither).
/// - `--live` without `--i-understand-cost`: refuse, estimate shown.
/// - with a cap set (`--budget-usd` / env): refuse when the estimate
///   for a paid model exceeds it, or when the model has no known
///   price and no caller prices were given (cost unverifiable).
/// - no cap set: acknowledged live runs proceed (free or paid).
#[allow(clippy::too_many_arguments)]
pub fn resolve_mode(
    fake: bool,
    live: bool,
    ack: bool,
    tasks: usize,
    arms: usize,
    runs: usize,
    model: &str,
    price_in: Option<f64>,
    price_out: Option<f64>,
    spent_usd: f64,
    unknown_rows: usize,
    cap_usd: Option<f64>,
) -> Result<BenchMode, String> {
    if fake && live {
        return Err("--fake and --live are mutually exclusive".to_owned());
    }
    if !live {
        return Ok(BenchMode::Fake);
    }
    if price_in.is_some() != price_out.is_some() {
        return Err("live mode price flags must be given together: \
             --price-input-per-1m and --price-output-per-1m"
            .to_owned());
    }
    // PROV-4: non-finite/negative prices or caps refuse before
    // running (NaN estimates would bypass every cap comparison).
    for (label, price) in [
        ("--price-input-per-1m", price_in),
        ("--price-output-per-1m", price_out),
    ] {
        if let Some(p) = price
            && (!p.is_finite() || p < 0.0)
        {
            return Err(format!(
                "live mode refused: {label} must be a finite, non-negative number (got {p})"
            ));
        }
    }
    if let Some(cap) = cap_usd
        && (!cap.is_finite() || cap < 0.0)
    {
        return Err(format!(
            "live mode refused: budget cap must be finite and non-negative (got {cap})"
        ));
    }
    if cap_usd.is_some() && (!spent_usd.is_finite() || spent_usd < 0.0) {
        return Err(format!(
            "live mode refused: ledger spent ${spent_usd} is not a finite, non-negative amount"
        ));
    }
    let prices = effective_prices(model, price_in, price_out);
    let estimate = format_estimate(
        tasks,
        arms,
        runs,
        model,
        prices,
        spent_usd,
        unknown_rows,
        cap_usd,
    );
    if !ack {
        return Err(format!(
            "live mode refused: --i-understand-cost was not given\n{estimate}\nnothing was run"
        ));
    }
    if let Some(cap) = cap_usd {
        // PROV-4: unknown-cost history under a cap fails closed —
        // counting it as 0 spend would let every next run pass.
        if unknown_rows > 0 {
            return Err(format!(
                "live mode refused: {unknown_rows} ledger row(s) have unknown cost, \
                 so spend cannot be verified against the ${cap:.2} budget cap\n\
                 {estimate}\nnothing was run"
            ));
        }
        match prices {
            Some((pi, po)) => {
                let est = estimate_cost_for_tokens(estimate_tokens(tasks, arms, runs), pi, po);
                if spent_usd + est > cap {
                    return Err(format!(
                        "live mode refused: estimate ${est:.2} + spent ${spent_usd:.2} \
                         exceeds the ${cap:.2} budget cap\n{estimate}\nnothing was run"
                    ));
                }
            }
            None => {
                return Err(format!(
                    "live mode refused: no known price for model {model:?} and no \
                     --price-input-per-1m/--price-output-per-1m flags given, so the \
                     estimate cannot be checked against the ${cap:.2} budget cap\n\
                     {estimate}\nnothing was run"
                ));
            }
        }
    }
    Ok(BenchMode::Live)
}

/// Read a spend file (JSONL of [`BenchRow`]s). A missing file is an
/// empty ledger, not an error.
pub fn read_spend_file(path: &Path) -> Result<Vec<BenchRow>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("spend file {} unreadable: {e}", path.display()))?;
    let mut rows = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        rows.push(serde_json::from_str::<BenchRow>(line).map_err(|e| {
            format!(
                "spend file {} line {} is not a BenchRow: {e}",
                path.display(),
                i + 1
            )
        })?);
    }
    Ok(rows)
}

/// Append rows to the spend file (creating parent directories).
/// Shape: one [`BenchRow`] JSON object per line.
pub fn append_spend_rows(path: &Path, rows: &[BenchRow]) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let mut buf = String::new();
    for r in rows {
        let line = serde_json::to_string(r)
            .map_err(|e| format!("serialize spend row {}: {e}", r.run_id))?;
        buf.push_str(&line);
        buf.push('\n');
    }
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open spend file {}: {e}", path.display()))?;
    f.write_all(buf.as_bytes())
        .map_err(|e| format!("write spend file {}: {e}", path.display()))?;
    Ok(())
}
