//! Action-card operations on [`super::store::ProactiveStore`].

use super::config::{ProactiveState, compute_state_hash};
use super::state::{
    ActionCard, ActionCardStatus, CardSource, IgnoredPatternKind, IgnoredPatternRow,
    ProactivePriority, sanitize_excerpt,
};
use super::store::ProactiveStore;
use crate::inbox::InboxStore;
use primecortex_types::{PrimeCortexError, Result};
use std::collections::HashSet;
use uuid::Uuid;

impl ProactiveStore {
    /// Submit a candidate finding as a deduplicated Action-Card (v1 signature).
    pub fn push_action_card(
        &self,
        responsibility_id: Option<&str>,
        title: impl Into<String>,
        summary: impl Into<String>,
        priority: ProactivePriority,
        draft_action: impl Into<String>,
        inbox: Option<&InboxStore>,
    ) -> Result<Option<ActionCard>> {
        self.push_action_card_with_sources(
            responsibility_id,
            title,
            summary,
            priority,
            draft_action,
            Vec::new(),
            "",
            inbox,
        )
    }

    /// Submit a finding with sources + originating `run_id`.
    ///
    /// Returns `Ok(None)` when the state hash matches the
    /// responsibility's `last_state_hash` or an existing card, or
    /// when an ignore pattern matches (hit counter incremented).
    #[allow(clippy::too_many_arguments)]
    pub fn push_action_card_with_sources(
        &self,
        responsibility_id: Option<&str>,
        title: impl Into<String>,
        summary: impl Into<String>,
        priority: ProactivePriority,
        draft_action: impl Into<String>,
        sources: Vec<CardSource>,
        run_id: &str,
        inbox: Option<&InboxStore>,
    ) -> Result<Option<ActionCard>> {
        let title = title.into().trim().to_owned();
        let summary = summary.into().trim().to_owned();
        let draft_action = draft_action.into().trim().to_owned();
        if title.is_empty() || summary.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "action card requires title and summary".into(),
            ));
        }
        let sources: Vec<CardSource> = sources
            .into_iter()
            .map(|s| CardSource {
                kind: s.kind,
                r#ref: s.r#ref,
                excerpt: sanitize_excerpt(&s.excerpt),
            })
            .collect();
        let state_hash = compute_state_hash(responsibility_id, &title, &summary);
        let now = chrono::Utc::now().timestamp();

        let card = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(row) = g
                .ignored_patterns
                .iter_mut()
                .find(|row| row.matches(&title, &summary))
            {
                row.hits = row.hits.saturating_add(1);
                self.persist_locked(&g)?;
                return Ok(None);
            }
            if let Some(rid) = responsibility_id
                && let Some(resp) = g.responsibilities.iter_mut().find(|r| r.id == rid)
            {
                resp.last_checked_unix = Some(now);
                if resp.last_state_hash.as_deref() == Some(state_hash.as_str()) {
                    self.persist_locked(&g)?;
                    return Ok(None);
                }
                resp.last_state_hash = Some(state_hash.clone());
            }
            let seen_hashes: HashSet<&str> =
                g.cards.iter().map(|c| c.state_hash.as_str()).collect();
            if seen_hashes.contains(state_hash.as_str()) {
                return Ok(None);
            }
            let card = ActionCard {
                id: Uuid::new_v4().to_string(),
                responsibility_id: responsibility_id.map(ToOwned::to_owned),
                title: title.clone(),
                summary: summary.clone(),
                priority,
                draft_action: if draft_action.is_empty() {
                    format!("Bearbeite: {title} — {summary}")
                } else {
                    draft_action
                },
                state_hash,
                status: ActionCardStatus::Pending,
                snooze_until_unix: None,
                created_at_unix: now,
                sources,
                run_id: run_id.to_owned(),
                expires_at_unix: None,
                execution_session_id: None,
                execution_error: None,
            };
            g.cards.insert(0, card.clone());
            if g.cards.len() > 200 {
                g.cards.truncate(200);
            }
            self.persist_locked(&g)?;
            card
        };

        if let Some(inb) = inbox {
            let inb_prio = match priority {
                ProactivePriority::Urgent => "urgent",
                ProactivePriority::Action => "warn",
                ProactivePriority::Digest => "info",
            };
            let _ = inb.push(
                &card.title,
                &card.summary,
                inb_prio,
                "proactive",
                Some(card.draft_action.clone()),
                None,
            );
        }
        Ok(Some(card))
    }

    /// List visible active Action-Cards (excludes ignored/done/failed/expired and snoozed cards).
    #[must_use]
    pub fn list_active_cards(&self) -> Vec<ActionCard> {
        let now = chrono::Utc::now().timestamp();
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        g.cards
            .iter()
            .filter(|c| {
                if c.expires_at_unix.is_some_and(|exp| exp <= now) {
                    return false;
                }
                match c.status {
                    ActionCardStatus::Pending => true,
                    ActionCardStatus::Snoozed => c.snooze_until_unix.is_none_or(|ts| ts <= now),
                    ActionCardStatus::Approved
                    | ActionCardStatus::Ignored
                    | ActionCardStatus::Executing
                    | ActionCardStatus::Done
                    | ActionCardStatus::Failed
                    | ActionCardStatus::Expired => false,
                }
            })
            .cloned()
            .collect()
    }

    /// Mark due pending/snoozed cards `Expired`; returns how many changed.
    pub fn expire_cards(&self) -> Result<usize> {
        let now = chrono::Utc::now().timestamp();
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = 0;
        for card in &mut g.cards {
            if matches!(
                card.status,
                ActionCardStatus::Pending | ActionCardStatus::Snoozed
            ) && card.expires_at_unix.is_some_and(|exp| exp <= now)
            {
                card.status = ActionCardStatus::Expired;
                changed += 1;
            }
        }
        if changed > 0 {
            self.persist_locked(&g)?;
        }
        Ok(changed)
    }

    /// Reset the no-accept counter for a card's responsibility (approve/open).
    fn note_card_accepted_locked(g: &mut ProactiveState, card_id: &str) {
        let resp_id = g
            .cards
            .iter()
            .find(|c| c.id == card_id)
            .and_then(|c| c.responsibility_id.clone());
        if let Some(rid) = resp_id
            && let Some(resp) = g.responsibilities.iter_mut().find(|r| r.id == rid)
        {
            resp.consecutive_no_accept = 0;
        }
    }

    /// Apply a 1-click user action (`approve` | `open` | `snooze` | `ignore`) to a card.
    pub fn apply_card_action(
        &self,
        card_id: &str,
        action: &str,
        snooze_minutes: Option<i64>,
        ignore_pattern: Option<&str>,
    ) -> Result<Option<ActionCard>> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(idx) = g.cards.iter().position(|c| c.id == card_id) else {
            return Ok(None);
        };
        let now = chrono::Utc::now().timestamp();
        // WEB-9: approve/snooze/ignore are one-shot transitions out
        // of an actionable status only — a replayed action on an
        // already-approved/executing/finished card is refused
        // instead of resurrecting it.
        let actionable = matches!(
            g.cards[idx].status,
            ActionCardStatus::Pending | ActionCardStatus::Snoozed
        );
        match action.trim().to_ascii_lowercase().as_str() {
            "approve" | "execute" => {
                if !actionable {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "action card is not actionable in status {:?} (approve is one-shot)",
                        g.cards[idx].status
                    )));
                }
                g.cards[idx].status = ActionCardStatus::Approved;
                Self::note_card_accepted_locked(&mut g, card_id);
            }
            "open" => {
                Self::note_card_accepted_locked(&mut g, card_id);
            }
            "snooze" | "later" => {
                if !actionable {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "action card is not actionable in status {:?}",
                        g.cards[idx].status
                    )));
                }
                let mins = snooze_minutes.unwrap_or(60).clamp(5, 10_080);
                g.cards[idx].status = ActionCardStatus::Snoozed;
                g.cards[idx].snooze_until_unix = Some(now + mins * 60);
            }
            "ignore" | "mute" => {
                if !actionable {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "action card is not actionable in status {:?}",
                        g.cards[idx].status
                    )));
                }
                g.cards[idx].status = ActionCardStatus::Ignored;
                let pat = ignore_pattern
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| g.cards[idx].title.clone());
                let exists = g.ignored_patterns.iter().any(|row| {
                    row.kind == IgnoredPatternKind::Substring
                        && row.pattern.eq_ignore_ascii_case(&pat)
                });
                if !exists {
                    g.ignored_patterns.push(IgnoredPatternRow {
                        pattern: pat,
                        kind: IgnoredPatternKind::Substring,
                        created_unix: now,
                        hits: 1,
                    });
                }
            }
            other => {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "unknown proactive card action: {other:?}"
                )));
            }
        }
        let updated = g.cards[idx].clone();
        self.persist_locked(&g)?;
        Ok(Some(updated))
    }

    /// Mark a card `Executing` with its execution session id (approve closure).
    /// Only the holder of the `Approved` state wins this transition
    /// (WEB-9): any other status returns `Ok(None)` and the caller
    /// must not spawn an execution turn.
    pub fn mark_card_executing(
        &self,
        card_id: &str,
        execution_session_id: &str,
    ) -> Result<Option<ActionCard>> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(card) = g.cards.iter_mut().find(|c| c.id == card_id) else {
            return Ok(None);
        };
        if card.status != ActionCardStatus::Approved {
            return Ok(None);
        }
        card.status = ActionCardStatus::Executing;
        card.execution_session_id = Some(execution_session_id.to_owned());
        let updated = card.clone();
        self.persist_locked(&g)?;
        Ok(Some(updated))
    }

    /// Record the terminal execution status (`Done` or `Failed`) of a card.
    pub fn set_card_execution_status(
        &self,
        card_id: &str,
        status: ActionCardStatus,
    ) -> Result<Option<ActionCard>> {
        if !matches!(status, ActionCardStatus::Done | ActionCardStatus::Failed) {
            return Err(PrimeCortexError::InvalidInput(
                "card execution status must be done or failed".into(),
            ));
        }
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(card) = g.cards.iter_mut().find(|c| c.id == card_id) else {
            return Ok(None);
        };
        // WEB-9: a terminal status may only be reached from
        // `Executing` — a late completion must not overwrite a
        // card already reaped/ignored/finished.
        if card.status != ActionCardStatus::Executing {
            return Ok(None);
        }
        card.status = status;
        if status == ActionCardStatus::Done {
            card.execution_error = None;
        }
        let updated = card.clone();
        self.persist_locked(&g)?;
        Ok(Some(updated))
    }

    /// Reap cards stuck in `Executing` whose execution session has
    /// no live turn in `live_session_ids` (or none recorded): they
    /// become `Failed` with reason `"interrupted"`. Returns how
    /// many cards were reaped. Called at ticker start and per tick.
    pub fn reap_interrupted_cards(&self, live_session_ids: &HashSet<String>) -> Result<usize> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = 0;
        for card in &mut g.cards {
            if card.status != ActionCardStatus::Executing {
                continue;
            }
            let live = card
                .execution_session_id
                .as_ref()
                .is_some_and(|sid| live_session_ids.contains(sid));
            if !live {
                card.status = ActionCardStatus::Failed;
                card.execution_error = Some("interrupted".to_owned());
                changed += 1;
            }
        }
        if changed > 0 {
            self.persist_locked(&g)?;
        }
        Ok(changed)
    }

    /// Queue an event-driven check (coalesced: at most one per responsibility).
    /// Returns `true` when newly queued.
    pub fn enqueue_event_check(&self, responsibility_id: &str) -> bool {
        let mut q = self
            .pending_event_checks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        q.insert(responsibility_id.to_owned())
    }

    /// Drain queued event checks.
    #[must_use]
    pub fn drain_event_checks(&self) -> Vec<String> {
        let mut q = self
            .pending_event_checks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        q.drain().collect()
    }
}
