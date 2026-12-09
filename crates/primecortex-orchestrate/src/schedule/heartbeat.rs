//! Heartbeats: periodic re-entry points for unsupervised autonomy.
//!
//! Prime-style `/heartbeat` (Blueprint §1, §2.7): a heartbeat is a
//! recurring prompt the agent wakes with on an interval — the primitive
//! behind scheduled goals and idle self-checks. Phase 1 models it as
//! pure data (`Heartbeat` + `next_due` math); the ticker that fires
//! prompts is a later wave, exactly like [`super::JobRegistry`].
//!
//! A heartbeat with `enabled == false` never fires. `prompt` feeds the
//! agent when due; `context_from` optionally chains the last output of
//! another job/heartbeat into the wake-up (same convention as jobs).

use chrono::{DateTime, Utc};
use std::time::Duration;

/// Minimum heartbeat interval (guards against busy-loop ticks).
pub const MIN_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);

/// One periodic wake-up definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heartbeat {
    /// Stable id (file/config key in later waves).
    pub id: String,
    /// Prompt handed to the agent on each wake.
    pub prompt: String,
    /// Wake interval.
    pub interval: Duration,
    /// Whether this heartbeat fires at all.
    pub enabled: bool,
    /// Optional id of a job/heartbeat whose last output is injected.
    pub context_from: Option<String>,
}

impl Heartbeat {
    /// A heartbeat waking every `interval` with `prompt`.
    ///
    /// # Panics
    ///
    /// Does not panic; intervals below [`MIN_HEARTBEAT_INTERVAL`] are
    /// clamped to the minimum.
    #[must_use]
    pub fn new(id: impl Into<String>, prompt: impl Into<String>, interval: Duration) -> Self {
        Self {
            id: id.into(),
            prompt: prompt.into(),
            interval: interval.max(MIN_HEARTBEAT_INTERVAL),
            enabled: true,
            context_from: None,
        }
    }

    /// Next wake time after `last` (or after `now` when never woken).
    ///
    /// Returns `None` when disabled. When the heartbeat is overdue
    /// (more than one interval past `last`), the next wake is `now`
    /// itself — callers should fire once and re-anchor, never burst-fire
    /// catch-up wakes for missed intervals.
    #[must_use]
    pub fn next_due(
        &self,
        last: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        if !self.enabled {
            return None;
        }
        let interval_secs = i64::try_from(self.interval.as_secs()).unwrap_or(i64::MAX);
        match last {
            None => Some(now),
            Some(last_at) => {
                let due_at = last_at
                    + chrono::Duration::seconds(interval_secs)
                    + chrono::Duration::nanoseconds(i64::from(self.interval.subsec_nanos()));
                if due_at <= now {
                    Some(now)
                } else {
                    Some(due_at)
                }
            }
        }
    }

    /// Whether this heartbeat should fire at `now` given its last wake.
    #[must_use]
    pub fn is_due(&self, last: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
        self.next_due(last, now).is_some_and(|due| due <= now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    fn utc(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 15, h, m, s)
            .single()
            .expect("test time")
    }

    #[test]
    fn never_woken_is_due_immediately() {
        let hb = Heartbeat::new("hb", "check goals", Duration::from_secs(300));
        assert!(hb.is_due(None, utc(10, 0, 0)));
        assert_eq!(hb.next_due(None, utc(10, 0, 0)), Some(utc(10, 0, 0)));
    }

    #[test]
    fn due_after_interval_elapses() {
        let hb = Heartbeat::new("hb", "check goals", Duration::from_secs(300));
        let last = utc(10, 0, 0);
        assert!(!hb.is_due(Some(last), utc(10, 4, 59)));
        assert!(hb.is_due(Some(last), utc(10, 5, 0)));
        assert_eq!(hb.next_due(Some(last), utc(10, 2, 0)), Some(utc(10, 5, 0)));
    }

    #[test]
    fn overdue_fires_once_at_now() {
        let hb = Heartbeat::new("hb", "check goals", Duration::from_secs(60));
        let last = utc(9, 0, 0);
        let now = utc(12, 0, 0);
        assert_eq!(hb.next_due(Some(last), now), Some(now));
    }

    #[test]
    fn disabled_never_fires() {
        let mut hb = Heartbeat::new("hb", "check goals", Duration::from_secs(60));
        hb.enabled = false;
        assert!(!hb.is_due(None, utc(10, 0, 0)));
        assert_eq!(hb.next_due(None, utc(10, 0, 0)), None);
    }

    #[test]
    fn subminimum_interval_is_clamped() {
        let hb = Heartbeat::new("hb", "x", Duration::ZERO);
        assert_eq!(hb.interval, MIN_HEARTBEAT_INTERVAL);
    }
}
