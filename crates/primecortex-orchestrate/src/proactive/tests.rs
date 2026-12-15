//! Migrated store/state tests (v1 compat, dedup, ignore, budget).

use super::config::ProactiveState;
use super::state::{IgnoredPatternKind, ProactivePriority, sanitize_excerpt};
use super::store::ProactiveStore;
use crate::inbox::InboxStore;
use uuid::Uuid;

#[test]
fn v1_state_loads_losslessly_into_v2() {
    let v1 = r#"{
        "enabled": true,
        "interval_secs": 900,
        "daily_token_budget": 50000,
        "tokens_used_today": 42,
        "budget_day": "2026-01-01",
        "responsibilities": [{
            "id": "r1", "title": "CI", "instructions": "watch ci",
            "enabled": true, "last_state_hash": "abc", "last_checked_unix": 100
        }],
        "cards": [{
            "id": "c1", "responsibility_id": "r1", "title": "T", "summary": "S",
            "priority": "action", "draft_action": "do", "state_hash": "h",
            "status": "pending", "snooze_until_unix": null, "created_at_unix": 99
        }],
        "ignored_patterns": ["dependabot", "newsletter"],
        "gateway_targets": []
    }"#;
    let state: ProactiveState = serde_json::from_str(v1).expect("v1 parse");
    assert!(state.enabled);
    assert_eq!(state.tokens_used_today, 42);
    assert_eq!(state.tokens_reserved_today, 0);
    assert_eq!(state.default_zone, "UTC");
    assert_eq!(state.runs.len(), 0);
    let resp = &state.responsibilities[0];
    assert_eq!(resp.last_state_hash.as_deref(), Some("abc"));
    assert_eq!(resp.cron, None);
    assert_eq!(resp.tier, "scan");
    assert_eq!(resp.effective_zone(&state), "UTC");
    let card = &state.cards[0];
    assert_eq!(card.run_id, "");
    assert!(card.sources.is_empty());
    assert_eq!(card.execution_session_id, None);
    assert_eq!(state.ignored_patterns.len(), 2);
    assert_eq!(state.ignored_patterns[0].pattern, "dependabot");
    assert_eq!(
        state.ignored_patterns[0].kind,
        IgnoredPatternKind::Substring
    );
    assert_eq!(state.ignored_patterns[0].hits, 1);
    assert!(state.ignored_patterns[0].matches("Dependabot bump", "x"));
    let out = serde_json::to_string(&state).expect("ser");
    assert!(out.contains("\"pattern\":\"dependabot\""), "{out}");
}

#[test]
fn proactive_defaults_to_disabled_zero_solo_cost() {
    let store = ProactiveStore::in_memory();
    let snap = store.snapshot();
    assert!(!snap.enabled);
    assert!(snap.responsibilities.is_empty());
    assert!(snap.cards.is_empty());
}

#[test]
fn proactive_state_hash_deduplication_ignore_preferences_and_daily_budget() {
    let tmp = std::env::temp_dir().join(format!("pc-proactive-{}", Uuid::new_v4()));
    let store = ProactiveStore::open(&tmp).expect("open");
    let inbox = InboxStore::in_memory();

    let r = store
        .upsert_responsibility(None, "CI Watcher", "Check failed GitHub Actions", true)
        .expect("upsert");

    let c1 = store
        .push_action_card(
            Some(&r.id),
            "CI failed on main",
            "clippy lint failed in provider crate",
            ProactivePriority::Urgent,
            "Fix the clippy warning in provider crate",
            Some(&inbox),
        )
        .expect("push")
        .expect("first card created");
    assert_eq!(inbox.list(false).len(), 1);

    let dup = store
        .push_action_card(
            Some(&r.id),
            "CI failed on main",
            "clippy lint failed in provider crate",
            ProactivePriority::Urgent,
            "Fix the clippy warning",
            Some(&inbox),
        )
        .expect("push dup");
    assert!(dup.is_none());
    assert_eq!(inbox.list(false).len(), 1);

    store
        .apply_card_action(&c1.id, "snooze", Some(120), None)
        .expect("snooze");
    assert!(store.list_active_cards().is_empty());

    let c2 = store
        .push_action_card(
            Some(&r.id),
            "Dependabot bump available",
            "minor patch version available",
            ProactivePriority::Digest,
            "Review bump",
            None,
        )
        .expect("push c2")
        .expect("c2 created");
    store
        .apply_card_action(&c2.id, "ignore", None, Some("dependabot"))
        .expect("ignore");
    let c3 = store
        .push_action_card(
            Some(&r.id),
            "Dependabot bump available (v2)",
            "another minor patch",
            ProactivePriority::Digest,
            "Review bump",
            None,
        )
        .expect("push c3");
    assert!(c3.is_none());
    assert_eq!(store.snapshot().ignored_patterns[0].hits, 2);

    store
        .update_config(Some(true), None, Some(1_000), None)
        .expect("cfg");
    assert!(store.has_budget());
    store.record_token_usage(1_000).expect("usage");
    assert!(!store.has_budget());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn sanitize_excerpt_redacts_and_truncates() {
    let secret = ["sk-", "fakefakefake"].concat();
    let raw = format!("key {} {}", secret, "a".repeat(600));
    let out = sanitize_excerpt(&raw);
    assert!(!out.contains("fakefakefake"));
    assert!(out.chars().count() <= 500);
}

#[test]
fn reaper_fails_executing_cards_without_live_turn() {
    let tmp = std::env::temp_dir().join(format!("pc-proactive-reap-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).expect("mkdir");
    let fixture = r#"{
        "enabled": true,
        "cards": [
            {"id":"dead","responsibility_id":null,"title":"Dead","summary":"s",
             "priority":"action","draft_action":"do","state_hash":"h1",
             "status":"executing","created_at_unix":1,"run_id":"r",
             "execution_session_id":"dead-session"},
            {"id":"live","responsibility_id":null,"title":"Live","summary":"s",
             "priority":"action","draft_action":"do","state_hash":"h2",
             "status":"executing","created_at_unix":1,"run_id":"r",
             "execution_session_id":"live-session"},
            {"id":"orphan","responsibility_id":null,"title":"Orphan","summary":"s",
             "priority":"action","draft_action":"do","state_hash":"h3",
             "status":"executing","created_at_unix":1,"run_id":"r"},
            {"id":"pending","responsibility_id":null,"title":"Pending","summary":"s",
             "priority":"action","draft_action":"do","state_hash":"h4",
             "status":"pending","created_at_unix":1,"run_id":"r"}
        ]
    }"#;
    std::fs::write(tmp.join("proactive.json"), fixture).expect("write fixture");
    let store = ProactiveStore::open(&tmp).expect("open");
    let live: std::collections::HashSet<String> = ["live-session".to_owned()].into_iter().collect();
    assert_eq!(store.reap_interrupted_cards(&live).expect("reap"), 2);
    let snap = store.snapshot();
    let by_id = |id: &str| snap.cards.iter().find(|c| c.id == id).expect("card");
    assert_eq!(by_id("dead").status, super::state::ActionCardStatus::Failed);
    assert_eq!(
        by_id("dead").execution_error.as_deref(),
        Some("interrupted")
    );
    assert_eq!(
        by_id("orphan").status,
        super::state::ActionCardStatus::Failed
    );
    assert_eq!(
        by_id("live").status,
        super::state::ActionCardStatus::Executing
    );
    assert_eq!(
        by_id("pending").status,
        super::state::ActionCardStatus::Pending
    );
    // Idempotent: live card still executing, nothing left to reap.
    assert_eq!(store.reap_interrupted_cards(&live).expect("reap2"), 0);
    let _ = std::fs::remove_dir_all(&tmp);
}
