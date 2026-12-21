//! Deterministic data-residency & sensitivity policy gate evaluated *before*
//! any model call leaves the machine.

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Sensitivity class attached to a workspace, loop, task, or document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataClassification {
    Public,
    Internal,
    Confidential,
    Pii,
    Finance,
    Nda,
}

impl DataClassification {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Internal => "internal",
            Self::Confidential => "confidential",
            Self::Pii => "pii",
            Self::Finance => "finance",
            Self::Nda => "nda",
        }
    }
}

/// Hosting locality declared for a configured provider endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderLocality {
    /// Runs on owned/local hardware (no data leaves the host/LAN).
    Local,
    /// Hosted in an EU/EEA region endpoint.
    Eu,
    /// External/global cloud API.
    Cloud,
}

impl ProviderLocality {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Eu => "eu",
            Self::Cloud => "cloud",
        }
    }
}

/// Policy mapping each [`DataClassification`] to allowed [`ProviderLocality`] values.
///
/// Missing entries default to **fail-closed**: `Pii`, `Finance`, and `Nda`
/// allow only `Local` unless explicitly widened by the operator.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataResidencyPolicy {
    #[serde(default)]
    pub allowed: BTreeMap<DataClassification, Vec<ProviderLocality>>,
}

impl DataResidencyPolicy {
    /// Strict enterprise default: `Pii`/`Finance`/`Nda` -> `Local` only;
    /// `Confidential` -> `Local` or `Eu`; `Internal`/`Public` -> any.
    #[must_use]
    pub fn strict_default() -> Self {
        let mut allowed = BTreeMap::new();
        allowed.insert(DataClassification::Pii, vec![ProviderLocality::Local]);
        allowed.insert(DataClassification::Finance, vec![ProviderLocality::Local]);
        allowed.insert(DataClassification::Nda, vec![ProviderLocality::Local]);
        allowed.insert(
            DataClassification::Confidential,
            vec![ProviderLocality::Local, ProviderLocality::Eu],
        );
        allowed.insert(
            DataClassification::Internal,
            vec![
                ProviderLocality::Local,
                ProviderLocality::Eu,
                ProviderLocality::Cloud,
            ],
        );
        allowed.insert(
            DataClassification::Public,
            vec![
                ProviderLocality::Local,
                ProviderLocality::Eu,
                ProviderLocality::Cloud,
            ],
        );
        Self { allowed }
    }

    /// Check whether `locality` may process `classification`.
    #[must_use]
    pub fn is_allowed(
        &self,
        classification: DataClassification,
        locality: ProviderLocality,
    ) -> bool {
        if let Some(list) = self.allowed.get(&classification) {
            return list.contains(&locality);
        }
        match classification {
            DataClassification::Pii | DataClassification::Finance | DataClassification::Nda => {
                locality == ProviderLocality::Local
            }
            DataClassification::Confidential => {
                matches!(locality, ProviderLocality::Local | ProviderLocality::Eu)
            }
            DataClassification::Internal | DataClassification::Public => true,
        }
    }

    /// Enforce residency before sending a request; returns an honest error on denial.
    pub fn check_provider(
        &self,
        provider_id: &str,
        classification: DataClassification,
        locality: ProviderLocality,
    ) -> Result<()> {
        if self.is_allowed(classification, locality) {
            return Ok(());
        }
        Err(PrimeCortexError::PermissionDenied(format!(
            "data residency policy denies sending `{}` data to provider `{provider_id}` (locality `{}`)",
            classification.as_str(),
            locality.as_str()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_default_blocks_sensitive_data_from_cloud_and_allows_local() {
        let policy = DataResidencyPolicy::strict_default();
        assert!(
            policy
                .check_provider(
                    "local-vllm",
                    DataClassification::Pii,
                    ProviderLocality::Local
                )
                .is_ok()
        );
        assert!(
            policy
                .check_provider(
                    "global-api",
                    DataClassification::Pii,
                    ProviderLocality::Cloud
                )
                .is_err()
        );
        assert!(
            policy
                .check_provider(
                    "eu-endpoint",
                    DataClassification::Confidential,
                    ProviderLocality::Eu
                )
                .is_ok()
        );
        assert!(
            policy
                .check_provider(
                    "global-api",
                    DataClassification::Confidential,
                    ProviderLocality::Cloud
                )
                .is_err()
        );
        assert!(
            policy
                .check_provider(
                    "global-api",
                    DataClassification::Public,
                    ProviderLocality::Cloud
                )
                .is_ok()
        );
    }

    #[test]
    fn empty_policy_fails_closed_for_sensitive_classes() {
        let policy = DataResidencyPolicy::default();
        assert!(!policy.is_allowed(DataClassification::Finance, ProviderLocality::Cloud));
        assert!(!policy.is_allowed(DataClassification::Nda, ProviderLocality::Eu));
        assert!(policy.is_allowed(DataClassification::Nda, ProviderLocality::Local));
    }
}
