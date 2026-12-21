//! Persistent contacts, preferred communication channels, personas, and
//! urgency/quiet-hours escalation policy (`0o600` atomic JSON store).

use crate::store_json::{load_json_file, save_json_file_atomic};
use primecortex_types::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// File name under `<data_dir>`.
pub const CONTACTS_FILE_NAME: &str = "contacts.json";

/// Channel used to reach a contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactChannel {
    InApp,
    Telegram,
    Sms,
    VoiceCall,
    Email,
    NextcloudTalk,
}

/// Urgency level of an outbound proactive message or escalation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    Low,
    Normal,
    High,
    Critical,
}

/// Quiet hours window in local 24h clock (`[start_hour, end_hour)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start_hour: u8,
    pub end_hour: u8,
}

impl QuietHours {
    /// Returns `true` when `hour` (0..24) falls inside the quiet window.
    #[must_use]
    pub fn contains_hour(self, hour: u8) -> bool {
        let h = hour % 24;
        let s = self.start_hour % 24;
        let e = self.end_hour % 24;
        if s == e {
            false
        } else if s < e {
            h >= s && h < e
        } else {
            h >= s || h < e
        }
    }
}

/// One persistent contact record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contact {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub relationship: String,
    pub preferred_channel: ContactChannel,
    #[serde(default)]
    pub fallback_channel: Option<ContactChannel>,
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub persona_note: String,
    #[serde(default)]
    pub min_urgency_to_call: Option<Urgency>,
    #[serde(default)]
    pub allow_quiet_hours_critical_override: bool,
}

/// Escalation decision returned by [`decide_channel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum EscalationDecision {
    Deliver {
        channel: ContactChannel,
        reason: String,
    },
    DeferQuietHours {
        resume_hour: u8,
    },
}

/// Deterministically choose how and whether to contact `contact` right now.
#[must_use]
pub fn decide_channel(
    contact: &Contact,
    urgency: Urgency,
    now_hour: u8,
    quiet_hours: Option<QuietHours>,
) -> EscalationDecision {
    if let Some(qh) = quiet_hours
        && qh.contains_hour(now_hour)
        && !(urgency == Urgency::Critical && contact.allow_quiet_hours_critical_override)
    {
        return EscalationDecision::DeferQuietHours {
            resume_hour: qh.end_hour % 24,
        };
    }
    if let Some(min_call) = contact.min_urgency_to_call
        && urgency >= min_call
        && matches!(contact.fallback_channel, Some(ContactChannel::VoiceCall))
    {
        return EscalationDecision::Deliver {
            channel: ContactChannel::VoiceCall,
            reason: "urgency meets call threshold".into(),
        };
    }
    EscalationDecision::Deliver {
        channel: contact.preferred_channel,
        reason: "preferred channel".into(),
    }
}

/// Persistent or in-memory contact directory.
#[derive(Debug)]
pub struct ContactStore {
    path: Option<PathBuf>,
    items: Mutex<Vec<Contact>>,
}

impl ContactStore {
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            items: Mutex::new(Vec::new()),
        }
    }

    pub fn open(data_dir: &Path) -> Result<Self> {
        let path = data_dir.join(CONTACTS_FILE_NAME);
        let items = load_json_file::<Vec<Contact>>(&path)?.unwrap_or_default();
        Ok(Self {
            path: Some(path),
            items: Mutex::new(items),
        })
    }

    fn persist_locked(&self, items: &Vec<Contact>) -> Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        save_json_file_atomic(path, items)
    }

    #[must_use]
    pub fn list(&self) -> Vec<Contact> {
        self.items.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<Contact> {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|c| c.id == id)
            .cloned()
    }

    pub fn upsert(&self, contact: Contact) -> Result<()> {
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = guard.iter_mut().find(|c| c.id == contact.id) {
            *slot = contact;
        } else {
            guard.push(contact);
        }
        self.persist_locked(&guard)
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|c| c.id != id);
        let removed = guard.len() != before;
        if removed {
            self.persist_locked(&guard)?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_quiet_hours_critical_override_and_persists() {
        let qh = QuietHours {
            start_hour: 22,
            end_hour: 7,
        };
        let contact = Contact {
            id: "owner".into(),
            name: "Owner".into(),
            relationship: "self".into(),
            preferred_channel: ContactChannel::Telegram,
            fallback_channel: Some(ContactChannel::VoiceCall),
            address: "+15550001111".into(),
            persona_note: "direct".into(),
            min_urgency_to_call: Some(Urgency::Critical),
            allow_quiet_hours_critical_override: true,
        };
        assert_eq!(
            decide_channel(&contact, Urgency::Normal, 23, Some(qh)),
            EscalationDecision::DeferQuietHours { resume_hour: 7 }
        );
        assert!(matches!(
            decide_channel(&contact, Urgency::Critical, 23, Some(qh)),
            EscalationDecision::Deliver {
                channel: ContactChannel::VoiceCall,
                ..
            }
        ));

        let dir = std::env::temp_dir().join(format!("pc-contacts-{}", uuid::Uuid::new_v4()));
        let store = ContactStore::open(&dir).expect("open");
        store.upsert(contact).expect("upsert");
        assert_eq!(ContactStore::open(&dir).expect("reopen").list().len(), 1);
        assert!(store.delete("owner").expect("delete"));
        assert!(!store.delete("owner").expect("missing"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
