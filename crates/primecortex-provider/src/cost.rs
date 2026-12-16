//! Catalog-priced cost estimation (D14).
//!
//! Wires report tokens, not dollars: the [`ProviderEvent::Done`]
//! carries no cost field on any wire today. Where a cost figure is
//! needed, the price comes from the models.dev catalog
//! ([`ModelsDevCatalog`]) for the exact serving `(provider,
//! model)` — the pair recorded by the D7 served-provider tag (see
//! [`crate::served`]), never the requested/failed primary.
//!
//! Billing rule (operator runs a router and must never pay
//! providers more than users pay him): **unknown is `None`, never
//! 0.** A missing catalog entry, a missing/non-finite/negative
//! price for a side that consumed tokens, or unreported usage on a
//! priced side yields `None` — a fabricated `0.0` would silently
//! under-report spend. Cache tokens (read + creation) are priced
//! at `max(input, output)` rate, matching the harness pricing
//! (PROV-2): providers charge cache creation at or above the
//! input rate, so the higher rate never under-reports.

use crate::UsageAccounting;
use crate::models_dev::ModelsDevCatalog;

/// Estimate USD cost of one call from reported tokens and the
/// catalog price of the exact `(provider, model)` pair.
///
/// `prompt_tokens`/`completion_tokens` are the wire-reported
/// counts (`None` = unreported). Returns `None` (cost unknown,
/// never `0.0`) when: the pair is not in the catalog; a side with
/// tokens > 0 has no usable price; cache tokens > 0 lack both
/// prices; either token side was unreported while the other
/// consumed tokens (partial usage cannot price the whole call);
/// or the computed figure is non-finite. A genuinely free call
/// (both sides reported `0`, no cache tokens) is `Some(0.0)` only
/// when the catalog entry exists — existence is what proves the
/// zero is real.
#[must_use]
pub fn estimate_cost_usd(
    catalog: &ModelsDevCatalog,
    provider: &str,
    model: &str,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cache_read_input_tokens: u64,
    cache_creation_input_tokens: u64,
) -> Option<f64> {
    let info = catalog.find_model(provider.trim(), model.trim())?;
    let price_in = info.cost_input.filter(|p| p.is_finite() && *p >= 0.0);
    let price_out = info.cost_output.filter(|p| p.is_finite() && *p >= 0.0);
    let cache_tokens = cache_read_input_tokens.saturating_add(cache_creation_input_tokens);
    if cache_tokens > 0 && (price_in.is_none() || price_out.is_none()) {
        // Cache rate is max(in, out); with either side unknown the
        // max is unknown — pricing at the known side could
        // under-report, so the whole figure is unknown.
        return None;
    }
    let side = |tokens: Option<u64>, price: Option<f64>| -> Option<f64> {
        match (tokens, price) {
            (Some(0), _) => Some(0.0),
            (Some(n), Some(p)) => Some(n as f64 * p / 1_000_000.0),
            _ => None,
        }
    };
    let prompt_cost = side(prompt_tokens, price_in)?;
    let completion_cost = side(completion_tokens, price_out)?;
    let cache_cost = match (cache_tokens, price_in, price_out) {
        (0, _, _) => 0.0,
        (_, Some(pi), Some(po)) => cache_tokens as f64 * pi.max(po) / 1_000_000.0,
        _ => return None,
    };
    let total = prompt_cost + completion_cost + cache_cost;
    total.is_finite().then_some(total)
}

impl UsageAccounting {
    /// Catalog-priced estimate for everything observed so far,
    /// priced at the *serving* provider/model (D7 tag) — never at
    /// a failed primary. `None` (unknown, never `0.0`) when no
    /// served-by tag was observed, when no step reported usage,
    /// or per [`estimate_cost_usd`]'s rules (accumulated totals
    /// stand in for per-call counts; a turn that reported only one
    /// side leaves the other total at its reported sum, which the
    /// side rule then prices only when that sum is complete —
    /// see the method's honesty note in `docs/PROVIDER-MATRIX.md`).
    #[must_use]
    pub fn estimate_cost_usd(&self, catalog: &ModelsDevCatalog) -> Option<f64> {
        let provider = self.served_provider()?;
        let model = self.served_model()?;
        let usage = self.usage();
        if usage.turns_reported == 0 {
            return None;
        }
        estimate_cost_usd(
            catalog,
            provider,
            model,
            Some(usage.prompt_tokens),
            Some(usage.completion_tokens),
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderEvent;

    const CATALOG_JSON: &str = r#"{
        "cheap-primary": {
            "id": "cheap-primary",
            "name": "Cheap Primary",
            "env": ["CHEAP_KEY"],
            "models": {
                "cheap-model": {
                    "id": "cheap-model",
                    "name": "Cheap Model",
                    "release_date": "2026-01-01",
                    "limit": {"context": 128000, "output": 8192},
                    "cost": {"input": 1.0, "output": 2.0}
                }
            }
        },
        "exp-fallback": {
            "id": "exp-fallback",
            "name": "Expensive Fallback",
            "env": ["EXP_KEY"],
            "models": {
                "exp-model": {
                    "id": "exp-model",
                    "name": "Expensive Model",
                    "release_date": "2026-01-01",
                    "limit": {"context": 128000, "output": 8192},
                    "cost": {"input": 10.0, "output": 20.0}
                },
                "unpriced-model": {
                    "id": "unpriced-model",
                    "name": "Unpriced Model",
                    "release_date": "2026-01-01",
                    "limit": {"context": 128000, "output": 8192}
                }
            }
        }
    }"#;

    fn catalog() -> ModelsDevCatalog {
        ModelsDevCatalog::parse_raw_json(CATALOG_JSON).expect("parse catalog fixture")
    }

    #[test]
    fn fallback_served_call_is_priced_at_the_fallbacks_rates() {
        // D7+D14 red/green: primary failed, fallback served. The
        // recorded (served) model prices the call: 1000 prompt @
        // $10/1M + 500 completion @ $20/1M = $0.02 — NOT the cheap
        // primary's $0.002.
        let cat = catalog();
        let mut accounting = UsageAccounting::new();
        accounting.observe(&ProviderEvent::ServedBy {
            provider: "exp-fallback".to_owned(),
            model: "exp-model".to_owned(),
        });
        accounting.observe(&ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1000),
            completion_tokens: Some(500),
        });
        let cost = accounting
            .estimate_cost_usd(&cat)
            .expect("fallback price known");
        assert!((cost - 0.02).abs() < 1e-12, "cost {cost}");
        let primary_price = estimate_cost_usd(
            &cat,
            "cheap-primary",
            "cheap-model",
            Some(1000),
            Some(500),
            0,
            0,
        )
        .expect("primary price known");
        assert!(
            cost > primary_price * 5.0,
            "served pricing {cost} must not collapse to primary {primary_price}"
        );
    }

    #[test]
    fn unknown_price_is_unknown_never_zero() {
        // D14: no catalog price (unpriced model / unknown pair /
        // unreported side) → None, never Some(0.0).
        let cat = catalog();
        assert_eq!(
            estimate_cost_usd(
                &cat,
                "exp-fallback",
                "unpriced-model",
                Some(100),
                Some(10),
                0,
                0
            ),
            None
        );
        assert_eq!(
            estimate_cost_usd(
                &cat,
                "exp-fallback",
                "no-such-model",
                Some(100),
                Some(10),
                0,
                0
            ),
            None
        );
        assert_eq!(
            estimate_cost_usd(
                &cat,
                "no-such-provider",
                "exp-model",
                Some(100),
                Some(10),
                0,
                0
            ),
            None
        );
        assert_eq!(
            estimate_cost_usd(&cat, "exp-fallback", "exp-model", None, Some(10), 0, 0),
            None,
            "unreported prompt side must not price as 0 tokens"
        );
        assert_eq!(
            estimate_cost_usd(&cat, "exp-fallback", "exp-model", Some(100), None, 0, 0),
            None
        );
        // No served-by tag → accounting cannot price at all.
        let mut accounting = UsageAccounting::new();
        accounting.observe(&ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(100),
            completion_tokens: Some(10),
        });
        assert_eq!(accounting.estimate_cost_usd(&cat), None);
        // A reported all-zero call on a catalogued model is the one
        // honest Some(0.0): the entry's existence proves the zero.
        assert_eq!(
            estimate_cost_usd(&cat, "exp-fallback", "exp-model", Some(0), Some(0), 0, 0),
            Some(0.0)
        );
    }

    #[test]
    fn cache_tokens_are_priced_at_the_higher_rate() {
        // PROV-2 billing rule carried into D14: cache read+creation
        // at max(in, out) = $20/1M here; 100_000 cache tokens = $2.
        let cat = catalog();
        let cost = estimate_cost_usd(
            &cat,
            "exp-fallback",
            "exp-model",
            Some(0),
            Some(0),
            80_000,
            20_000,
        )
        .expect("cache priced");
        assert!((cost - 2.0).abs() < 1e-12, "cost {cost}");
    }
}
