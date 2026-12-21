//! Unified runtime outbound provider guard enforcing `AirGapPolicy` (#35)
//! and `DataResidencyPolicy` (#29) from explicit environment toggles.
//!
//! - `PRIMECORTEX_AIR_GAPPED=1` -> blocks all non-loopback/non-LAN provider URLs.
//! - `PRIMECORTEX_DATA_CLASS=pii|finance|nda|confidential|internal|public`
//!   -> evaluated against `DataResidencyPolicy::strict_default()` before the call.

use crate::airgap::AirGapPolicy;
use crate::residency::{DataClassification, DataResidencyPolicy};
use primecortex_types::Result;

fn parse_classification(raw: &str) -> Option<DataClassification> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "public" => Some(DataClassification::Public),
        "internal" => Some(DataClassification::Internal),
        "confidential" => Some(DataClassification::Confidential),
        "pii" => Some(DataClassification::Pii),
        "finance" => Some(DataClassification::Finance),
        "nda" => Some(DataClassification::Nda),
        _ => None,
    }
}

/// Evaluate air-gap and data-residency policies for a provider URL.
pub fn check_outbound_policy(
    provider_id: &str,
    base_url: &str,
    air_gapped: bool,
    classification: Option<DataClassification>,
) -> Result<()> {
    AirGapPolicy {
        enabled: air_gapped,
    }
    .check_outbound_url(base_url)?;
    if let Some(class) = classification {
        DataResidencyPolicy::strict_default().check_url(provider_id, base_url, class)?;
    }
    Ok(())
}

/// Read `PRIMECORTEX_AIR_GAPPED` and `PRIMECORTEX_DATA_CLASS` from env and enforce.
pub fn check_env_outbound_policy(provider_id: &str, base_url: &str) -> Result<()> {
    let air_gapped = std::env::var("PRIMECORTEX_AIR_GAPPED")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
    let class = std::env::var("PRIMECORTEX_DATA_CLASS")
        .ok()
        .and_then(|v| parse_classification(&v));
    check_outbound_policy(provider_id, base_url, air_gapped, class)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_airgap_and_strict_residency_for_provider_urls() {
        assert!(
            check_outbound_policy(
                "ollama",
                "http://127.0.0.1:11434/v1",
                true,
                Some(DataClassification::Pii)
            )
            .is_ok()
        );
        assert!(check_outbound_policy("openai", "https://api.openai.com/v1", true, None).is_err());
        assert!(
            check_outbound_policy(
                "openai",
                "https://api.openai.com/v1",
                false,
                Some(DataClassification::Finance)
            )
            .is_err()
        );
        assert!(
            check_outbound_policy(
                "eu",
                "https://bedrock-runtime.eu-central-1.amazonaws.com",
                false,
                Some(DataClassification::Confidential)
            )
            .is_ok()
        );
    }
}
