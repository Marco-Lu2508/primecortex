//! Loop-engine tests (fake runner only; no network, no real model).

use super::loop_engine::{
    AUTO_PAUSE_REASON, DEEP_RESERVE_TOKENS, DEFAULT_CHECK_TIMEOUT_SECS, ProactiveRunRequest,
    ProactiveRunner, ProactiveRunnerOutcome, SCAN_RESERVE_TOKENS, parse_check_timeout_secs,
    run_responsibility_check, run_responsibility_check_timed,
};
use super::run::ProactiveRunOutcome;
use super::run::ProactiveRunTrigger;
use super::store::ProactiveStore;
use crate::inbox::InboxStore;
use primecortex_types::{PrimeCortexError, Result};
use std::future::Future;
use std::pin::Pin;

use std::sync::atomic::{AtomicUsize, Ordering};

struct FakeRunner {
    text: String,
    tokens: Option<u64>,
    fail: bool,
    calls: AtomicUsize,
    last_had_mutating: std::sync::Mutex<bool>,
    last_system: std::sync::Mutex<String>,
}

impl FakeRunner {
    fn new(text: String, tokens: Option<u64>) -> Self {
        Self {
            text,
            tokens,
            fail: false,
            calls: AtomicUsize::new(0),
            last_had_mutating: std::sync::Mutex::new(false),
            last_system: std::sync::Mutex::new(String::new()),
        }
    }
}

impl ProactiveRunner for FakeRunner {
    fn run_proactive_turn<'a>(
        &'a self,
        request: ProactiveRunRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProactiveRunnerOutcome>> + Send + 'a>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let bad = request
            .tools
            .all_catalog_definitions()
            .iter()
            .any(|d| d.mutates || d.requires_approval);
        if let Ok(mut g) = self.last_had_mutating.lock() {
            *g = bad;
        }
        if let Ok(mut g) = self.last_system.lock() {
            *g = request.system_prompt.clone();
        }
        let text = self.text.clone();
        let tokens = self.tokens;
        let fail = self.fail;
        Box::pin(async move {
            if fail {
                return Err(PrimeCortexError::Storage("fake runner failure".into()));
            }
            Ok(ProactiveRunnerOutcome {
                text,
                tokens_actual: tokens,
                model_used: "fake-model".into(),
            })
        })
    }
}

fn canned(cards_json: &str) -> String {
    format!(r#"{{"cards":[{cards_json}]}}"#)
}

fn setup() -> (ProactiveStore, String) {
    let store = ProactiveStore::in_memory();
    let r = store
        .upsert_responsibility(None, "CI Watcher", "watch ci", true)
        .expect("upsert");
    (store, r.id)
}

#[tokio::test]
async fn loop_happy_path_persists_cards_dedups_and_debits_usage() {
    let (store, rid) = setup();
    let inbox = InboxStore::in_memory();
    let secret = ["sk-", "fakefakefake"].concat();
    let long_excerpt = format!("{} {}", "a".repeat(600), secret);
    let text = canned(&format!(
        r#"{{"title":"CI failed","summary":"clippy failed","priority":"urgent","draft_action":"fix it","sources":[{{"kind":"ci","ref":"run-1","excerpt":{}}}]}}"#,
        serde_json::to_string(&long_excerpt).expect("json str")
    ));
    let secret_in_text = text.clone();
    let runner = FakeRunner::new(text, Some(1234));

    let rec = run_responsibility_check(
        &store,
        &rid,
        &runner,
        Some(&inbox),
        ProactiveRunTrigger::Manual,
    )
    .await
    .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::Cards);
    assert_eq!(rec.cards_created, 1);
    assert_eq!(rec.tokens_reserved, SCAN_RESERVE_TOKENS);
    assert_eq!(rec.tokens_actual, Some(1234));
    assert_eq!(rec.model, "fake-model");

    let snap = store.snapshot();
    assert_eq!(snap.cards.len(), 1);
    assert_eq!(snap.cards[0].run_id, rec.run_id);
    assert_eq!(snap.cards[0].sources.len(), 1);
    assert_eq!(snap.cards[0].sources[0].r#ref, "run-1");
    assert!(snap.cards[0].sources[0].excerpt.chars().count() <= 500);
    assert!(!snap.cards[0].sources[0].excerpt.contains("fakefakefake"));
    let _ = secret_in_text;
    assert_eq!(snap.tokens_used_today, 1234);
    assert_eq!(snap.tokens_reserved_today, 0);
    assert_eq!(snap.runs.len(), 1);
    assert!(snap.responsibilities[0].last_checked_unix.is_some());
    assert_eq!(inbox.list(false).len(), 1);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    assert!(!*runner.last_had_mutating.lock().expect("lock"));
    assert!(
        runner
            .last_system
            .lock()
            .expect("lock")
            .contains("Read and note only")
    );

    // Identical second run: deduped, no new card, usage debited again.
    let rec2 = run_responsibility_check(
        &store,
        &rid,
        &runner,
        Some(&inbox),
        ProactiveRunTrigger::Manual,
    )
    .await
    .expect("run2");
    assert_eq!(rec2.outcome, ProactiveRunOutcome::None);
    assert_eq!(rec2.cards_created, 0);
    let snap = store.snapshot();
    assert_eq!(snap.cards.len(), 1);
    assert_eq!(snap.tokens_used_today, 2468);
    assert_eq!(snap.runs.len(), 2);
}

#[tokio::test]
async fn loop_without_reported_usage_keeps_reservation_spent() {
    let (store, rid) = setup();
    let runner = FakeRunner::new(r#"{"cards":[]}"#.into(), None);
    let rec = run_responsibility_check(&store, &rid, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.tokens_actual, None);
    let snap = store.snapshot();
    assert_eq!(snap.tokens_used_today, SCAN_RESERVE_TOKENS);
    assert_eq!(snap.tokens_reserved_today, 0);
}

#[tokio::test]
async fn loop_budget_gates_global_and_per_responsibility() {
    let (store, rid) = setup();
    let runner = FakeRunner::new(r#"{"cards":[]}"#.into(), Some(10));
    store
        .update_config(Some(true), None, Some(1_000), None)
        .expect("cfg");
    let rec = run_responsibility_check(&store, &rid, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::SkippedBudget);
    assert_eq!(rec.tokens_reserved, 0);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    let snap = store.snapshot();
    assert_eq!(snap.tokens_used_today, 0);
    assert_eq!(snap.tokens_reserved_today, 0);

    // Per-responsibility cap below the deep reserve blocks even with global budget.
    let (store, rid) = setup();
    store
        .upsert_responsibility_ex(
            Some(rid.clone()),
            "CI Watcher",
            "watch ci",
            true,
            None,
            None,
            0,
            "deep".into(),
            Some(8_000),
            Vec::new(),
            None,
        )
        .expect("cap");
    let rec = run_responsibility_check(&store, &rid, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::SkippedBudget);
}

#[tokio::test]
async fn loop_deep_tier_reserves_deep_amount() {
    let store = ProactiveStore::in_memory();
    let r = store
        .upsert_responsibility_ex(
            None,
            "Deep",
            "deep watch",
            true,
            None,
            None,
            0,
            "deep".into(),
            None,
            Vec::new(),
            None,
        )
        .expect("upsert");
    let runner = FakeRunner::new(r#"{"cards":[]}"#.into(), None);
    let rec = run_responsibility_check(&store, &r.id, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.tokens_reserved, DEEP_RESERVE_TOKENS);
    assert_eq!(store.snapshot().tokens_used_today, DEEP_RESERVE_TOKENS);
}

#[tokio::test]
async fn loop_malformed_output_and_runner_error_become_error_records() {
    let (store, rid) = setup();
    let runner = FakeRunner::new("not json at all".into(), Some(50));
    let rec = run_responsibility_check(&store, &rid, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::Error);
    let snap = store.snapshot();
    assert!(snap.cards.is_empty());
    assert_eq!(snap.tokens_used_today, 50);

    let mut failing = FakeRunner::new(String::new(), None);
    failing.fail = true;
    let rec = run_responsibility_check(&store, &rid, &failing, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::Error);
    assert_eq!(rec.tokens_actual, None);
}

#[tokio::test]
async fn loop_quiet_and_paused_skips_spend_nothing() {
    let runner = FakeRunner::new(r#"{"cards":[]}"#.into(), Some(10));
    // Quiet now in Berlin: derive the current Berlin hour in-test.
    let now = chrono::Utc::now();
    let berlin_hour = {
        use chrono::Timelike as _;
        now.with_timezone(&chrono_tz::Europe::Berlin).hour() as u8
    };
    let quiet = (berlin_hour, berlin_hour.wrapping_add(1) % 24);
    let store = ProactiveStore::in_memory();
    let r = store
        .upsert_responsibility_ex(
            None,
            "Quiet",
            "watch",
            true,
            None,
            Some("Europe/Berlin".into()),
            0,
            "scan".into(),
            None,
            Vec::new(),
            Some(quiet),
        )
        .expect("upsert");
    let rec = run_responsibility_check(&store, &r.id, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::SkippedQuiet);
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.snapshot().tokens_used_today, 0);

    let (store, rid) = setup();
    store
        .upsert_responsibility(Some(rid.clone()), "CI Watcher", "watch ci", false)
        .expect("disable");
    let rec = run_responsibility_check(&store, &rid, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::SkippedPaused);
}

#[tokio::test]
async fn loop_auto_pauses_after_30_no_accept_runs_and_resume_clears() {
    let (store, rid) = setup();
    let inbox = InboxStore::in_memory();
    let runner = FakeRunner::new(r#"{"cards":[]}"#.into(), Some(1));
    for _ in 0..30 {
        let rec = run_responsibility_check(
            &store,
            &rid,
            &runner,
            Some(&inbox),
            ProactiveRunTrigger::Manual,
        )
        .await
        .expect("run");
        assert_eq!(rec.outcome, ProactiveRunOutcome::None);
    }
    let snap = store.snapshot();
    let resp = &snap.responsibilities[0];
    assert_eq!(resp.paused_reason.as_deref(), Some(AUTO_PAUSE_REASON));
    assert!(!resp.enabled);
    assert_eq!(resp.consecutive_no_accept, 30);
    assert_eq!(inbox.list(false).len(), 1);

    let rec = run_responsibility_check(
        &store,
        &rid,
        &runner,
        Some(&inbox),
        ProactiveRunTrigger::Manual,
    )
    .await
    .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::SkippedPaused);

    store
        .upsert_responsibility(Some(rid.clone()), "CI Watcher", "watch ci", true)
        .expect("resume");
    let snap = store.snapshot();
    let resp = &snap.responsibilities[0];
    assert_eq!(resp.paused_reason, None);
    assert_eq!(resp.consecutive_no_accept, 0);
    let rec = run_responsibility_check(&store, &rid, &runner, None, ProactiveRunTrigger::Manual)
        .await
        .expect("run");
    assert_eq!(rec.outcome, ProactiveRunOutcome::None);
    assert_eq!(
        store.snapshot().responsibilities[0].consecutive_no_accept,
        1
    );
}

#[tokio::test]
async fn loop_unknown_responsibility_is_error_without_record() {
    let store = ProactiveStore::in_memory();
    let runner = FakeRunner::new(String::new(), None);
    let err =
        run_responsibility_check(&store, "nope", &runner, None, ProactiveRunTrigger::Manual).await;
    assert!(err.is_err());
    assert!(store.snapshot().runs.is_empty());
}

struct HangingRunner;

impl ProactiveRunner for HangingRunner {
    fn run_proactive_turn<'a>(
        &'a self,
        _request: ProactiveRunRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ProactiveRunnerOutcome>> + Send + 'a>> {
        Box::pin(async move { std::future::pending::<Result<ProactiveRunnerOutcome>>().await })
    }
}

#[tokio::test]
async fn loop_hanging_runner_times_out_as_error_and_settles_reserve() {
    let (store, rid) = setup();
    let runner = HangingRunner;
    let rec = run_responsibility_check_timed(
        &store,
        &rid,
        &runner,
        None,
        ProactiveRunTrigger::Manual,
        std::time::Duration::from_millis(50),
    )
    .await
    .expect("run record");
    assert_eq!(rec.outcome, ProactiveRunOutcome::Error);
    assert_eq!(rec.tokens_actual, None);
    assert_eq!(rec.tokens_reserved, SCAN_RESERVE_TOKENS);
    let snap = store.snapshot();
    assert_eq!(snap.tokens_used_today, SCAN_RESERVE_TOKENS);
    assert_eq!(snap.tokens_reserved_today, 0);
    assert_eq!(snap.runs.len(), 1);
    assert_eq!(snap.runs[0].outcome, ProactiveRunOutcome::Error);
}

#[test]
fn check_timeout_parse_defaults_on_missing_invalid_or_zero() {
    let default = std::time::Duration::from_secs(DEFAULT_CHECK_TIMEOUT_SECS);
    assert_eq!(parse_check_timeout_secs(None), default);
    assert_eq!(parse_check_timeout_secs(Some("junk")), default);
    assert_eq!(parse_check_timeout_secs(Some("0")), default);
    assert_eq!(
        parse_check_timeout_secs(Some("42")),
        std::time::Duration::from_secs(42)
    );
}
