//! Controlled sandbox egress allowlist validator (#15).
//!
//! Default Docker sandbox stays `--network=none --read-only`. Operators who
//! explicitly allow specific hosts pass an allowlist validated here.

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};

/// Sandbox network policy for isolated command/worker runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EgressPolicy {
    #[default]
    None,
    Allowlist {
        hosts: Vec<String>,
    },
}

/// Validate a hostname entry for an explicit sandbox egress allowlist.
pub fn validate_egress_host(raw: &str) -> Result<String> {
    let h = raw.trim().to_ascii_lowercase();
    if h.is_empty() || h.len() > 253 {
        return Err(PrimeCortexError::Tool("invalid egress host".into()));
    }
    if h.contains('/') || h.contains(':') || h.contains(char::is_whitespace) || h.starts_with('*') {
        return Err(PrimeCortexError::Tool(format!(
            "wildcards, ports, paths, or spaces rejected in egress host `{h}`"
        )));
    }
    if !h
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return Err(PrimeCortexError::Tool(format!(
            "invalid characters in egress host `{h}`"
        )));
    }
    if h == "localhost" || h.ends_with(".local") || h.ends_with(".home.arpa") {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "loopback/local host `{h}` rejected in sandbox egress allowlist"
        )));
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        let forbidden = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
                    || v6.is_unspecified()
            }
        };
        if forbidden {
            return Err(PrimeCortexError::PermissionDenied(format!(
                "non-global IP literal `{h}` rejected in sandbox egress allowlist"
            )));
        }
    }
    Ok(h)
}

/// Check whether `target_host` is permitted by `policy`.
#[must_use]
pub fn is_egress_allowed(policy: &EgressPolicy, target_host: &str) -> bool {
    let t = target_host.trim().to_ascii_lowercase();
    match policy {
        EgressPolicy::None => false,
        EgressPolicy::Allowlist { hosts } => hosts.iter().any(|h| h.eq_ignore_ascii_case(&t)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_none_blocks_all_and_validator_rejects_metadata_and_wildcards() {
        assert!(!is_egress_allowed(&EgressPolicy::None, "example.com"));
        assert!(validate_egress_host("*.example.com").is_err());
        assert!(validate_egress_host("169.254.169.254").is_err());
        assert!(validate_egress_host("api.example.com").is_ok());
        let pol = EgressPolicy::Allowlist {
            hosts: vec!["api.example.com".into()],
        };
        assert!(is_egress_allowed(&pol, "API.EXAMPLE.COM"));
        assert!(!is_egress_allowed(&pol, "evil.example.com"));
    }
}
