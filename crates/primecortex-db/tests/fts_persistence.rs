//! Full-text index across the T1B persistence paths: snapshot,
//! writes after the snapshot (tail), compaction and reopen must
//! keep FTS results identical (no lost doc, no resurrected delete).

use primecortex_db::fts::FtsMode;
use primecortex_db::{Db, FtsDef, Options, TableDef};

fn plain_text(value: &[u8]) -> String {
    String::from_utf8_lossy(value).into_owned()
}

#[test]
fn fts_survives_snapshot_compaction_and_reopen() {
    let dir = std::env::temp_dir().join(format!("pcx-fts-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
            .unwrap();
        for i in 0..200u32 {
            let text = format!("document number {i} about compaction and snapshots");
            db.put("docs", format!("k{i:04}").as_bytes(), text.as_bytes())
                .unwrap();
        }
        db.put("docs", b"special", "a unique zebra word".as_bytes())
            .unwrap();
        db.delete("docs", b"k0001").unwrap();
        db.snapshot().unwrap();
        db.put("docs", b"tail", "zebra after the snapshot".as_bytes())
            .unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "before reopen: {hits:?}");
    }
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
            .unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "after reopen with snapshot: {hits:?}");
        let gone = db
            .search_text("docs", "number 1", FtsMode::And, None, 500)
            .unwrap();
        assert!(
            !gone.iter().any(|(k, _)| k == b"k0001"),
            "deleted doc resurrected"
        );
        db.compact().unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "after compaction: {hits:?}");
    }
    {
        let db = Db::open(&dir, Options::default()).unwrap();
        db.define(TableDef::new("docs").with_fts(FtsDef::new(plain_text)))
            .unwrap();
        let hits = db
            .search_text("docs", "zebra", FtsMode::Or, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 2, "after compaction + reopen: {hits:?}");
        let all = db
            .search_text("docs", "document", FtsMode::Or, None, 1000)
            .unwrap();
        assert_eq!(all.len(), 199, "200 docs minus one delete");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
