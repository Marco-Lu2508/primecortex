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
