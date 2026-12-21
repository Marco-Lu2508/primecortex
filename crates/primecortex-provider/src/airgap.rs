//! Air-gapped outbound policy & SHA-256 release manifest verifier (#35).

use crate::residency::{ProviderLocality, infer_provider_locality};
use primecortex_types::{PrimeCortexError, Result};
use sha2::{Digest, Sha256};

/// Explicit air-gapped network policy. When `enabled = true`, only
/// loopback/LAN hosts are allowed (blocks `models.dev`, telemetry, cloud APIs).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AirGapPolicy {
    pub enabled: bool,
}

impl AirGapPolicy {
    #[must_use]
    pub const fn enabled() -> Self {
        Self { enabled: true }
    }

    pub fn check_outbound_url(&self, raw_url: &str) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if infer_provider_locality(raw_url) == ProviderLocality::Local {
            return Ok(());
        }
        Err(PrimeCortexError::PermissionDenied(format!(
            "air-gapped mode blocks outbound request to `{raw_url}`"
        )))
    }
}

/// Compute lowercase hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Look up `filename` in a `sha256sum`-format manifest and verify `bytes` in constant time.
#[must_use]
pub fn verify_sha256_manifest(manifest: &str, filename: &str, bytes: &[u8]) -> bool {
    let expected = manifest.lines().find_map(|line| {
        let mut it = line.split_whitespace();
        let hash = it.next()?;
        let name = it.next()?.trim_start_matches('*');
        if name == filename && hash.len() == 64 {
            Some(hash.to_ascii_lowercase())
        } else {
            None
        }
    });
    let Some(expected) = expected else {
        return false;
    };
    let actual = sha256_hex_bytes(bytes);
    if expected.len() != actual.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(actual.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn airgap_blocks_external_hosts_and_manifest_verifies_bytes() {
        let ag = AirGapPolicy::enabled();
        assert!(ag.check_outbound_url("http://127.0.0.1:11434/v1").is_ok());
        assert!(
            ag.check_outbound_url("https://models.dev/api.json")
                .is_err()
        );

        let data = b"primecortex-release";
        let hash = sha256_hex_bytes(data);
        let manifest = format!("{hash}  primecortex.tar.gz\n");
        assert!(verify_sha256_manifest(
            &manifest,
            "primecortex.tar.gz",
            data
        ));
        assert!(!verify_sha256_manifest(
            &manifest,
            "primecortex.tar.gz",
            b"tampered"
        ));
        assert!(!verify_sha256_manifest(&manifest, "other.tar.gz", data));
    }
}
