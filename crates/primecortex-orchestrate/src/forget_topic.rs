//! Coordinated GDPR "Forget Topic" scrub across orchestrate stores (#30).

use crate::contacts::ContactStore;
use crate::open_loops::OpenLoopStore;
use crate::task_queue::TaskQueue;
use primecortex_types::Result;
use serde::{Deserialize, Serialize};

/// Summary of items removed by [`forget_topic`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetReport {
    pub topic: String,
    pub loops_removed: usize,
    pub contacts_removed: usize,
    pub tasks_matching: usize,
}

/// Remove matching records for `topic` across `open_loops` and `contacts`
/// (case-insensitive match on id/title/summary/name/address) and report
/// matching team queue items for operator review.
pub fn forget_topic(
    topic: &str,
    open_loops: &OpenLoopStore,
    contacts: &ContactStore,
    task_queue: &TaskQueue,
) -> Result<ForgetReport> {
    let needle = topic.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(ForgetReport {
            topic: String::new(),
            loops_removed: 0,
            contacts_removed: 0,
            tasks_matching: 0,
        });
    }
    let mut loops_removed = 0usize;
    for item in open_loops.list(None) {
        let hit = item.id.to_lowercase().contains(&needle)
            || item.title.to_lowercase().contains(&needle)
            || item.summary.to_lowercase().contains(&needle)
            || item.source_ref.to_lowercase().contains(&needle)
            || item
                .waiting_on
                .as_deref()
                .is_some_and(|w| w.to_lowercase().contains(&needle))
            || item.tags.iter().any(|t| t.to_lowercase().contains(&needle))
            || item
                .events
                .iter()
                .any(|e| e.summary.to_lowercase().contains(&needle));
        if hit && open_loops.delete(&item.id)? {
            loops_removed += 1;
        }
    }
    let mut contacts_removed = 0usize;
    for c in contacts.list() {
        let hit = c.id.to_lowercase().contains(&needle)
            || c.name.to_lowercase().contains(&needle)
            || c.address.to_lowercase().contains(&needle)
            || c.persona_note.to_lowercase().contains(&needle);
        if hit && contacts.delete(&c.id)? {
            contacts_removed += 1;
        }
    }
    let tasks_matching = task_queue
        .list(None)
        .into_iter()
        .filter(|t| {
            t.title.to_lowercase().contains(&needle)
                || t.description.to_lowercase().contains(&needle)
        })
        .count();

    Ok(ForgetReport {
        topic: topic.trim().to_owned(),
        loops_removed,
        contacts_removed,
        tasks_matching,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contacts::{Contact, ContactChannel};
    use crate::open_loops::{AutonomyTier, OpenLoop, OpenLoopStatus};

    #[test]
    fn forgets_matching_loops_and_contacts_cleanly() {
        let loops = OpenLoopStore::in_memory();
        let contacts = ContactStore::in_memory();
        let queue = TaskQueue::in_memory();
        loops
            .upsert(OpenLoop {
                id: "acme-1".into(),
                title: "Acme renewal".into(),
                status: OpenLoopStatus::Open,
                autonomy_tier: AutonomyTier::Proactive,
                source_kind: "email".into(),
                source_ref: "t-acme".into(),
                waiting_on: None,
                deadline_at: None,
                next_check_at: None,
                last_event_at: 1,
                summary: String::new(),
                tags: Vec::new(),
                events: Vec::new(),
            })
            .expect("loop");
        contacts
            .upsert(Contact {
                id: "c1".into(),
                name: "Acme Rep".into(),
                relationship: "vendor".into(),
                preferred_channel: ContactChannel::Email,
                fallback_channel: None,
                address: "rep@acme.example".into(),
                persona_note: String::new(),
                min_urgency_to_call: None,
                allow_quiet_hours_critical_override: false,
            })
            .expect("contact");

        let rep = forget_topic("acme", &loops, &contacts, &queue).expect("forget");
        assert_eq!(rep.loops_removed, 1);
        assert_eq!(rep.contacts_removed, 1);
        assert!(loops.list(None).is_empty());
        assert!(contacts.list().is_empty());
    }
}
