//! Safety policy gate for outbound communications (calls, SMS, emails).
//!
//! Enforces:
//! - explicit human approval unless policy permits otherwise
//! - hourly rate limiting
//! - quiet-hours deferment (unless critical override is allowed)
//! - mandatory recording-consent disclosure on recorded voice calls

use crate::contacts::{ContactChannel, QuietHours, Urgency};
use serde::{Deserialize, Serialize};

/// Default recording disclosure prepended/required before recording a call.
pub const DEFAULT_RECORDING_DISCLOSURE: &str =
    "This call is being assisted by an automated agent and may be recorded for notes.";

/// Operator-configurable outbound communications policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommsPolicy {
    pub require_approval_for_outbound: bool,
    pub max_outbound_per_hour: u32,
    pub require_recording_consent_for_calls: bool,
    pub recording_disclosure: String,
    #[serde(default)]
    pub quiet_hours: Option<QuietHours>,
}

impl Default for CommsPolicy {
    fn default() -> Self {
        Self {
            require_approval_for_outbound: true,
            max_outbound_per_hour: 6,
            require_recording_consent_for_calls: true,
            recording_disclosure: DEFAULT_RECORDING_DISCLOSURE.to_owned(),
            quiet_hours: Some(QuietHours {
                start_hour: 22,
                end_hour: 7,
            }),
        }
    }
}

/// Request facts passed into [`evaluate_outbound_comm`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommsRequest {
    pub channel: ContactChannel,
    pub urgency: Urgency,
    pub now_hour: u8,
    pub sent_last_hour: u32,
    pub human_approved: bool,
    pub recording_enabled: bool,
    pub allow_quiet_hours_override: bool,
}

/// Deterministic decision returned by [`evaluate_outbound_comm`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum CommsVerdict {
    Allow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_disclosure: Option<String>,
    },
    Deny {
        reason: String,
    },
}

/// Evaluate whether an outbound communication may proceed now.
#[must_use]
pub fn evaluate_outbound_comm(policy: &CommsPolicy, req: &CommsRequest) -> CommsVerdict {
    if policy.require_approval_for_outbound && !req.human_approved {
        return CommsVerdict::Deny {
            reason: "outbound communication requires explicit approval".into(),
        };
    }
    if req.sent_last_hour >= policy.max_outbound_per_hour {
        return CommsVerdict::Deny {
            reason: format!(
                "hourly outbound rate limit reached ({}/{})",
                req.sent_last_hour, policy.max_outbound_per_hour
            ),
        };
    }
    if let Some(qh) = policy.quiet_hours
        && qh.contains_hour(req.now_hour)
        && !(req.urgency == Urgency::Critical && req.allow_quiet_hours_override)
    {
        return CommsVerdict::Deny {
            reason: format!(
                "quiet hours active ({}:00-{}:00)",
                qh.start_hour, qh.end_hour
            ),
        };
    }
    let required_disclosure = if req.channel == ContactChannel::VoiceCall
        && req.recording_enabled
        && policy.require_recording_consent_for_calls
    {
        Some(policy.recording_disclosure.clone())
    } else {
        None
    };
    CommsVerdict::Allow {
        required_disclosure,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_approval_rate_limit_quiet_hours_and_recording_disclosure() {
        let policy = CommsPolicy::default();
        let base = CommsRequest {
            channel: ContactChannel::VoiceCall,
            urgency: Urgency::Normal,
            now_hour: 14,
            sent_last_hour: 0,
            human_approved: false,
            recording_enabled: true,
            allow_quiet_hours_override: false,
        };
        assert!(matches!(
            evaluate_outbound_comm(&policy, &base),
            CommsVerdict::Deny { .. }
        ));

        let mut rate = base.clone();
        rate.human_approved = true;
        rate.sent_last_hour = 6;
        assert!(matches!(
            evaluate_outbound_comm(&policy, &rate),
            CommsVerdict::Deny { .. }
        ));

        let mut quiet = base.clone();
        quiet.human_approved = true;
        quiet.now_hour = 23;
        assert!(matches!(
            evaluate_outbound_comm(&policy, &quiet),
            CommsVerdict::Deny { .. }
        ));

        let mut ok = base;
        ok.human_approved = true;
        match evaluate_outbound_comm(&policy, &ok) {
            CommsVerdict::Allow {
                required_disclosure,
            } => assert!(required_disclosure.is_some()),
            CommsVerdict::Deny { reason } => panic!("expected allow, got {reason}"),
        }
    }
}
