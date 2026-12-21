//! Pure-Rust voice/telephony call-session state machine (#22).
//!
//! Enforces `CommsPolicy` (approval, rate limit, quiet hours, recording-consent
//! disclosure) before a call enters `Active`, tracks live transcript segments
//! and barge-in counts, and emits an `OpenLoop`-ready summary on hangup.

use crate::comms_policy::{CommsPolicy, CommsRequest, CommsVerdict, evaluate_outbound_comm};
use crate::contacts::ContactChannel;
use serde::{Deserialize, Serialize};

/// Lifecycle state of one inbound or outbound voice call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallState {
    Ringing,
    Active,
    OnHold,
    Ended,
}

/// Direction of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallDirection {
    Inbound,
    Outbound,
}

/// One diarized transcript utterance captured during a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallUtterance {
    pub speaker: String,
    pub text: String,
    pub at_unix: i64,
}

/// Stateful voice call session (for Twilio Voice / SIP / LiveKit / in-app ring).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSession {
    pub id: String,
    pub direction: CallDirection,
    pub peer: String,
    pub state: CallState,
    pub recording_enabled: bool,
    pub disclosure_delivered: bool,
    pub required_disclosure: Option<String>,
    pub barge_in_count: u32,
    pub started_unix: i64,
    pub ended_unix: Option<i64>,
    pub transcript: Vec<CallUtterance>,
}

impl CallSession {
    /// Start an outbound call only after passing [`evaluate_outbound_comm`].
    pub fn start_outbound(
        id: impl Into<String>,
        peer: impl Into<String>,
        policy: &CommsPolicy,
        req: &CommsRequest,
        now_unix: i64,
    ) -> Result<Self, String> {
        let mut voice_req = req.clone();
        voice_req.channel = ContactChannel::VoiceCall;
        let verdict = evaluate_outbound_comm(policy, &voice_req);
        match verdict {
            CommsVerdict::Deny { reason } => Err(reason),
            CommsVerdict::Allow {
                required_disclosure,
            } => Ok(Self {
                id: id.into(),
                direction: CallDirection::Outbound,
                peer: peer.into(),
                state: CallState::Ringing,
                recording_enabled: voice_req.recording_enabled,
                disclosure_delivered: required_disclosure.is_none(),
                required_disclosure,
                barge_in_count: 0,
                started_unix: now_unix,
                ended_unix: None,
                transcript: Vec::new(),
            }),
        }
    }

    /// Answer/activate the call; recorded calls cannot activate until disclosure is delivered.
    pub fn mark_active(&mut self) -> Result<(), String> {
        if self.state != CallState::Ringing && self.state != CallState::OnHold {
            return Err("call cannot transition to active from current state".into());
        }
        if self.recording_enabled && !self.disclosure_delivered {
            return Err("recording-consent disclosure must be delivered before activating".into());
        }
        self.state = CallState::Active;
        Ok(())
    }

    pub fn mark_disclosure_delivered(&mut self) {
        self.disclosure_delivered = true;
    }

    pub fn record_barge_in(&mut self) {
        self.barge_in_count = self.barge_in_count.saturating_add(1);
    }

    pub fn append_utterance(
        &mut self,
        speaker: impl Into<String>,
        text: impl Into<String>,
        at_unix: i64,
    ) {
        self.transcript.push(CallUtterance {
            speaker: speaker.into(),
            text: text.into(),
            at_unix,
        });
    }

    pub fn hangup(&mut self, now_unix: i64) {
        self.state = CallState::Ended;
        self.ended_unix = Some(now_unix);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contacts::Urgency;

    #[test]
    fn outbound_call_enforces_approval_and_recording_disclosure() {
        let policy = CommsPolicy::default();
        let unapproved = CommsRequest {
            channel: ContactChannel::VoiceCall,
            urgency: Urgency::Normal,
            now_hour: 14,
            sent_last_hour: 0,
            human_approved: false,
            recording_enabled: true,
            allow_quiet_hours_override: false,
        };
        assert!(
            CallSession::start_outbound("c1", "+15550001234", &policy, &unapproved, 1000).is_err()
        );

        let mut approved = unapproved;
        approved.human_approved = true;
        let mut call = CallSession::start_outbound("c1", "+15550001234", &policy, &approved, 1000)
            .expect("allowed");
        assert!(call.mark_active().is_err());
        call.mark_disclosure_delivered();
        call.mark_active().expect("active after consent");
        call.record_barge_in();
        call.append_utterance("agent", "Checking order status.", 1005);
        call.hangup(1030);
        assert_eq!(call.state, CallState::Ended);
        assert_eq!(call.barge_in_count, 1);
    }
}
