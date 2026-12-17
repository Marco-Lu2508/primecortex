//! T58 sequence/recency proofs: per-scope sequence numbers,
//! recent window, recency-aware ranking, age labels.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use primecortex_core::{
    Episode, EpisodeOutcome, EpisodesMode, retrieve_episodes_window, store_episode,
};
use primecortex_memory::MemoryStore;

fn tmp_cwd(tag: &str) -> String {
    let d = std::env::temp_dir().join(format!("pc-t58-{tag}-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&d);
    d.to_string_lossy().into_owned()
}

fn ep(session: &str, request: &str, feedback: &str, outcome: EpisodeOutcome, at: i64) -> Episode {
    Episode {
        session_id: session.to_owned(),
        workspace_scope: String::new(),
        request: request.to_owned(),
        attempt: "attempt".to_owned(),
        outcome,
        judged: None,
        feedback: feedback.to_owned(),
        recorded_at: at,
        seq: None,
    }
}

#[test]
fn sequence_numbers_increase_and_backfill_old_rows() {
    let memory = MemoryStore::in_memory().expect("memory");
    let cwd = tmp_cwd("seq");
    for i in 0..3 {
        store_episode(
            &memory,
            &cwd,
            &ep(
                &format!("s{i}"),
                "request text",
                "feedback text",
                EpisodeOutcome::Passed,
                i,
            ),
        )
        .expect("store");
    }
    let all = memory.all_episodes(&cwd).expect("all");
    assert_eq!(all.len(), 3, "{all:?}");
    let seqs: Vec<Option<i64>> = all.iter().map(|e| e.seq).collect();
    assert!(seqs.iter().all(|s| s.is_some()), "seq assigned: {seqs:?}");
    assert!(
        seqs[0] < seqs[1] && seqs[1] < seqs[2],
        "monotonic: {seqs:?}"
    );
    let cur = memory.scope_sequence(&cwd).expect("cur");
    assert_eq!(
        cur,
        seqs[2].expect("last") + 1,
        "current = last+1: {cur} vs {seqs:?}"
    );
    // Store again (idempotent): sequence must not advance twice.
    store_episode(
        &memory,
        &cwd,
        &ep(
            "s2",
            "request text",
            "feedback text",
            EpisodeOutcome::Passed,
            2,
        ),
    )
    .expect("again");
    assert_eq!(memory.scope_sequence(&cwd).expect("cur2"), cur);
}

#[test]
fn recent_window_dedupes_and_ranks_by_sequence_age() {
    let memory = MemoryStore::in_memory().expect("memory");
    let cwd = tmp_cwd("win");
    // 6 episodes: s0 irrelevant old, s5 most recent + similar.
    for i in 0..6 {
        let (req, fb, out) = if i == 0 {
            ("cafe menu today?", "menu feedback", EpisodeOutcome::Passed)
        } else if i == 5 {
            (
                "Which column holds the order total in dollars?",
                "INCORRECT use total_cents cents",
                EpisodeOutcome::Failed,
            )
        } else {
            (
                "unrelated request about reviews",
                "review feedback",
                EpisodeOutcome::Passed,
            )
        };
        store_episode(&memory, &cwd, &ep(&format!("w{i}"), req, fb, out, i)).expect("store");
    }
    let now = 100;
    let hits = retrieve_episodes_window(
        &memory,
        &cwd,
        "Which column holds the order total?",
        "w-current",
        EpisodesMode::Auto,
        2,
        4,
        1500,
        now,
    )
    .expect("retrieve");
    // Recent window includes w5,w4,w3,w2 (R=4) deduped with similar top-2.
    let ids: Vec<&str> = hits.iter().map(|e| e.session_id.as_str()).collect();
    assert!(ids.contains(&"w5"), "most recent in window: {ids:?}");
    assert!(ids.contains(&"w4"), "recent window row: {ids:?}");
    // Chronological render order is by seq ascending within window block.
    let seqs: Vec<i64> = hits.iter().map(|e| e.seq.unwrap_or(0)).collect();
    let mut sorted = seqs.clone();
    sorted.sort_unstable();
    assert_eq!(seqs, sorted, "chronological: {seqs:?}");
}
