//! Due computation (interval + cron), deterministic jitter,
//! quiet hours, catch-up and event-check coalescing.
//!
//! Catch-up is structural: [`due_responsibilities`] is a pure
//! predicate over `last_checked_unix`, so any number of missed
//! occurrences collapse into at most one due entry per call (and
//! one run, which stamps `last_checked_unix = now`).

use super::config::ProactiveState;
use super::state::StandingResponsibility;
use super::store::ProactiveStore;
use crate::schedule::{CronSchedule, parse_zone};
use chrono::{DateTime, Timelike};
use chrono_tz::Tz;
use sha2::{Digest, Sha256};

/// Minimum effective interval between checks (seconds).
pub const MIN_EFFECTIVE_INTERVAL_SECS: u64 = 300;
/// Maximum effective interval between checks (seconds).
pub const MAX_EFFECTIVE_INTERVAL_SECS: u64 = 86_400;

/// Effective interval: per-responsibility value when > 0, else the
/// global one, clamped to `300..=86_400`.
#[must_use]
pub fn effective_interval_secs(state: &ProactiveState, resp: &StandingResponsibility) -> u64 {
    let raw = if resp.interval_secs > 0 {
        resp.interval_secs
    } else {
        state.interval_secs
    };
    raw.clamp(MIN_EFFECTIVE_INTERVAL_SECS, MAX_EFFECTIVE_INTERVAL_SECS)
}

/// Deterministic jitter in `[-interval/10, +interval/10]` seconds,
/// derived from the responsibility id and the due-window index.
/// Same input always yields the same jitter.
#[must_use]
pub fn deterministic_jitter_secs(
    responsibility_id: &str,
    window_index: i64,
    interval_secs: u64,
) -> i64 {
    let interval = interval_secs.max(1) as i64;
    let span = (interval / 10).max(1);
    let mut h = Sha256::new();
    h.update(responsibility_id.as_bytes());
    h.update(b"\n");
    h.update(window_index.to_string().as_bytes());
    let digest = h.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    let span_u = span.unsigned_abs();
    let raw = (u64::from_be_bytes(bytes) % (2 * span_u)) as i64;
    raw - span
}

fn zone_or_utc(name: &str) -> Tz {
    use std::str::FromStr as _;
    parse_zone(name).unwrap_or_else(|_| Tz::from_str("UTC").unwrap_or(Tz::UTC))
}

fn local_hour(zone_name: &str, now_unix: i64) -> u32 {
    let Some(dt) = DateTime::from_timestamp(now_unix, 0) else {
        return 0;
    };
    dt.with_timezone(&zone_or_utc(zone_name)).hour()
}

/// Whether `now_unix` falls in the responsibility's quiet hours
/// (local time in its effective zone). `(start, end)` is half-open
/// `[start, end)` and may wrap midnight; `start == end` = never quiet.
#[must_use]
pub fn in_quiet_hours(
    state: &ProactiveState,
    resp: &StandingResponsibility,
    now_unix: i64,
) -> bool {
    let Some((start, end)) = resp.quiet_hours else {
        return false;
    };
    if start == end {
        return false;
    }
    let hour = local_hour(resp.effective_zone(state), now_unix) as i64;
    let (s, e) = (i64::from(start), i64::from(end));
    if s < e {
        hour >= s && hour < e
    } else {
        hour >= s || hour < e
    }
}

fn cron_next_after(
    resp: &StandingResponsibility,
    state: &ProactiveState,
    after_unix: i64,
) -> Option<i64> {
    let expr = resp.cron.as_ref()?;
    let schedule = CronSchedule::parse(expr).ok()?;
    let after = DateTime::from_timestamp(after_unix, 0)?;
    schedule
        .next_after(after, zone_or_utc(resp.effective_zone(state)))
        .ok()
        .map(|dt| dt.timestamp())
}

/// Whether one responsibility is due at `now_unix` (before quiet/paused checks).
#[must_use]
pub fn responsibility_due(
    state: &ProactiveState,
    resp: &StandingResponsibility,
    now_unix: i64,
) -> bool {
    if !resp.enabled || resp.paused_reason.is_some() {
        return false;
    }
    if in_quiet_hours(state, resp, now_unix) {
        return false;
    }
    let interval = effective_interval_secs(state, resp);
    let interval_due = match resp.last_checked_unix {
        None => true,
        Some(last) => {
            let window = last.div_euclid(interval as i64);
            let jitter = deterministic_jitter_secs(&resp.id, window, interval);
            now_unix >= last + interval as i64 + jitter
        }
    };
    if !interval_due {
        return false;
    }
    if resp.cron.is_some() {
        match resp.last_checked_unix {
            None => true,
            Some(last) => match cron_next_after(resp, state, last) {
                Some(next) => next <= now_unix,
                None => false,
            },
        }
    } else {
        true
    }
}

/// All due responsibility ids at `now_unix` (order = state order).
#[must_use]
pub fn due_responsibilities(state: &ProactiveState, now_unix: i64) -> Vec<String> {
    state
        .responsibilities
        .iter()
        .filter(|resp| responsibility_due(state, resp, now_unix))
        .map(|resp| resp.id.clone())
        .collect()
}

/// Next due instant for display (`GET /api/proactive`): max of the
/// interval due time and the next cron occurrence after the last
/// check; `now_unix` when never checked.
#[must_use]
pub fn next_due_unix(
    state: &ProactiveState,
    resp: &StandingResponsibility,
    now_unix: i64,
) -> Option<i64> {
    let Some(last) = resp.last_checked_unix else {
        return Some(now_unix);
    };
    let interval = effective_interval_secs(state, resp);
    let window = last.div_euclid(interval as i64);
    let jitter = deterministic_jitter_secs(&resp.id, window, interval);
    let mut due = last + interval as i64 + jitter;
    if resp.cron.is_some()
        && let Some(next) = cron_next_after(resp, state, last)
    {
        due = due.max(next);
    }
    Some(due)
}

/// Queue an event-driven check for one responsibility (coalesced:
/// at most one queued run per responsibility). Returns `true` when
/// newly queued. Wiring into the routines webhook route is
/// deferred; the ticker drains the queue.
pub fn enqueue_event_check(store: &ProactiveStore, responsibility_id: &str) -> bool {
    store.enqueue_event_check(responsibility_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone as _, Utc};

    fn ts(y: i32, m: u32, d: u32, h: u32, mi: u32, s: u32) -> i64 {
        Utc.with_ymd_and_hms(y, m, d, h, mi, s)
            .single()
            .expect("time")
            .timestamp()
    }

    fn resp(id: &str) -> StandingResponsibility {
        StandingResponsibility {
            id: id.into(),
            title: "t".into(),
            instructions: "i".into(),
            enabled: true,
            last_state_hash: None,
            last_checked_unix: None,
            cron: None,
            zone: "UTC".into(),
            interval_secs: 0,
            tier: "scan".into(),
            daily_token_cap: None,
            tags: Vec::new(),
            quiet_hours: None,
            paused_reason: None,
            consecutive_no_accept: 0,
            daily_tokens_used: 0,
            daily_tokens_day: String::new(),
        }
    }

    #[test]
    fn jitter_is_deterministic_and_bounded() {
        for window in [0_i64, 1, 42, 1_000_000] {
            let a = deterministic_jitter_secs("resp-1", window, 900);
            let b = deterministic_jitter_secs("resp-1", window, 900);
            assert_eq!(a, b);
            assert!((-90..=90).contains(&a), "jitter {a} out of ±10%");
        }
    }

    #[test]
    fn interval_due_and_minimum_clamp() {
        let now = ts(2026, 1, 15, 12, 0, 0);
        let mut state = ProactiveState {
            interval_secs: 900,
            ..Default::default()
        };
        let mut r = resp("r1");
        r.last_checked_unix = Some(now - 200);
        state.responsibilities = vec![r.clone()];
        assert!(due_responsibilities(&state, now).is_empty());
        r.last_checked_unix = Some(now - 2_000);
        state.responsibilities = vec![r];
        assert_eq!(due_responsibilities(&state, now), vec!["r1".to_owned()]);

        // Effective interval is clamped to >= 300 s even if config says 60.
        let mut state = ProactiveState {
            interval_secs: 60,
            ..Default::default()
        };
        let mut r = resp("r2");
        r.last_checked_unix = Some(now - 200);
        state.responsibilities = vec![r.clone()];
        assert!(due_responsibilities(&state, now).is_empty());
        r.last_checked_unix = Some(now - 400);
        state.responsibilities = vec![r];
        assert_eq!(due_responsibilities(&state, now), vec!["r2".to_owned()]);
    }

    #[test]
    fn cron_in_berlin_across_dst_fallback_boundary() {
        // 2026-10-25: Berlin falls back CEST->CET; 02:30 is ambiguous
        // and resolves to the earliest (CEST, UTC+2) = 00:30 UTC.
        let last = ts(2026, 10, 24, 8, 0, 0); // 10:00 CEST
        let mut state = ProactiveState {
            interval_secs: 900,
            ..Default::default()
        };
        let mut r = resp("dst");
        r.zone = "Europe/Berlin".into();
        r.cron = Some("30 2 * * *".into());
        r.last_checked_unix = Some(last);
        state.responsibilities = vec![r.clone()];

        let before = ts(2026, 10, 25, 0, 0, 0); // 02:00 CEST, occurrence ahead
        assert_eq!(
            next_due_unix(&state, &r, before),
            Some(ts(2026, 10, 25, 0, 30, 0))
        );
        assert!(due_responsibilities(&state, before).is_empty());

        let after = ts(2026, 10, 25, 9, 0, 0); // occurrence passed, interval passed
        assert_eq!(due_responsibilities(&state, after), vec!["dst".to_owned()]);
    }

    #[test]
    fn quiet_hours_wrap_midnight_in_zone() {
        let mut state = ProactiveState::default();
        let mut r = resp("q");
        r.zone = "Europe/Berlin".into();
        r.quiet_hours = Some((22, 6));
        // 22:30 UTC = 23:30 Berlin (winter, UTC+1) -> quiet.
        assert!(in_quiet_hours(&state, &r, ts(2026, 1, 15, 22, 30, 0)));
        // 10:00 UTC = 11:00 Berlin -> not quiet.
        assert!(!in_quiet_hours(&state, &r, ts(2026, 1, 15, 10, 0, 0)));
        // 05:30 UTC = 06:30 Berlin -> not quiet (end exclusive).
        assert!(!in_quiet_hours(&state, &r, ts(2026, 1, 15, 5, 30, 0)));
        state.responsibilities = vec![r];
        let due_now = ts(2026, 1, 15, 22, 30, 0);
        assert!(due_responsibilities(&state, due_now).is_empty());
    }

    #[test]
    fn catch_up_collapses_to_single_due_entry() {
        let now = ts(2026, 1, 15, 12, 0, 0);
        let mut state = ProactiveState::default();
        let mut r = resp("old");
        r.last_checked_unix = Some(now - 30 * 86_400);
        state.responsibilities = vec![r];
        assert_eq!(due_responsibilities(&state, now), vec!["old".to_owned()]);
    }

    #[test]
    fn paused_or_disabled_never_due() {
        let now = ts(2026, 1, 15, 12, 0, 0);
        let mut state = ProactiveState::default();
        let mut r = resp("p");
        r.paused_reason = Some("no_accepts_30".into());
        state.responsibilities = vec![r];
        assert!(due_responsibilities(&state, now).is_empty());
    }

    #[test]
    fn event_check_coalesces_until_drained() {
        let store = ProactiveStore::in_memory();
        assert!(enqueue_event_check(&store, "r1"));
        assert!(!enqueue_event_check(&store, "r1"));
        assert_eq!(store.drain_event_checks(), vec!["r1".to_owned()]);
        assert!(store.drain_event_checks().is_empty());
    }
}
