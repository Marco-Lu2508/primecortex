//! Honest `network_idle` tracking from CDP `Network` events.
//!
//! The CDP reader (`conn`) feeds `Network.requestWillBeSent` /
//! `loadingFinished` / `loadingFailed` into one [`NetTrack`] per
//! connection. Idle means: the domain produced events, no request
//! is in flight, and the last event is at least the quiet window
//! ago. When no Network event was ever seen (domain not enabled,
//! or a fake transport), the tracker reports `saw_events == false`
//! and the wait primitive falls back to `readyState === 'complete'`
//! — labelled as a fallback in the result, never as event-based
//! idle. All methods take an explicit `now_ms` so the logic is
//! unit-tested without sleeps.
use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64};

/// Entries older than this are pruned on read: a request that never
/// finishes (long-poll, kept-alive socket handshake) must not wedge
/// idle detection forever. Matches the max wait timeout.
const NET_STALE_MS: u64 = 30_000;

/// Thread-safe in-flight request tracker shared by the CDP reader
/// task and the wait primitive.
#[derive(Debug, Default)]
pub(crate) struct NetTrack {
    in_flight: Mutex<HashMap<String, u64>>,
    last_activity_ms: AtomicU64,
    saw_events: AtomicBool,
}

impl NetTrack {
    /// Record a `requestWillBeSent` for `request_id` at `now_ms`.
    pub(crate) fn on_request_sent(&self, request_id: &str, now_ms: u64) {
        if request_id.is_empty() {
            return;
        }
        self.saw_events.store(true, Ordering::Release);
        self.last_activity_ms.store(now_ms, Ordering::Release);
        if let Ok(mut map) = self.in_flight.lock() {
            map.insert(request_id.to_owned(), now_ms);
        }
    }

    /// Record `loadingFinished`/`loadingFailed`: the request left
    /// the in-flight set and the activity clock restarted.
    pub(crate) fn on_request_done(&self, request_id: &str, now_ms: u64) {
        self.saw_events.store(true, Ordering::Release);
        self.last_activity_ms.store(now_ms, Ordering::Release);
        if let Ok(mut map) = self.in_flight.lock() {
            map.remove(request_id);
        }
    }
}

/// Whether the network is idle at `now_ms` for a quiet window of
/// `idle_ms`. Returns `(idle, via_events)`: `via_events` is true
/// when the verdict came from CDP Network events, false when it is
/// the `ready_state_complete` fallback (no event ever seen).
pub(crate) fn net_is_idle(
    track: &NetTrack,
    idle_ms: u64,
    ready_state_complete: bool,
    now_ms: u64,
) -> (bool, bool) {
    if !track.saw_events.load(Ordering::Acquire) {
        return (ready_state_complete, false);
    }
    let mut stale: Vec<String> = Vec::new();
    let in_flight = match track.in_flight.lock() {
        Ok(map) => {
            for (id, started) in map.iter() {
                if now_ms.saturating_sub(*started) > NET_STALE_MS {
                    stale.push(id.clone());
                }
            }
            map.len() - stale.len()
        }
        Err(_) => usize::MAX,
    };
    if !stale.is_empty()
        && let Ok(mut map) = track.in_flight.lock()
    {
        for id in &stale {
            map.remove(id);
        }
    }
    let last = track.last_activity_ms.load(Ordering::Acquire);
    let quiet = now_ms.saturating_sub(last) >= idle_ms;
    (in_flight == 0 && quiet, true)
}

/// Extract `params.requestId` from a CDP Network event value.
fn request_id_of(val: &serde_json::Value) -> Option<&str> {
    val.pointer("/params/requestId").and_then(|v| v.as_str())
}

/// Feed one `Network.requestWillBeSent` event into `track`.
pub(crate) fn track_sent(track: &NetTrack, val: &serde_json::Value) {
    if let Some(id) = request_id_of(val) {
        track.on_request_sent(id, now_ms());
    }
}

/// Feed one `Network.loadingFinished` event into `track`.
pub(crate) fn track_done(track: &NetTrack, val: &serde_json::Value) {
    if let Some(id) = request_id_of(val) {
        track.on_request_done(id, now_ms());
    }
}

/// Feed the `params` of a `Network.loadingFailed` event into `track`.
pub(crate) fn track_failed_params(track: &NetTrack, params: &serde_json::Value) {
    if let Some(id) = params.get("requestId").and_then(|v| v.as_str()) {
        track.on_request_done(id, now_ms());
    }
}

#[cfg(test)]
#[path = "netidle_tests.rs"]
mod tests;
