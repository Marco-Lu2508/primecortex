//! F5 lease/heartbeat tests (see `schedule_lease`).
use super::*;
use crate::{SCHEDULE_FILE_NAME, deny_all_approver, open_job_registry, run_due_once};
use primecortex_orchestrate::{Heartbeat, NewJob};
use primecortex_provider::fake::FakeProvider;
use std::sync::Arc;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-f5-{tag}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

fn t0() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::<chrono::Utc>::from_timestamp(1_700_000_000, 0).expect("t0")
}

#[tokio::test]
async fn two_tickers_one_store_fire_slot_once() {
    let dir = temp_dir("lease");
    let reg = open_job_registry(&dir).expect("registry");
    let job = reg
        .create(NewJob::new(
            "every-sec",
            "* * * * * *",
            "UTC",
            "tick prompt",
        ))
        .await
        .expect("create job");
    let now = t0() + chrono::Duration::seconds(45);
    let make_cfg = |store: Arc<FileJobStore>| {
        let mut cfg = TickerConfig::new(
            Arc::new(FakeProvider::text_only("ready")),
            Arc::new(primecortex_tools::builtin_registry()),
            primecortex_core::AgentConfig::default(),
            deny_all_approver(),
            "/tmp",
            Duration::from_secs(30),
        )
        .with_previous_tick_store(store);
        cfg.previous_tick = Some(t0());
        cfg
    };
    let path = dir.join(SCHEDULE_FILE_NAME);
    let fired_a = run_due_once(
        &reg,
        &make_cfg(FileJobStore::load(&path).expect("store a")),
        now,
    )
    .await
    .expect("ticker a");
    let fired_b = run_due_once(
        &reg,
        &make_cfg(FileJobStore::load(&path).expect("store b")),
        now,
    )
    .await
    .expect("ticker b");
    assert_eq!(fired_a.len(), 1, "first ticker fires: {fired_a:?}");
    assert_eq!(
        fired_b.len(),
        0,
        "second ticker must not re-fire: {fired_b:?}"
    );
    let runs = reg.runs_for(&job.id).await.expect("runs");
    assert_eq!(runs.len(), 1, "exactly one recorded run: {runs:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claim_slot_blocks_until_ttl_expires() {
    let dir = temp_dir("ttl");
    let path = dir.join(SCHEDULE_FILE_NAME);
    let a = FileJobStore::load(&path).expect("a");
    let b = FileJobStore::load(&path).expect("b");
    let ttl = Duration::from_secs(60);
    assert!(a.claim_slot("job", "slot", t0(), ttl).expect("claim 1"));
    assert!(
        !b.claim_slot("job", "slot", t0(), ttl)
            .expect("claim 2 blocked")
    );
    let later = t0() + chrono::Duration::seconds(61);
    assert!(
        b.claim_slot("job", "slot", later, ttl)
            .expect("reclaim after ttl")
    );
    assert!(
        b.claim_slot("job", "other", later, ttl)
            .expect("other slot free")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn heartbeat_anchor_survives_reopen() {
    let dir = temp_dir("hb");
    let path = dir.join(SCHEDULE_FILE_NAME);
    let store = FileJobStore::load(&path).expect("load");
    assert_eq!(store.heartbeat_last().expect("none yet"), None);
    store.set_heartbeat_last(t0()).expect("set");
    let reloaded = FileJobStore::load(&path).expect("reload");
    assert_eq!(reloaded.heartbeat_last().expect("get"), Some(t0()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn heartbeat_wake_claimed_once_across_tickers() {
    let dir = temp_dir("hbwake");
    let path = dir.join(SCHEDULE_FILE_NAME);
    let make_cfg = |store: Arc<FileJobStore>| {
        TickerConfig::new(
            Arc::new(FakeProvider::text_only("ready")),
            Arc::new(primecortex_tools::builtin_registry()),
            primecortex_core::AgentConfig::default(),
            deny_all_approver(),
            "/tmp",
            Duration::from_secs(30),
        )
        .with_heartbeat(Some(Heartbeat::new(
            "hb1",
            "check goals",
            Duration::from_secs(60),
        )))
        .with_previous_tick_store(store)
    };
    let cfg_a = make_cfg(FileJobStore::load(&path).expect("a"));
    let (fired, adopt) = fire_heartbeat_claimed(&cfg_a, t0()).await.expect("fire a");
    assert!(fired.is_some(), "first ticker fires the wake");
    assert_eq!(adopt, None);
    // Persisted anchor survives for the next ticker process.
    let check = FileJobStore::load(&path).expect("check");
    assert_eq!(check.heartbeat_last().expect("anchor"), Some(t0()));
    // Second ticker, fresh in-memory state, same wake slot:
    // must not fire again, and adopts the persisted anchor.
    let cfg_b = make_cfg(FileJobStore::load(&path).expect("b"));
    let (fired_b, adopt_b) = fire_heartbeat_claimed(&cfg_b, t0()).await.expect("fire b");
    assert!(fired_b.is_none(), "claimed wake must not double-fire");
    assert_eq!(adopt_b, Some(t0()));
    let _ = std::fs::remove_dir_all(&dir);
}
