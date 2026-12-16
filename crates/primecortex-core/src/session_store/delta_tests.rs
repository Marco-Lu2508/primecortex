//! E3/E17 delta-save tests (T40-C): unchanged rows are not
//! re-put, reorders/edits/truncation stay correct, and a crash
//! mid-save leaves exactly the old transcript.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use primecortex_types::{Message, Session};

use super::api::SessionStore;

fn session() -> Session {
    Session::new_draft("fake", "fake-model", "/tmp")
}

fn messages(n: usize, tag: &str) -> Vec<Message> {
    (0..n)
        .map(|i| Message::user(format!("{tag}-{i}-{}", "x".repeat(200))))
        .collect()
}

fn texts(msgs: &[Message]) -> Vec<String> {
    msgs.iter().map(|m| m.plain_text()).collect()
}

#[test]
fn append_one_rewrites_delta_not_whole_transcript() {
    let store = SessionStore::in_memory().expect("store");
    let s = session();
    let v1 = messages(50, "base");
    store.save(&s, &v1).expect("save v1");
    let before = store.db_handle().stats().expect("stats").total_bytes;
    let mut v2 = v1.clone();
    v2.push(Message::user(format!("appended-{}", "y".repeat(200))));
    store.save(&s, &v2).expect("save v2 (append one)");
    let growth = store
        .db_handle()
        .stats()
        .expect("stats")
        .total_bytes
        .saturating_sub(before);
    // One meta row + one message row, not 51 re-put rows
    // (~15 KiB on the pre-delta code).
    assert!(
        growth < 4096,
        "delta save of one appended message grew the log by {growth} bytes"
    );
    // An identical re-save rewrites at most the meta row.
    let before2 = store.db_handle().stats().expect("stats").total_bytes;
    store.save(&s, &v2).expect("save v2 again");
    let growth2 = store
        .db_handle()
        .stats()
        .expect("stats")
        .total_bytes
        .saturating_sub(before2);
    assert!(
        growth2 < 4096,
        "identical re-save grew the log by {growth2} bytes"
    );
    assert_eq!(texts(&store.load(s.id).expect("load").1), texts(&v2));
}

#[test]
fn delta_save_handles_edit_reorder_and_truncate() {
    let store = SessionStore::in_memory().expect("store");
    let s = session();
    let v1 = messages(5, "v1");
    store.save(&s, &v1).expect("save v1");
    // Edit the middle message only.
    let mut edited = v1.clone();
    edited[2] = Message::user("edited-middle".to_owned());
    store.save(&s, &edited).expect("save edit");
    assert_eq!(texts(&store.load(s.id).expect("load").1), texts(&edited));
    // Reorder the first two messages.
    let mut reordered = edited.clone();
    reordered.swap(0, 1);
    store.save(&s, &reordered).expect("save reorder");
    assert_eq!(texts(&store.load(s.id).expect("load").1), texts(&reordered));
    // Truncate: tail rows past the new end are deleted.
    let truncated: Vec<Message> = reordered[..2].to_vec();
    store.save(&s, &truncated).expect("save truncate");
    let loaded = store.load(s.id).expect("load").1;
    assert_eq!(loaded.len(), 2);
    assert_eq!(texts(&loaded), texts(&truncated));
    // Grow again after truncation.
    let regrown = messages(4, "regrown");
    store.save(&s, &regrown).expect("save regrow");
    assert_eq!(texts(&store.load(s.id).expect("load").1), texts(&regrown));
}

/// Hook that, while armed, physically writes half the frame and
/// then fails — a torn write in the middle of the commit.
struct TornWrite(Arc<AtomicBool>);

impl primecortex_db::IoHook for TornWrite {
    fn on_write(
        &self,
        segment: &std::path::Path,
        offset: u64,
        data: &[u8],
    ) -> Option<std::io::Result<()>> {
        if !self.0.load(Ordering::SeqCst) {
            return None;
        }
        use std::io::{Seek, SeekFrom, Write};
        let mut f = std::fs::OpenOptions::new().write(true).open(segment).ok()?;
        f.seek(SeekFrom::Start(offset)).ok()?;
        f.write_all(&data[..data.len() / 2]).ok()?;
        let _ = f.sync_all();
        Some(Err(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "injected torn write",
        )))
    }
}

#[test]
fn crash_during_delta_save_leaves_old_transcript() {
    // Crash/kill proof for the delta save: the frame write is
    // torn and fails; reopening must show exactly the old
    // transcript (old-or-new atomicity of the single frame). A
    // hypothetical per-row-commit variant would leave a prefix
    // of the new rows behind and fail this test.
    let armed = Arc::new(AtomicBool::new(false));
    let options = primecortex_db::Options::default().io_hook(Arc::new(TornWrite(armed.clone())));
    let dir = std::env::temp_dir().join(format!(
        "pc-delta-crash-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let path = dir.join("store.db");
    let s = session();
    let v1 = messages(8, "stable");
    {
        let store = SessionStore::open_with_options(&path, options).expect("open");
        store.save(&s, &v1).expect("save v1");
        let mut v2 = v1.clone();
        v2[0] = Message::user("replacement-first".to_owned());
        v2.push(Message::user("appended-after-crash".to_owned()));
        armed.store(true, Ordering::SeqCst);
        let result = store.save(&s, &v2);
        armed.store(false, Ordering::SeqCst);
        assert!(result.is_err(), "torn save must fail: {result:?}");
    }
    // Reopen without the hook: on-disk state is exactly v1.
    let store = SessionStore::open(&path).expect("reopen");
    let loaded = store.load(s.id).expect("load after crash").1;
    assert_eq!(texts(&loaded), texts(&v1));
    let _ = std::fs::remove_dir_all(&dir);
}

/// One reflection row for session `sid` (LEARN-13 tests).
fn reflection(sid: &str, text: &str, created_at: i64) -> crate::reflect::Reflection {
    crate::reflect::Reflection {
        session_id: sid.to_owned(),
        trigger: crate::reflect::ReflectionTrigger::Manual,
        text: text.to_owned(),
        evidence_ids: vec![],
        created_at,
    }
}

#[test]
fn reflection_cap_evicts_oldest_of_that_session_only() {
    let store = SessionStore::in_memory().expect("store");
    for i in 0..205 {
        store
            .add_reflection(&reflection("sess-a", &format!("a-{i}"), i))
            .expect("add a");
    }
    store
        .add_reflection(&reflection("sess-b", "b-0", 1))
        .expect("add b");
    store
        .add_reflection(&reflection("sess-b", "b-1", 2))
        .expect("add b");
    let a = store.list_reflections("sess-a", 200).expect("list a");
    assert_eq!(a.len(), 200, "per-session cap");
    assert_eq!(a[0].text, "a-204", "newest first, oldest evicted");
    assert_eq!(
        store.list_reflections("sess-b", 200).expect("list b").len(),
        2
    );
    assert_eq!(store.count_reflections().expect("count"), 202);
}

#[test]
fn corrupt_other_session_reflection_is_never_decoded() {
    // LEARN-13 red/green: session-scoped listing goes through
    // the session index; a garbage row belonging to another
    // session must not break (or be decoded by) the query.
    // Pre-index code scanned+decoded every row and failed here.
    let store = SessionStore::in_memory().expect("store");
    store
        .add_reflection(&reflection("sess-good", "good-reflection", 10))
        .expect("add good");
    let bad_id = store
        .add_reflection(&reflection("sess-bad", "bad-reflection", 11))
        .expect("add bad");
    let key = primecortex_db::Key::new()
        .u64(u64::try_from(bad_id).expect("id"))
        .into_bytes();
    store
        .db_handle()
        .put("reflections", &key, b"not-json-garbage")
        .expect("corrupt put");
    let good = store
        .list_reflections("sess-good", 10)
        .expect("session listing must not decode unrelated row");
    assert_eq!(good.len(), 1);
    assert_eq!(good[0].text, "good-reflection");
}

#[test]
fn ledger_purge_removes_rows_delete_retains_them() {
    // E5: delete retains ledger rows for audit (default);
    // explicit purge_ledger removes them, session gone or not.
    let store = SessionStore::in_memory().expect("store");
    let s = session();
    let sid = s.id.to_string();
    store.save(&s, &[Message::user("hi")]).expect("save");
    store
        .ledger_begin(&sid, 1, &format!("{sid}:1:0"), "shell.run", "args")
        .expect("begin 1");
    store
        .ledger_begin(&sid, 1, &format!("{sid}:1:1"), "fs.write", "args")
        .expect("begin 2");
    store.delete(s.id).expect("delete retains ledger");
    // Rows survive the delete (audit default)...
    assert_eq!(
        store.purge_ledger(s.id).expect("purge after delete"),
        2,
        "both retained rows purged explicitly"
    );
    assert_eq!(store.purge_ledger(s.id).expect("re-purge"), 0);
}
