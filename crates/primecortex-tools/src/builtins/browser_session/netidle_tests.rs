//! Pure `NetTrack` tests: event-driven idle verdicts with explicit
//! timestamps (no sleeps, no browser).
use super::netidle::{NetTrack, net_is_idle};

#[test]
fn idle_requires_events_quiet_window_and_no_in_flight() {
    let track = NetTrack::default();
    // No event ever seen: fallback to readyState, labelled as such.
    assert_eq!(net_is_idle(&track, 300, true, 1_000), (true, false));
    assert_eq!(net_is_idle(&track, 300, false, 1_000), (false, false));

    track.on_request_sent("r1", 1_000);
    // In flight: not idle even though readyState is complete.
    assert_eq!(net_is_idle(&track, 300, true, 5_000), (false, true));
    track.on_request_done("r1", 2_000);
    // Finished but quiet window (300 ms) not yet elapsed.
    assert_eq!(net_is_idle(&track, 300, true, 2_100), (false, true));
    // Quiet window elapsed, nothing in flight: idle via events,
    // regardless of readyState.
    assert_eq!(net_is_idle(&track, 300, false, 2_400), (true, true));
}

#[test]
fn stale_request_is_pruned_so_idle_can_settle() {
    let track = NetTrack::default();
    track.on_request_sent("stuck", 0);
    // 30 s stale bound passed: pruned, quiet since t=0.
    assert_eq!(net_is_idle(&track, 300, false, 31_000), (true, true));
}

#[test]
fn done_for_unknown_id_still_counts_as_activity() {
    let track = NetTrack::default();
    track.on_request_done("ghost", 10_000);
    assert_eq!(net_is_idle(&track, 300, true, 10_100), (false, true));
    assert_eq!(net_is_idle(&track, 300, true, 10_400), (true, true));
}
