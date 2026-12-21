//! Deterministic fixed-point finance & invoice reconciliation layer (#31).
//!
//! Uses exact `i128` minor units (`100` = 1.00 currency unit) and integer
//! basis points (`10_000` = 100%) — never IEEE-754 floats for money math.

use serde::{Deserialize, Serialize};

/// Exact currency amount stored in minor units (e.g. cents: `1299` = 12.99).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
pub struct Money {
    pub minor: i128,
}

impl Money {
    #[must_use]
    pub const fn from_minor(minor: i128) -> Self {
        Self { minor }
    }

    /// Parse `"12.34"`, `"-5.00"`, or `"42"` strictly into cents (`i128`).
    #[must_use]
    pub fn parse_decimal(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let (neg, rest) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s.strip_prefix('+').unwrap_or(s)),
        };
        if rest.is_empty() {
            return None;
        }
        let (whole_s, frac_s) = match rest.split_once('.') {
            Some((w, f)) => (w, f),
            None => (rest, ""),
        };
        if !whole_s.bytes().all(|b| b.is_ascii_digit())
            || !frac_s.bytes().all(|b| b.is_ascii_digit())
            || frac_s.len() > 2
        {
            return None;
        }
        let whole: i128 = if whole_s.is_empty() {
            0
        } else {
            whole_s.parse().ok()?
        };
        let frac: i128 = match frac_s.len() {
            0 => 0,
            1 => frac_s.parse::<i128>().ok()? * 10,
            _ => frac_s.parse().ok()?,
        };
        let abs = whole.checked_mul(100)?.checked_add(frac)?;
        Some(Self {
            minor: if neg { -abs } else { abs },
        })
    }

    /// Apply basis points (`100` = 1%, `1900` = 19%) with round-half-away-from-zero.
    #[must_use]
    pub fn mul_bps(self, bps: i128) -> Option<Self> {
        let num = self.minor.checked_mul(bps)?;
        let rounded = if num >= 0 {
            num.checked_add(5_000)? / 10_000
        } else {
            num.checked_sub(5_000)? / 10_000
        };
        Some(Self { minor: rounded })
    }

    #[must_use]
    pub fn format_decimal(self) -> String {
        let abs = self.minor.unsigned_abs();
        let whole = abs / 100;
        let frac = abs % 100;
        if self.minor < 0 {
            format!("-{whole}.{frac:02}")
        } else {
            format!("{whole}.{frac:02}")
        }
    }
}

/// One invoice line item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceLine {
    pub description: String,
    pub quantity: i64,
    pub unit_price_minor: i128,
}

/// Input to [`reconcile_invoice`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceCheckRequest {
    pub lines: Vec<InvoiceLine>,
    pub tax_bps: i128,
    pub claimed_total_minor: i128,
    pub auto_approve_limit_minor: i128,
}

/// Exact reconciliation verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceCheckResult {
    pub subtotal_minor: i128,
    pub tax_minor: i128,
    pub computed_total_minor: i128,
    pub delta_minor: i128,
    pub matched: bool,
    pub requires_human_approval: bool,
}

/// Verify invoice arithmetic exactly in minor units and flag approval threshold.
#[must_use]
pub fn reconcile_invoice(req: &InvoiceCheckRequest) -> Option<InvoiceCheckResult> {
    let mut subtotal: i128 = 0;
    for line in &req.lines {
        let line_total = i128::from(line.quantity).checked_mul(line.unit_price_minor)?;
        subtotal = subtotal.checked_add(line_total)?;
    }
    let tax = Money::from_minor(subtotal).mul_bps(req.tax_bps)?.minor;
    let total = subtotal.checked_add(tax)?;
    let delta = req.claimed_total_minor.checked_sub(total)?;
    Some(InvoiceCheckResult {
        subtotal_minor: subtotal,
        tax_minor: tax,
        computed_total_minor: total,
        delta_minor: delta,
        matched: delta == 0,
        requires_human_approval: delta != 0 || total > req.auto_approve_limit_minor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconciles_vat_exact_to_the_cent_and_flags_mismatches() {
        assert_eq!(Money::parse_decimal("19.99"), Some(Money::from_minor(1999)));
        assert_eq!(Money::from_minor(-505).format_decimal(), "-5.05");
        let ok = reconcile_invoice(&InvoiceCheckRequest {
            lines: vec![
                InvoiceLine {
                    description: "Widget".into(),
                    quantity: 2,
                    unit_price_minor: 1000,
                },
                InvoiceLine {
                    description: "Cable".into(),
                    quantity: 1,
                    unit_price_minor: 500,
                },
            ],
            tax_bps: 1900, // 19% VAT -> 475 cents
            claimed_total_minor: 2975,
            auto_approve_limit_minor: 5000,
        })
        .expect("reconcile");
        assert!(ok.matched);
        assert_eq!(ok.tax_minor, 475);
        assert!(!ok.requires_human_approval);

        let mismatch = reconcile_invoice(&InvoiceCheckRequest {
            lines: vec![InvoiceLine {
                description: "Widget".into(),
                quantity: 1,
                unit_price_minor: 1000,
            }],
            tax_bps: 1900,
            claimed_total_minor: 1191,
            auto_approve_limit_minor: 5000,
        })
        .expect("mismatch");
        assert!(!mismatch.matched);
        assert_eq!(mismatch.delta_minor, 1);
        assert!(mismatch.requires_human_approval);
    }
}
