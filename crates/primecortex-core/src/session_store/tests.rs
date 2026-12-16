//! Session-store tests (moved from the pre-split single file).

#[allow(clippy::module_inception)]
mod tests {
    use super::super::*;
    use primecortex_types::{ContentPart, Role};
    use primecortex_types::{Message, PrimeCortexError, Session};

    fn session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    fn transcript() -> Vec<Message> {
        use serde_json::json;
        vec![
            Message::user("hello"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentPart::Text {
                        text: "hi there".into(),
                    },
                    ContentPart::ToolCall {
                        id: "c1".into(),
                        name: "fs.read".into(),
                        arguments: json!({"path": "a.txt"}),
                    },
                    ContentPart::Thinking {
                        text: "reasoning".into(),
                    },
                ],
            },
            Message {
                role: Role::Tool,
                content: vec![ContentPart::ToolResult {
                    tool_call_id: "c1".into(),
                    name: "fs.read".into(),
                    content: json!({"ok": true}),
                    is_error: false,
                }],
            },
            Message::user("thanks"),
        ]
    }

    #[test]
    fn roundtrip_preserves_exact_messages() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        let msgs = transcript();
        store.save(&s, &msgs).expect("save");
        let (loaded, back) = store.load(s.id).expect("load");
        assert_eq!(loaded.id, s.id);
        assert_eq!(loaded.provider, "fake");
        assert_eq!(back, msgs, "message JSON must round-trip exactly");
    }

    #[test]
    fn save_replaces_transcript() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        store.save(&s, &transcript()).expect("save1");
        store
            .save(&s, &[Message::user("only this")])
            .expect("save2");
        let (_, back) = store.load(s.id).expect("load");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].plain_text(), "only this");
    }

    #[test]
    fn list_orders_newest_first_and_delete_removes() {
        let store = SessionStore::in_memory().expect("store");
        let a = session();
        let mut b = session();
        b.updated_at = a.updated_at + 10;
        store.save(&a, &[]).expect("save a");
        store.save(&b, &[]).expect("save b");
        let listed = store.list().expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, b.id);
        store.delete(a.id).expect("delete");
        assert_eq!(store.list().expect("list").len(), 1);
        assert!(matches!(
            store.load(a.id),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(matches!(
            store.delete(a.id),
            Err(PrimeCortexError::NotFound(_))
        ));
    }

    #[test]
    fn fork_copies_prefix_and_leaves_parent_untouched() {
        let store = SessionStore::in_memory().expect("store");
        let s = session();
        let msgs = transcript();
        store.save(&s, &msgs).expect("save");
        let (child, copied) = store.fork(s.id, Some(1)).expect("fork");
        assert_ne!(child.id, s.id);
        assert_eq!(copied.len(), 2);
        assert_eq!(copied, msgs[..2].to_vec());
        let (_, parent_back) = store.load(s.id).expect("load parent");
        assert_eq!(parent_back, msgs, "parent must be untouched");
        let (_, child_back) = store.load(child.id).expect("load child");
        assert_eq!(child_back, copied);
        // Fork without index copies everything.
        let (_, full) = store.fork(s.id, None).expect("fork full");
        assert_eq!(full.len(), msgs.len());
        // Index past the end clamps to the full transcript.
        let (_, clamped) = store.fork(s.id, Some(999)).expect("fork clamp");
        assert_eq!(clamped.len(), msgs.len());
    }

    #[test]
    fn resume_unknown_is_not_found() {
        let store = SessionStore::in_memory().expect("store");
        assert!(matches!(
            store.resume(uuid::Uuid::new_v4()),
            Err(PrimeCortexError::NotFound(_))
        ));
    }

    fn injection_row(
        session: &str,
        turn: i64,
        step: i64,
        kind: &str,
        item: &str,
        chars: i64,
        included: bool,
    ) -> TurnInjection {
        TurnInjection {
            seq: 0,
            session_id: session.to_owned(),
            turn_index: turn,
            step,
            kind: kind.to_owned(),
            item_id: item.to_owned(),
            chars,
            provenance: INJECTION_PROVENANCE_STORE.to_owned(),
            included,
            created_at: 0,
        }
    }

    #[test]
    fn turn_injections_roundtrip_filter_and_drop_rows() {
        let store = SessionStore::in_memory().expect("store");
        assert!(
            store.turn_injections("s-unknown").expect("read").is_empty(),
            "unknown session reads empty, never errors"
        );
        assert_eq!(
            store.record_turn_injections(&[]).expect("empty batch"),
            0,
            "empty batch writes nothing"
        );
        let rows = vec![
            injection_row("s-1", 1, 0, "preference", "pref-1", 42, true),
            injection_row("s-1", 1, 0, "playbook", "pb-1", 30, false),
            injection_row("s-2", 3, 2, "skill", "deploy", 99, true),
        ];
        assert_eq!(store.record_turn_injections(&rows).expect("write"), 3);
        let back = store.turn_injections("s-1").expect("read s-1");
        assert_eq!(back.len(), 2, "only the session's own rows: {back:?}");
        assert_eq!(back[0].item_id, "pref-1");
        assert!(back[0].included && back[0].chars == 42 && back[0].step == 0);
        assert_eq!(back[0].provenance, INJECTION_PROVENANCE_STORE);
        assert!(back[0].seq > 0 && back[0].created_at > 0, "store-assigned");
        assert!(
            !back[1].included && back[1].kind == "playbook",
            "budget-dropped row round-trips as not included: {back:?}"
        );
        assert_eq!(store.turn_injections("s-2").expect("read s-2").len(), 1);
        // Validation: empty ids and negative coordinates are refused
        // before anything is written.
        let mut bad = injection_row("s-1", 1, 0, "skill", "", 1, true);
        assert!(store.record_turn_injections(&[bad.clone()]).is_err());
        bad.item_id = "x".to_owned();
        bad.step = -1;
        assert!(store.record_turn_injections(&[bad]).is_err());
        assert_eq!(
            store.turn_injections("s-1").expect("reread").len(),
            2,
            "rejected batches wrote nothing"
        );
    }

    #[test]
    fn turn_injections_persist_across_reopen_and_delete_cleans() {
        let dir = std::env::temp_dir().join(format!(
            "pc-inject-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = session();
        let sid = s.id.to_string();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &transcript()).expect("save");
            let rows = vec![
                injection_row(&sid, 1, 0, "recall", "mem-1", 17, true),
                injection_row(&sid, 1, 1, "recall", "mem-1", 17, true),
            ];
            assert_eq!(store.record_turn_injections(&rows).expect("write"), 2);
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            let back = store.turn_injections(&sid).expect("read after reopen");
            assert_eq!(back.len(), 2, "per-call rows survive reopen: {back:?}");
            assert_eq!((back[0].step, back[1].step), (0, 1));
            assert!(back.iter().all(|r| r.item_id == "mem-1" && r.included));
            store.delete(s.id).expect("delete");
            assert!(
                store
                    .turn_injections(&sid)
                    .expect("read after delete")
                    .is_empty(),
                "delete removes the session's injection rows"
            );
        }
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }
    }

    #[test]
    fn persists_across_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "pc-session-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = session();
        let msgs = transcript();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &msgs).expect("save");
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            let (_, back) = store.load(s.id).expect("load");
            assert_eq!(back, msgs);
        }
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }
    }

    #[test]
    fn wire_id_index_roundtrip_and_empty_session() {
        let store = SessionStore::in_memory().expect("store");
        // Unknown wire id -> Ok(None), not an error.
        assert!(store.find_by_wire_id("nope").expect("lookup").is_none());

        // Empty marker session (session/new before any prompt).
        let template = session();
        let created = store
            .ensure_wire_session("pc-empty", &template)
            .expect("ensure");
        let (back, msgs) = store
            .find_by_wire_id("pc-empty")
            .expect("lookup")
            .expect("mapped");
        assert_eq!(back.id, created.id);
        assert!(msgs.is_empty(), "empty session has no transcript yet");

        // Idempotent: second ensure returns the same row, no truncation.
        store.save(&created, &[Message::user("hi")]).expect("save");
        let again = store
            .ensure_wire_session("pc-empty", &session())
            .expect("ensure again");
        assert_eq!(again.id, created.id);
        let (_, msgs) = store.load(created.id).expect("load");
        assert_eq!(msgs.len(), 1, "ensure must never truncate history");

        // set_wire_id re-points the mapping (persist_turn path).
        let other = session();
        store.save(&other, &[]).expect("save other");
        store.set_wire_id("pc-empty", other.id).expect("repoint");
        let (back, _) = store
            .find_by_wire_id("pc-empty")
            .expect("lookup")
            .expect("mapped");
        assert_eq!(back.id, other.id);
    }

    #[test]
    fn legacy_sqlite_file_fails_closed_with_backup() {
        // E4: legacy SQLite bytes at the store path fail closed:
        // backup copy preserved, original left in place, error
        // names the backup — never a silent fresh start over
        // existing data. (Pre-T40-C this opened a fresh empty
        // store and renamed the original away.)
        let dir = std::env::temp_dir().join(format!(
            "pc-session-legacy-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let legacy_bytes = b"SQLite format 3\0legacy-bytes-here";
        std::fs::write(&dir, legacy_bytes).expect("write legacy");
        let err = match SessionStore::open(&dir) {
            Ok(_) => panic!("sqlite legacy must fail closed"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("not imported"), "{err}");
        assert!(err.to_string().contains(".pre-cortexdb.bak"), "{err}");
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", dir.display()));
        assert!(bak.exists(), "legacy file backed up to {bak:?}");
        assert_eq!(
            std::fs::read(&bak).expect("read bak"),
            legacy_bytes.to_vec()
        );
        assert_eq!(
            std::fs::read(&dir).expect("read legacy"),
            legacy_bytes.to_vec(),
            "original untouched on fail-closed"
        );
        // Retry fails closed again (no marker was written).
        assert!(
            SessionStore::open(&dir).is_err(),
            "retry must fail closed too"
        );
        // Moving the file aside (the documented remedy) opens a
        // fresh store that persists normally.
        std::fs::remove_file(&dir).expect("move aside");
        let store = SessionStore::open(&dir).expect("fresh open after moving aside");
        let s = session();
        store.save(&s, &[Message::user("hi")]).expect("save");
        assert_eq!(store.load(s.id).expect("load").1.len(), 1);
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_file(format!("{}.pre-cortexdb.bak.1", dir.display()));
    }
}

#[cfg(test)]
mod goal_tests {
    use super::super::*;
    use primecortex_types::{Message, Session};

    fn goal_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    #[test]
    fn goal_persists_show_and_clear() {
        let store = SessionStore::in_memory().expect("store");
        let s = goal_session();
        store.save(&s, &[Message::user("hi")]).expect("save");
        assert_eq!(store.goal_of(s.id).expect("goal").as_deref(), None);
        store
            .set_goal(s.id, Some("ship the release checklist".to_owned()))
            .expect("set goal");
        assert_eq!(
            store.goal_of(s.id).expect("goal").as_deref(),
            Some("ship the release checklist")
        );
        let (loaded, _) = store.load(s.id).expect("load");
        assert_eq!(loaded.goal.as_deref(), Some("ship the release checklist"));
        store.set_goal(s.id, None).expect("clear");
        assert_eq!(store.goal_of(s.id).expect("goal"), None);
        // Unknown session is a loud NotFound, never a silent create.
        assert!(
            store
                .set_goal(uuid::Uuid::new_v4(), Some("x".to_owned()))
                .is_err()
        );
    }

    #[test]
    fn goal_survives_reopen_and_fork_copies_it() {
        let dir = std::env::temp_dir().join(format!("pc-goal-test-{}.db", std::process::id()));
        let s = goal_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[Message::user("hi")]).expect("save");
            store
                .set_goal(s.id, Some("durable goal".to_owned()))
                .expect("set goal");
            let (child, _) = store.fork(s.id, None).expect("fork");
            assert_eq!(child.goal.as_deref(), Some("durable goal"));
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            assert_eq!(
                store.goal_of(s.id).expect("goal").as_deref(),
                Some("durable goal")
            );
        }
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }
    }
}

#[cfg(test)]
mod fts_tests {
    use super::super::*;
    use primecortex_types::ContentPart;
    use primecortex_types::{Message, Role, Session};

    fn titled(title: &str) -> Session {
        let mut s = Session::new_draft("fake", "fake-model", "/tmp");
        s.title = Some(title.to_owned());
        s
    }

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
        }
    }

    #[test]
    fn search_finds_second_session_with_highlight_role_filter_and_safe_query() {
        let store = SessionStore::in_memory().expect("store");
        let a = titled("alpha");
        let b = titled("beta");
        store
            .save(
                &a,
                &[
                    Message::user("plain opening"),
                    assistant("the lantern is lit"),
                ],
            )
            .expect("save a");
        store
            .save(
                &b,
                &[
                    Message::user("follow the zenith lantern"),
                    assistant("zenith noted"),
                ],
            )
            .expect("save b");

        // The zenith hits live in the second session only.
        let hits = store.search_messages("zenith", 10, None).expect("search");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|h| h.session_id == b.id));
        assert!(hits.iter().all(|h| h.title.as_deref() == Some("beta")));
        let user_hit = hits
            .iter()
            .find(|h| h.role == Role::User)
            .expect("user hit");
        assert_eq!(user_hit.message_id, 0);
        assert!(
            user_hit.snippet.contains("[zenith]"),
            "snippet must carry highlight markers, got: {}",
            user_hit.snippet
        );
        assert!(user_hit.updated_at >= b.updated_at);
        assert!(hits.iter().any(|h| h.role == Role::Assistant));

        // Role filter narrows to exactly one role.
        let only_user = store
            .search_messages("zenith", 10, Some(&[Role::User]))
            .expect("search user");
        assert_eq!(only_user.len(), 1);
        assert_eq!(only_user[0].role, Role::User);
        let only_asst = store
            .search_messages("lantern", 10, Some(&[Role::Assistant]))
            .expect("search assistant");
        assert_eq!(only_asst.len(), 1);
        assert_eq!(only_asst[0].session_id, a.id);
        assert_eq!(only_asst[0].message_id, 1);

        // Effectively-empty queries and limit 0 yield nothing.
        assert!(
            store
                .search_messages("", 10, None)
                .expect("empty query")
                .is_empty()
        );
        assert!(
            store
                .search_messages("   ", 10, None)
                .expect("blank query")
                .is_empty()
        );
        assert!(
            store
                .search_messages("zenith", 0, None)
                .expect("zero limit")
                .is_empty()
        );

        // FTS5-shaped injection input stays literal quoted terms: no
        // error, no bare-operator semantics.
        let inj = store
            .search_messages("\" OR session_id:*", 10, None)
            .expect("injection-shaped query must not error");
        assert!(inj.iter().all(|h| !h.snippet.is_empty()));
    }

    #[test]
    fn search_last_term_prefix_finds_and_ranks_longer_tokens() {
        let store = SessionStore::in_memory().expect("store");
        let a = titled("alpha");
        let b = titled("beta");
        let d = titled("delta");
        store
            .save(&a, &[Message::user("the configuration guide is complete")])
            .expect("save a");
        store
            .save(
                &b,
                &[Message::user("configuration configuration zebra stripes")],
            )
            .expect("save b");
        store
            .save(&d, &[Message::user("configuration testing guide complete")])
            .expect("save d");

        // Single-term type-ahead: `conf` prefix-matches `configuration`,
        // ranked by prefix-token count (b has 2, a has 1, d has 1).
        let hits = store
            .search_messages("conf", 10, None)
            .expect("prefix search");
        let order: Vec<_> = hits.iter().map(|h| h.session_id).collect();
        assert_eq!(order.first(), Some(&b.id), "two prefix tokens rank first");
        assert!(order.contains(&a.id) && order.contains(&d.id));
        assert!(
            hits[0].snippet.contains("[conf]"),
            "prefix term highlighted inside matched token, got: {}",
            hits[0].snippet
        );

        // Role filter still applies to prefix hits (all messages are user).
        assert!(
            store
                .search_messages("conf", 10, Some(&[Role::Assistant]))
                .expect("role filtered prefix search")
                .is_empty()
        );

        // Multi-term: only the last term prefix-expands, so `config tes`
        // finds the `configuration testing` message via `tes` -> `testing`.
        let hits = store
            .search_messages("config tes", 10, None)
            .expect("multi-term prefix search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, d.id);
        assert!(hits[0].snippet.contains("[tes]ting"));

        // The non-last term does NOT prefix-expand: against a store whose
        // only message is `configuration manual`, `conf test` finds nothing
        // (no exact `conf`, and no token prefixed by the last term `test`).
        let neg = SessionStore::in_memory().expect("neg store");
        let n = titled("neg");
        neg.save(&n, &[Message::user("configuration manual")])
            .expect("save neg");
        assert!(
            neg.search_messages("conf test", 10, None)
                .expect("non-last prefix search")
                .is_empty()
        );
        // Empty query behaviour unchanged under the new tokenizer terms.
        assert!(
            neg.search_messages("", 10, None)
                .expect("empty query")
                .is_empty()
        );
    }

    #[test]
    fn search_prefix_uses_index_tokenizer_folding() {
        // Tokenizer pins (fts/tokenize.rs tests): `Straße` -> `strasse`,
        // `schön` -> `schon`. The prefix `stra` must therefore find the
        // `straße` message, and the folded exact term `schon` must find
        // the `schön` message.
        let store = SessionStore::in_memory().expect("store");
        let s = titled("folding");
        let other = titled("other");
        store
            .save(&s, &[Message::user("die straße ist schön")])
            .expect("save folding");
        store
            .save(&other, &[Message::user("plain english words")])
            .expect("save other");

        let hits = store
            .search_messages("stra", 10, None)
            .expect("stra search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, s.id);
        assert!(
            hits[0].snippet.contains("[stra]ße"),
            "got: {}",
            hits[0].snippet
        );

        let hits = store
            .search_messages("schon", 10, None)
            .expect("schon search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, s.id);
    }

    #[test]
    fn fts_rows_follow_transcript_replace_and_delete() {
        let store = SessionStore::in_memory().expect("store");
        let s = titled("replaceable");
        store
            .save(&s, &[Message::user("quixotic first draft")])
            .expect("save1");
        assert_eq!(
            store
                .search_messages("quixotic", 10, None)
                .expect("s1")
                .len(),
            1
        );
        // Transcript replace: old terms die, new terms index at seq 0.
        store
            .save(&s, &[Message::user("replaced entirely")])
            .expect("save2");
        assert!(
            store
                .search_messages("quixotic", 10, None)
                .expect("s2")
                .is_empty()
        );
        let hits = store.search_messages("replaced", 10, None).expect("s3");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, 0);
        // Delete removes the session's FTS rows too.
        store.delete(s.id).expect("delete");
        assert!(
            store
                .search_messages("replaced", 10, None)
                .expect("s4")
                .is_empty()
        );
    }

    #[test]
    fn search_survives_reopen_without_a_separate_index() {
        // The pure-Rust store derives search hits directly from the
        // stored transcripts, so there is no separate index a disk
        // edit could desync: after dropping the store and reopening
        // the file, hits are found again (and a second reopen is
        // equally stable — no duplication, no loss).
        let dir = std::env::temp_dir().join(format!(
            "pc-fts-backfill-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = titled("backfill");
        {
            let store = SessionStore::open(&dir).expect("open");
            store
                .save(&s, &[Message::user("backfillme please")])
                .expect("save");
            assert_eq!(
                store
                    .search_messages("backfillme", 10, None)
                    .expect("search before reopen")
                    .len(),
                1
            );
        }
        {
            let store = SessionStore::open(&dir).expect("reopen");
            let hits = store
                .search_messages("backfillme", 10, None)
                .expect("search after reopen");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].session_id, s.id);
        }
        {
            let store = SessionStore::open(&dir).expect("second reopen");
            assert_eq!(
                store
                    .search_messages("backfillme", 10, None)
                    .expect("search again")
                    .len(),
                1
            );
        }
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::super::*;
    use primecortex_types::{Message, PrimeCortexError, Session};

    fn ledger_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    fn begin(
        store: &SessionStore,
        s: &Session,
        turn: i64,
        idx: i64,
        tool: &str,
    ) -> (LedgerEntry, bool) {
        let key = format!("{}:{turn}:{idx}", s.id);
        let args = ledger_text_hash(&format!(r#"{{"path":"{tool}-{idx}"}}"#));
        store
            .ledger_begin(&s.id.to_string(), turn, &key, tool, &args)
            .expect("ledger_begin")
    }

    #[test]
    fn allocate_turn_index_is_monotonic_despite_shrinking_history() {
        // CORE-16 regression: after compaction the persisted history
        // has FEWER user messages; allocation must never go backwards
        // onto earlier effect keys, while a crash-retry with the same
        // counted index reallocates the same value.
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        let sid = s.id.to_string();
        assert_eq!(store.allocate_turn_index(&sid, 3).expect("alloc"), 3);
        assert_eq!(
            store
                .allocate_turn_index(&sid, 2)
                .expect("alloc after shrink"),
            3,
            "compaction shrink must not renumber backwards"
        );
        assert_eq!(store.allocate_turn_index(&sid, 3).expect("retry"), 3);
        assert_eq!(store.allocate_turn_index(&sid, 4).expect("alloc"), 4);
        assert_eq!(
            store
                .allocate_turn_index("other-session", 1)
                .expect("alloc"),
            1,
            "allocations are per-session"
        );
    }

    #[test]
    fn chain_begin_complete_verify_ok_and_pending_visible() {
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        store.save(&s, &[Message::user("hi")]).expect("save");

        // Empty chain verifies clean.
        let report = store.ledger_verify(s.id).expect("verify empty");
        assert!(report.chain_ok && report.checked == 0 && report.pending_seqs.is_empty());

        let (e1, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(created);
        assert_eq!(e1.status, TOOL_EFFECT_PENDING);
        assert_eq!(e1.prev_hash, LEDGER_GENESIS_HASH);
        assert_eq!(e1.hash.len(), 64);
        assert!(e1.hash.chars().all(|c| c.is_ascii_hexdigit()));

        // Kill-9 simulation: writer dies after pending, before complete.
        // Chain is intact but the entry must surface as pending.
        let report = store.ledger_verify(s.id).expect("verify pending");
        assert!(report.chain_ok, "pending does not break the chain");
        assert_eq!(report.checked, 1);
        assert_eq!(report.pending_seqs, vec![e1.seq]);

        let done = store
            .ledger_complete(
                &e1.effect_key,
                TOOL_EFFECT_COMPLETED,
                &ledger_text_hash("ok-1"),
            )
            .expect("complete 1");
        assert_ne!(done.hash, e1.hash, "finalization recomputes the hash");

        let (e2, created) = begin(&store, &s, 1, 1, "fs.edit");
        assert!(created);
        assert_eq!(e2.prev_hash, done.hash, "chain links to finalized hash");
        store
            .ledger_complete(
                &e2.effect_key,
                TOOL_EFFECT_FAILED,
                &ledger_text_hash("boom"),
            )
            .expect("complete 2");

        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].seq, e1.seq);
        assert_eq!(entries[1].prev_hash, entries[0].hash);
        assert_eq!(entries[1].status, TOOL_EFFECT_FAILED);
        assert!(entries[1].result_hash.is_some());

        let report = store.ledger_verify(s.id).expect("verify final");
        assert!(report.chain_ok && report.broken_seq.is_none());
        assert!(report.pending_seqs.is_empty());

        // Limit semantics: 0 = empty, cap keeps chain order.
        assert!(store.ledger_entries(s.id, 0).expect("entries 0").is_empty());
        assert_eq!(store.ledger_entries(s.id, 1).expect("entries 1").len(), 1);
    }

    #[test]
    fn duplicate_begin_is_idempotent_refusal_and_complete_conflicts() {
        let store = SessionStore::in_memory().expect("store");
        let s = ledger_session();
        store.save(&s, &[]).expect("save");
        let (e1, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(created);
        // Retry regenerating the same deterministic key: existing row
        // returned, nothing written (caller refuses re-execution).
        let (again, created) = begin(&store, &s, 1, 0, "fs.write");
        assert!(!created);
        assert_eq!(again.seq, e1.seq);
        assert_eq!(again.hash, e1.hash);
        assert_eq!(
            store.ledger_entries(s.id, 10).expect("entries").len(),
            1,
            "duplicate begin must not append"
        );

        let result = ledger_text_hash("ok-1");
        store
            .ledger_complete(&e1.effect_key, TOOL_EFFECT_COMPLETED, &result)
            .expect("complete");
        // Identical re-finalization is a no-op; a conflicting one errors.
        let again = store
            .ledger_complete(&e1.effect_key, TOOL_EFFECT_COMPLETED, &result)
            .expect("idempotent complete");
        assert_eq!(again.status, TOOL_EFFECT_COMPLETED);
        assert!(
            store
                .ledger_complete(&e1.effect_key, TOOL_EFFECT_FAILED, &ledger_text_hash("x"))
                .is_err(),
            "conflicting finalization must error"
        );
        // Unknown key / bad status / bad input are loud errors.
        assert!(
            store
                .ledger_complete("nope:1:0", TOOL_EFFECT_COMPLETED, &result)
                .is_err()
        );
        assert!(
            store
                .ledger_complete(&e1.effect_key, "pending", &result)
                .is_err()
        );
        assert!(
            store
                .ledger_begin(&s.id.to_string(), 1, "", "fs.write", &result)
                .is_err()
        );
    }

    #[test]
    fn tampered_row_breaks_chain_at_its_seq() {
        // Tamper with the pure-Rust persisted file on disk: edit one
        // stored ledger field (tool name) in the JSON payload, then
        // reopen — ledger_verify must catch it at exactly that seq.
        let dir = std::env::temp_dir().join(format!(
            "pc-ledger-tamper-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = ledger_session();
        let (e1_key, e1_seq);
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[]).expect("save");
            let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
            e1_key = e1.effect_key.clone();
            e1_seq = e1.seq;
            store
                .ledger_complete(
                    &e1.effect_key,
                    TOOL_EFFECT_COMPLETED,
                    &ledger_text_hash("ok"),
                )
                .expect("complete 1");
            let (e2, _) = begin(&store, &s, 2, 0, "fs.edit");
            store
                .ledger_complete(
                    &e2.effect_key,
                    TOOL_EFFECT_COMPLETED,
                    &ledger_text_hash("ok2"),
                )
                .expect("complete 2");
        }
        // Disk tamper: flip the first entry's tool name in the db row.
        {
            let cdb = std::path::PathBuf::from(format!("{}.cdb", dir.display()));
            let db = primecortex_db::Db::open(&cdb, primecortex_db::Options::default())
                .expect("open db for tamper");
            let key = primecortex_db::Key::new()
                .u64(u64::try_from(e1_seq).unwrap_or(0))
                .into_bytes();
            let bytes = db
                .get("ledger", &key)
                .expect("get row")
                .expect("row present");
            let mut entry: LedgerEntry = serde_json::from_slice(&bytes).expect("decode row");
            assert_eq!(
                entry.effect_key, e1_key,
                "store db must carry the ledger row"
            );
            entry.tool = "evil.tool".to_owned();
            db.put(
                "ledger",
                &key,
                &serde_json::to_vec(&entry).expect("encode row"),
            )
            .expect("write tampered");
        }
        let store = SessionStore::open(&dir).expect("reopen tampered");
        let report = store.ledger_verify(s.id).expect("verify tampered");
        assert!(!report.chain_ok);
        assert_eq!(report.broken_seq, Some(e1_seq));
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }

        // Status flip pending->completed without hash update also
        // breaks the chain, at exactly that seq.
        let store2 = SessionStore::in_memory().expect("store2");
        let s2 = ledger_session();
        store2.save(&s2, &[]).expect("save2");
        let (p1, _) = begin(&store2, &s2, 1, 0, "fs.write");
        {
            // Direct db tamper: flip status/result without rehashing.
            let db = store2.db_handle().clone();
            let key = primecortex_db::Key::new()
                .u64(u64::try_from(p1.seq).unwrap_or(0))
                .into_bytes();
            let bytes = db
                .get("ledger", &key)
                .expect("get row")
                .expect("row present");
            let mut entry: LedgerEntry = serde_json::from_slice(&bytes).expect("decode row");
            entry.status = TOOL_EFFECT_COMPLETED.to_owned();
            entry.result_hash = Some("forged".to_owned());
            db.put(
                "ledger",
                &key,
                &serde_json::to_vec(&entry).expect("encode row"),
            )
            .expect("write forged");
        }
        let report = store2.ledger_verify(s2.id).expect("verify forged");
        assert!(!report.chain_ok);
        assert_eq!(report.broken_seq, Some(p1.seq));
        assert!(
            report.pending_seqs.is_empty(),
            "forged row is no longer pending"
        );
    }
    #[test]
    fn verify_unknown_session_is_not_found_and_delete_retains_ledger() {
        let store = SessionStore::in_memory().expect("store");
        assert!(matches!(
            store.ledger_verify(uuid::Uuid::new_v4()),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(matches!(
            store.ledger_entries(uuid::Uuid::new_v4(), 10),
            Err(PrimeCortexError::NotFound(_))
        ));
        let s = ledger_session();
        store.save(&s, &[]).expect("save");
        let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
        store.delete(s.id).expect("delete");
        // New semantics: ledger rows are retained for audit, but the
        // session-scoped reads still fail closed (session is gone).
        assert!(matches!(
            store.ledger_entries(s.id, 10),
            Err(PrimeCortexError::NotFound(_))
        ));
        let rows = store
            .db_handle()
            .index_scan("ledger", "effect_key", e1.effect_key.as_bytes())
            .expect("effect index scan");
        assert_eq!(rows.len(), 1, "session delete retains its ledger rows");
    }

    #[test]
    fn ledger_survives_reopen_and_chains_continue() {
        let dir = std::env::temp_dir().join(format!(
            "pc-ledger-test-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let s = ledger_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store.save(&s, &[Message::user("hi")]).expect("save");
            let (e1, _) = begin(&store, &s, 1, 0, "fs.write");
            store
                .ledger_complete(
                    &e1.effect_key,
                    TOOL_EFFECT_COMPLETED,
                    &ledger_text_hash("ok"),
                )
                .expect("complete");
            // Second entry left pending across the reopen (crash sim).
            let (_e2, _) = begin(&store, &s, 1, 1, "git.commit");
        }
        let store = SessionStore::open(&dir).expect("reopen");
        let report = store.ledger_verify(s.id).expect("verify after reopen");
        assert!(report.chain_ok);
        assert_eq!(report.checked, 2);
        assert_eq!(report.pending_seqs.len(), 1);
        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries[1].prev_hash, entries[0].hash);
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }
    }
}

#[cfg(test)]
mod persistence_repair_tests {
    use super::super::*;
    use crate::reflect::{Reflection, ReflectionTrigger};
    use primecortex_types::{Message, PrimeCortexError, Session};

    fn repair_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    // The pure-Rust store has no SQL surface to count through; tests
    // assert on the observable state instead (empty reads after
    // delete, gone search hits). These helpers keep that intent:
    fn reflection_count(store: &SessionStore, sid: &str) -> i64 {
        store.list_reflections(sid, 200).expect("reflections").len() as i64
    }

    fn ledger_count(store: &SessionStore, sid: &str) -> i64 {
        store
            .db_handle()
            .index_scan("ledger", "session_id", sid.as_bytes())
            .expect("ledger scan")
            .len() as i64
    }

    #[test]
    fn save_failure_mid_transaction_leaves_old_transcript_intact() {
        // Fault injection: an IoHook that fails every write while
        // armed. The failed save must leave the old transcript fully
        // intact (the transaction never applies).
        struct FailWrites(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl primecortex_db::IoHook for FailWrites {
            fn on_write(
                &self,
                _segment: &std::path::Path,
                _offset: u64,
                _data: &[u8],
            ) -> Option<std::io::Result<()>> {
                if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                    Some(Err(std::io::Error::new(
                        std::io::ErrorKind::StorageFull,
                        "injected write failure",
                    )))
                } else {
                    None
                }
            }
        }
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let options = primecortex_db::Options::default()
            .io_hook(std::sync::Arc::new(FailWrites(armed.clone())));
        let dir = std::env::temp_dir().join(format!(
            "pc-save-fail-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("store.json");
        let store = SessionStore::open_with_options(&path, options).expect("open");
        let mut s = repair_session();
        s.title = Some("v1 title".to_owned());
        store
            .save(&s, &[Message::user("stable original")])
            .expect("save v1");
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut s2 = s.clone();
        s2.title = Some("v2 title".to_owned());
        let err = store.save(
            &s2,
            &[
                Message::user("replacement first"),
                Message::user("boom second"),
            ],
        );
        armed.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(err.is_err(), "broken persist must fail the save: {err:?}");
        let (loaded, msgs) = store.load(s.id).expect("load after failed save");
        assert_eq!(loaded.title.as_deref(), Some("v1 title"));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].plain_text(), "stable original");
        assert_eq!(
            store
                .search_messages("stable", 10, None)
                .expect("search old")
                .len(),
            1
        );
        assert!(
            store
                .search_messages("boom", 10, None)
                .expect("search new")
                .is_empty(),
            "no part of the failed save may be visible"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_removes_reflections_and_retains_ledger_rows() {
        let store = SessionStore::in_memory().expect("store");
        let s = repair_session();
        store.save(&s, &[Message::user("hi")]).expect("save");
        store
            .add_reflection(&Reflection {
                session_id: s.id.to_string(),
                trigger: ReflectionTrigger::Manual,
                text: "a lesson".to_owned(),
                evidence_ids: vec!["ev-1".to_owned()],
                created_at: 7,
            })
            .expect("add reflection");
        let sid = s.id.to_string();
        store
            .ledger_begin(
                &sid,
                1,
                &format!("{sid}:1:0"),
                "fs.write",
                &ledger_text_hash("{}"),
            )
            .expect("ledger begin");
        assert_eq!(
            store.list_reflections(&sid, 10).expect("reflections").len(),
            1
        );
        store.delete(s.id).expect("delete");
        assert!(
            store
                .list_reflections(&sid, 10)
                .expect("reflections after")
                .is_empty(),
            "delete must remove the session's reflections"
        );
        assert!(
            store
                .list_reflections("", 10)
                .expect("all reflections")
                .is_empty()
        );
        assert_eq!(
            reflection_count(&store, &sid),
            0,
            "delete must remove the session's reflections"
        );
        assert_eq!(
            ledger_count(&store, &sid),
            1,
            "delete retains ledger rows for audit (new semantics)"
        );
    }

    #[test]
    fn search_has_no_separate_index_to_desync_or_orphan() {
        let dir = std::env::temp_dir().join(format!(
            "pc-fts-repair-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let a = repair_session();
        let b = repair_session();
        {
            let store = SessionStore::open(&dir).expect("open");
            store
                .save(&a, &[Message::user("zeppelin alpha")])
                .expect("save a");
            store
                .save(&b, &[Message::user("zeppelin beta")])
                .expect("save b");
        }
        // No index table exists to partially desync or orphan: a
        // fresh open derives hits from the transcripts themselves,
        // and a ghost term planted in no transcript finds nothing.
        let store = SessionStore::open(&dir).expect("reopen");
        let hits = store.search_messages("zeppelin", 10, None).expect("search");
        assert_eq!(hits.len(), 2, "both sessions must be searchable");
        assert!(hits.iter().any(|h| h.session_id == a.id));
        assert!(hits.iter().any(|h| h.session_id == b.id));
        assert!(
            store
                .search_messages("ghostterm", 10, None)
                .expect("ghost search")
                .is_empty(),
            "no orphan rows: only stored transcripts are searched"
        );
        {
            let _ = std::fs::remove_file(&dir);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", dir.display()));
        }
    }
    #[test]
    fn ledger_resolve_pending_rechains_and_validates() {
        let store = SessionStore::in_memory().expect("store");
        let s = repair_session();
        store.save(&s, &[]).expect("save");
        let sid = s.id.to_string();
        let begin = |turn: i64, idx: i64, tool: &str| {
            store
                .ledger_begin(
                    &sid,
                    turn,
                    &format!("{sid}:{turn}:{idx}"),
                    tool,
                    &ledger_text_hash(tool),
                )
                .expect("begin")
                .0
        };
        let e1 = begin(1, 0, "fs.write"); // stays pending (crash sim)
        let e2 = begin(1, 1, "fs.edit"); // chains onto e1's pending hash
        store
            .ledger_complete(
                &e2.effect_key,
                TOOL_EFFECT_COMPLETED,
                &ledger_text_hash("ok"),
            )
            .expect("complete e2");
        let report = store.ledger_verify(s.id).expect("verify pending");
        assert_eq!(report.pending_seqs, vec![e1.seq]);

        // Operator resolves the orphaned pending entry; the
        // successor must be re-chained so verify stays green.
        let resolved = store
            .ledger_resolve_pending(e1.seq, TOOL_EFFECT_COMPLETED)
            .expect("resolve e1");
        assert_eq!(resolved.status, TOOL_EFFECT_COMPLETED);
        assert_eq!(
            resolved.result_hash.as_deref(),
            Some(format!("operator-resolved:completed:seq={}", e1.seq).as_str())
        );
        let entries = store.ledger_entries(s.id, 10).expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[1].prev_hash, entries[0].hash,
            "successor re-chained"
        );
        let report = store.ledger_verify(s.id).expect("verify resolved");
        assert!(report.chain_ok && report.pending_seqs.is_empty());
        // Identical re-resolution is idempotent.
        let again = store
            .ledger_resolve_pending(e1.seq, TOOL_EFFECT_COMPLETED)
            .expect("idempotent resolve");
        assert_eq!(again.hash, resolved.hash);
        // Unknown seq = NotFound; final entries refuse resolution;
        // bogus outcomes are rejected.
        assert!(matches!(
            store.ledger_resolve_pending(999_999, TOOL_EFFECT_COMPLETED),
            Err(PrimeCortexError::NotFound(_))
        ));
        assert!(
            store
                .ledger_resolve_pending(e2.seq, TOOL_EFFECT_FAILED)
                .is_err()
        );
        let e3 = begin(2, 0, "git.commit");
        assert!(store.ledger_resolve_pending(e3.seq, "pending").is_err());
        assert!(store.ledger_resolve_pending(e3.seq, "ran").is_err());
        let failed = store
            .ledger_resolve_pending(e3.seq, TOOL_EFFECT_FAILED)
            .expect("resolve e3 failed");
        assert_eq!(failed.status, TOOL_EFFECT_FAILED);
        let report = store.ledger_verify(s.id).expect("verify final");
        assert!(report.chain_ok && report.pending_seqs.is_empty());
    }

    #[test]
    fn schema_version_cdb_layout_and_legacy_backup_on_open() {
        let dir = std::env::temp_dir().join(format!(
            "pc-schema-version-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let cdb = std::path::PathBuf::from(format!("{}.cdb", dir.display()));
        let s = repair_session();
        {
            let store = SessionStore::open(&dir).expect("open fresh");
            assert_eq!(store.legacy_path.as_deref(), Some(dir.as_path()));
            store.save(&s, &[Message::user("hi")]).expect("save");
        }
        assert!(cdb.is_dir(), "cortexdb dir created next to the legacy path");
        assert!(!dir.exists(), "no legacy PCSES01 file is written any more");
        // Reopening the db keeps the data.
        let store = SessionStore::open(&dir).expect("reopen");
        assert_eq!(store.load(s.id).expect("load").1.len(), 1);
        drop(store);
        // A legacy SQLite file at the path fails closed (E4):
        // preserved byte-identical at `<path>.pre-cortexdb.bak`
        // AND left in place; no silent fresh start over it.
        // Moving it aside (the documented operator remedy) then
        // yields a clean fresh store.
        let legacy = std::env::temp_dir().join(format!(
            "pc-schema-legacy-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let legacy_cdb = std::path::PathBuf::from(format!("{}.cdb", legacy.display()));
        let legacy_bytes = b"SQLite format 3\0legacy";
        std::fs::write(&legacy, legacy_bytes).expect("write legacy");
        let err = match SessionStore::open(&legacy) {
            Ok(_) => panic!("sqlite legacy must fail closed"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("not imported"),
            "error names the refusal: {err}"
        );
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", legacy.display()));
        assert!(bak.exists(), "legacy sqlite backed up");
        assert_eq!(
            std::fs::read(&bak).expect("read bak"),
            legacy_bytes.to_vec()
        );
        assert_eq!(
            std::fs::read(&legacy).expect("read legacy"),
            legacy_bytes.to_vec(),
            "original left in place on fail-closed"
        );
        std::fs::remove_file(&legacy).expect("move legacy aside");
        let store = SessionStore::open(&legacy).expect("fresh open after moving aside");
        let s2 = repair_session();
        store
            .save(&s2, &[Message::user("hi")])
            .expect("save after legacy backup");
        store
            .set_goal(s2.id, Some("migrated goal".to_owned()))
            .expect("set goal works after legacy backup");
        assert_eq!(
            store.goal_of(s2.id).expect("goal").as_deref(),
            Some("migrated goal")
        );
        store
            .add_reflection(&Reflection {
                session_id: s2.id.to_string(),
                trigger: ReflectionTrigger::Manual,
                text: "post-migration".to_owned(),
                evidence_ids: vec![],
                created_at: 1,
            })
            .expect("add_reflection works after legacy backup");
        drop(store);
        // Idempotent: reopening keeps the data.
        let store = SessionStore::open(&legacy).expect("second open");
        assert_eq!(store.load(s2.id).expect("load").1.len(), 1);
        drop(store);
        let _ = std::fs::remove_dir_all(&cdb);
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_dir_all(&legacy_cdb);
    }

    fn sig_any() -> MistakeSignature {
        MistakeSignature::from_error_parts("not_found", "fs.read", "ENOENT missing", None)
    }

    /// `total` assigned sessions in one arm, of which the first
    /// `eligible` carry one eligible signature and the first
    /// `repeat` of those see it again (later turn); `new_sig` of
    /// all sessions additionally see an unrelated occurred
    /// signature. Occurrence data present everywhere, so rates are
    /// exact k/eligible (repeat) and k/total (new).
    fn arm_sessions(
        arm: HoldoutArm,
        prefix: &str,
        total: usize,
        eligible: usize,
        repeat: usize,
        new_sig: usize,
    ) -> Vec<HoldoutSessionInput> {
        let other = MistakeSignature::from_error_parts("timeout", "shell.run", "timed out", None);
        let mut out = Vec::with_capacity(total);
        for i in 0..total {
            let elig: Vec<MistakeSignature> = if i < eligible {
                vec![sig_any()]
            } else {
                vec![]
            };
            let repeated = i < repeat;
            let is_new = i >= repeat && i < repeat + new_sig;
            let occurred = Some(vec![if repeated { sig_any() } else { other.clone() }]);
            let occurred = if !repeated && !is_new {
                Some(vec![])
            } else {
                occurred
            };
            out.push(HoldoutSessionInput {
                session_id: format!("{prefix}-{i}"),
                arm: Some(arm),
                eligible_signatures: elig,
                occurred_signatures: occurred,
            });
        }
        out
    }

    fn synthetic_report(
        on: (usize, usize, usize, usize),
        ho: (usize, usize, usize, usize),
    ) -> HoldoutReport {
        let mut sessions = arm_sessions(HoldoutArm::On, "on", on.0, on.1, on.2, on.3);
        sessions.extend(arm_sessions(
            HoldoutArm::Holdout,
            "ho",
            ho.0,
            ho.1,
            ho.2,
            ho.3,
        ));
        holdout_report(&sessions)
    }

    #[test]
    fn holdout_power_check_r7_worked_example_and_high_zero_fraction() {
        // R7 worked example: 30% -> 15% needs ~120 eligible/arm
        // unsmoothed. With 30 eligible/arm the smoothed formula
        // must land in (90, 180) eligible — and /0.6 eligible
        // fraction as sessions-per-arm.
        let r = synthetic_report((50, 30, 4, 0), (50, 30, 9, 0));
        let pc = &r.power_check;
        assert_eq!(pc.current_sessions_per_arm, 50);
        assert_eq!(pc.current_eligible_per_arm, (30, 30));
        assert_eq!(pc.eligible_fraction, Some(0.6));
        assert_eq!(pc.zero_eligible_fraction, Some(0.4));
        let req = pc.required_sessions_per_arm.expect("sized");
        assert!((150..=200).contains(&req), "required {req} ~174");
        assert_eq!(pc.verdict, HoldoutPowerVerdict::Underpowered);
        let d = pc.repeat_rate_reduction.expect("reduction");
        assert!((d - 1.0 / 6.0).abs() < 1e-9, "9/30 - 4/30 = 5/30, got {d}");
        let (lo, hi) = pc.repeat_rate_reduction_ci95.expect("ci");
        assert!(lo < 0.0 && hi > 0.3, "wide CI at n=30/arm: ({lo}, {hi})");

        // High zero-eligible fraction (80%) at the SAME rates
        // inflates the required sessions ~3x => underpowered.
        let r2 = synthetic_report((100, 20, 3, 0), (100, 20, 6, 0));
        assert_eq!(r2.power_check.verdict, HoldoutPowerVerdict::Underpowered);
        let req2 = r2.power_check.required_sessions_per_arm.expect("sized");
        assert!(req2 > 500, "80% zero-eligible inflates n, got {req2}");
        assert!(req2 > req);
    }

    #[test]
    fn holdout_decision_extend_spans_band_at_first_look() {
        // n=200, ~equal rates: CI spans -5pp..+5pp => extend once.
        let r = synthetic_report((100, 50, 16, 0), (100, 50, 15, 0));
        let (lo, hi) = r.power_check.repeat_rate_reduction_ci95.expect("ci");
        assert!(lo < -0.05 && hi > 0.05, "spans band: ({lo}, {hi})");
        assert_eq!(r.decision_hint, HoldoutDecision::ExtendTo400);
        assert_eq!(holdout_decision(&r), HoldoutDecision::ExtendTo400);

        // Same shape at n=400: extension exhausted, point estimate
        // <= 0 => Kill (stop regardless).
        let r400 = synthetic_report((200, 200, 64, 0), (200, 200, 60, 0));
        assert_eq!(r400.assigned_sessions, 400);
        assert_eq!(
            r400.power_check.repeat_rate_reduction,
            Some(60.0 / 200.0 - 64.0 / 200.0)
        );
        assert_eq!(holdout_decision(&r400), HoldoutDecision::Kill);
    }

    #[test]
    fn holdout_decision_powered_keep_and_negative_kill() {
        // Powered + positive reduction at n>=200 => Keep.
        let keep = synthetic_report((200, 200, 20, 0), (200, 200, 60, 0));
        assert_eq!(keep.power_check.verdict, HoldoutPowerVerdict::Powered);
        assert_eq!(holdout_decision(&keep), HoldoutDecision::Keep);

        // Powered-size data, negative point estimate => Kill.
        let kill = synthetic_report((200, 200, 60, 0), (200, 200, 50, 0));
        assert!(kill.power_check.repeat_rate_reduction.expect("d") < 0.0);
        assert_eq!(holdout_decision(&kill), HoldoutDecision::Kill);
        assert_eq!(
            HoldoutDecision::DISABLED_RECOMMENDED,
            HoldoutDecision::Kill,
            "R7 'disabled recommended' alias"
        );
    }

    #[test]
    fn holdout_decision_harm_new_signature_kills_first() {
        // Treatment new-signature 10% vs holdout 2% (+8pp > +2pp):
        // Kill wins even before the first look and even with a
        // favourable repeat reduction.
        let r = synthetic_report((100, 40, 6, 10), (100, 40, 12, 2));
        let inc = r.power_check.new_signature_increase.expect("inc");
        assert!((inc - 0.08).abs() < 1e-9, "got {inc}");
        assert_eq!(holdout_decision(&r), HoldoutDecision::Kill);
        assert_eq!(r.decision_hint, HoldoutDecision::DISABLED_RECOMMENDED);
    }

    #[test]
    fn holdout_decision_coverage_problem_below_15_percent() {
        // 4/60 eligible (6.7% < 15%) at >= 50 assigned.
        let r = synthetic_report((30, 2, 1, 0), (30, 2, 1, 0));
        assert_eq!(r.power_check.verdict, HoldoutPowerVerdict::CoverageProblem);
        assert_eq!(r.power_check.verdict.as_str(), "coverage_problem");
        assert_eq!(holdout_decision(&r), HoldoutDecision::CoverageProblem);
        // Below 50 assigned the same fraction is just noise:
        // Continue, not a coverage verdict.
        let small = synthetic_report((10, 1, 0, 0), (10, 1, 0, 0));
        assert_ne!(
            small.power_check.verdict,
            HoldoutPowerVerdict::CoverageProblem
        );
        assert_eq!(holdout_decision(&small), HoldoutDecision::Continue);
    }

    #[test]
    fn holdout_power_check_empty_and_zero_effect_are_honest_inconclusive() {
        let empty = holdout_report(&[]);
        assert_eq!(empty.power_check.eligible_fraction, None);
        assert_eq!(empty.power_check.required_sessions_per_arm, None);
        assert_eq!(empty.power_check.verdict, HoldoutPowerVerdict::Inconclusive);
        assert_eq!(empty.power_check.verdict.as_str(), "inconclusive");
        assert_eq!(holdout_decision(&empty), HoldoutDecision::Continue);
        assert_eq!(empty.decision_hint, HoldoutDecision::Continue);

        // Zero observed reduction: no finite n powers a null effect.
        let flat = synthetic_report((100, 50, 15, 0), (100, 50, 15, 0));
        assert_eq!(flat.power_check.repeat_rate_reduction, Some(0.0));
        assert_eq!(flat.power_check.required_sessions_per_arm, None);
        assert_eq!(flat.power_check.verdict, HoldoutPowerVerdict::Inconclusive);
        // and small-n data never decides:
        let early = synthetic_report((25, 15, 2, 0), (25, 15, 5, 0));
        assert_eq!(holdout_decision(&early), HoldoutDecision::Continue);
    }

    #[test]
    fn holdout_decision_names_are_stable() {
        assert_eq!(HoldoutDecision::Continue.as_str(), "continue");
        assert_eq!(HoldoutDecision::ExtendTo400.as_str(), "extend_to_400");
        assert_eq!(HoldoutDecision::Kill.as_str(), "kill");
        assert_eq!(HoldoutDecision::Keep.as_str(), "keep");
        assert_eq!(HoldoutPowerVerdict::Powered.as_str(), "powered");
        assert_eq!(HoldoutPowerVerdict::Underpowered.as_str(), "underpowered");
        assert_eq!(HOLDOUT_MIN_ELIGIBLE_FRACTION, 0.15);
        assert_eq!(HOLDOUT_REDUCTION_EPSILON, 0.05);
        assert_eq!(HOLDOUT_FIRST_LOOK_SESSIONS, 200);
        assert_eq!(HOLDOUT_EXTENSION_TOTAL_SESSIONS, 400);
    }
}

#[cfg(test)]
mod migration_tests {
    use super::super::*;
    use primecortex_types::{ContentPart as CP, Message, Role, Session, SessionId};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn sess(title: &str, created: i64, updated: i64) -> Session {
        let mut s = Session::new_draft("fake", "fake-model", "/tmp");
        s.title = Some(title.to_owned());
        s.created_at = created;
        s.updated_at = updated;
        s
    }

    fn assistant(text: &str) -> Message {
        Message {
            role: Role::Assistant,
            content: vec![CP::Text {
                text: text.to_owned(),
            }],
        }
    }

    fn legacy_fixture() -> Vec<u8> {
        use super::super::legacy::{SessionDbState, StoredSession};
        use super::super::state::StoredReflection;
        let a = sess("alpha", 100, 200);
        let b = sess("beta", 150, 300);
        let mut ledger1 = LedgerEntry {
            seq: 1,
            session_id: a.id.to_string(),
            turn_index: 1,
            effect_key: format!("{}:1:0", a.id),
            tool: "fs.write".to_owned(),
            args_hash: ledger_text_hash("{}"),
            status: TOOL_EFFECT_PENDING.to_owned(),
            result_hash: None,
            prev_hash: LEDGER_GENESIS_HASH.to_owned(),
            hash: String::new(),
            created_at: 210,
        };
        ledger1.hash = super::super::state::ledger_entry_hash(&ledger1);
        let mut ledger2 = LedgerEntry {
            seq: 2,
            session_id: a.id.to_string(),
            turn_index: 1,
            effect_key: format!("{}:1:1", a.id),
            tool: "fs.edit".to_owned(),
            args_hash: ledger_text_hash("{}"),
            status: TOOL_EFFECT_COMPLETED.to_owned(),
            result_hash: Some(ledger_text_hash("ok")),
            prev_hash: ledger1.hash.clone(),
            hash: String::new(),
            created_at: 220,
        };
        ledger2.hash = super::super::state::ledger_entry_hash(&ledger2);
        let mut a_stored = StoredSession {
            session: a.clone(),
            parent_id: None,
            messages: vec![
                Message::user("alpha lantern"),
                assistant("beta zenith zenith"),
                assistant("zenith noted"),
                Message::user("plain closing"),
            ],
            holdout_arm: Some("holdout".to_owned()),
        };
        let _ = &mut a_stored;
        let mut state = SessionDbState {
            schema_version: 3,
            sessions: [
                (
                    a.id.to_string(),
                    StoredSession {
                        session: a.clone(),
                        parent_id: None,
                        messages: vec![
                            Message::user("alpha lantern"),
                            assistant("beta zenith zenith"),
                            assistant("zenith noted"),
                            Message::user("plain closing"),
                        ],
                        holdout_arm: Some("holdout".to_owned()),
                    },
                ),
                (
                    b.id.to_string(),
                    StoredSession {
                        session: b.clone(),
                        parent_id: Some(a.id),
                        messages: vec![Message::user("follow the zenith lantern")],
                        holdout_arm: None,
                    },
                ),
            ]
            .into_iter()
            .collect(),
            wire_sessions: [("wire-1".to_owned(), a.id.to_string())]
                .into_iter()
                .collect(),
            reflections: vec![StoredReflection {
                id: 1,
                session_id: a.id.to_string(),
                trigger: "manual".to_owned(),
                trigger_json: "{}".to_owned(),
                text: "a reflection".to_owned(),
                evidence_ids: vec!["ev-1".to_owned()],
                created_at: 230,
            }],
            next_reflection_id: 2,
            turn_injections: vec![
                TurnInjection {
                    seq: 1,
                    session_id: a.id.to_string(),
                    turn_index: 1,
                    step: 0,
                    kind: "recall".to_owned(),
                    item_id: "item-1".to_owned(),
                    chars: 10,
                    provenance: INJECTION_PROVENANCE_STORE.to_owned(),
                    included: true,
                    created_at: 240,
                },
                TurnInjection {
                    seq: 2,
                    session_id: a.id.to_string(),
                    turn_index: 2,
                    step: 0,
                    kind: "lesson".to_owned(),
                    item_id: "item-2".to_owned(),
                    chars: 5,
                    provenance: INJECTION_PROVENANCE_STORE_SHADOW.to_owned(),
                    included: false,
                    created_at: 250,
                },
            ],
            next_injection_seq: 3,
            ledger: vec![ledger1, ledger2],
            next_ledger_seq: 3,
        };
        state.schema_version = SCHEMA_VERSION;
        let mut bytes = b"PCSES01\n".to_vec();
        bytes.extend_from_slice(&serde_json::to_vec(&state).expect("fixture json"));
        bytes
    }

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "pc-{tag}-{}-{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ))
    }

    #[test]
    fn legacy_pcse01_migrates_with_full_parity() {
        let path = temp_path("mig-parity");
        let fixture = legacy_fixture();
        std::fs::write(&path, &fixture).expect("write fixture");
        let a_id;
        let b_id;
        {
            let store = SessionStore::open(&path).expect("migrating open");
            let listed = store.list().expect("list");
            assert_eq!(listed.len(), 2);
            // updated_at desc: b (300) before a (200).
            b_id = listed[0].id;
            a_id = listed[1].id;
            assert_eq!(listed[0].title.as_deref(), Some("beta"));
            let with_parent = store.list_with_parent().expect("list_with_parent");
            assert_eq!(with_parent[0].1, Some(a_id));
            let (loaded, msgs) = store.load(a_id).expect("load a");
            assert_eq!(loaded.title.as_deref(), Some("alpha"));
            assert_eq!(msgs.len(), 4);
            assert_eq!(msgs[1].plain_text(), "beta zenith zenith");
            let (found, found_msgs) = store
                .find_by_wire_id("wire-1")
                .expect("wire")
                .expect("mapped");
            assert_eq!(found.id, a_id);
            assert_eq!(found_msgs.len(), 4);
            assert_eq!(
                store.holdout_arm(&a_id.to_string()).expect("arm"),
                Some(HoldoutArm::Holdout)
            );
            let reflections = store
                .list_reflections(&a_id.to_string(), 10)
                .expect("reflections");
            assert_eq!(reflections.len(), 1);
            assert_eq!(reflections[0].text, "a reflection");
            let injections = store
                .turn_injections(&a_id.to_string())
                .expect("injections");
            assert_eq!(injections.len(), 2);
            assert_eq!(injections[0].seq, 1);
            assert_eq!(injections[1].seq, 2);
            let report = store.ledger_verify(a_id).expect("verify");
            assert!(report.chain_ok && report.checked == 2);
            // Search fixture parity (exact legacy TF order):
            // a-msg1 "zenith"x2 scores 2; a-msg2 x1 and b-msg0 x1 tie
            // broken by session id asc then message id asc.
            let hits = store.search_messages("zenith", 10, None).expect("search");
            assert_eq!(hits.len(), 3, "{hits:?}");
            assert_eq!(hits[0].session_id, a_id);
            assert_eq!(hits[0].message_id, 1);
            assert!(hits[0].snippet.contains("[zenith]"));
            let tail: Vec<(SessionId, i64)> = hits[1..]
                .iter()
                .map(|h| (h.session_id, h.message_id))
                .collect();
            let mut expected_tail = vec![(a_id, 2), (b_id, 0)];
            expected_tail.sort();
            assert_eq!(tail, expected_tail);
            // Counters resumed past fixture maxima.
            let new_id = store
                .add_reflection(&crate::reflect::Reflection {
                    session_id: a_id.to_string(),
                    trigger: crate::reflect::ReflectionTrigger::Manual,
                    text: "post".to_owned(),
                    evidence_ids: vec![],
                    created_at: 999,
                })
                .expect("add reflection after migration");
            assert_eq!(new_id, 2);
        }
        // Legacy renamed onto backup; bytes preserved; original freed.
        assert!(!path.exists(), "legacy path freed by migration rename");
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert_eq!(std::fs::read(&bak).expect("read bak"), fixture);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&bak)
                .expect("bak meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "backup must be created 0600");
        }
        // Idempotent: second open, same state.
        let store = SessionStore::open(&path).expect("second open");
        assert_eq!(store.list().expect("list").len(), 2);
        assert!(store.ledger_verify(a_id).expect("verify").chain_ok);
        drop(store);
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    #[test]
    fn corrupt_legacy_json_fails_closed_with_backup() {
        let path = temp_path("mig-corrupt");
        let bytes = b"PCSES01\n{not json";
        std::fs::write(&path, bytes).expect("write corrupt");
        match SessionStore::open(&path) {
            Ok(_) => panic!("corrupt legacy must error, not start fresh"),
            Err(e) => {
                let msg = e.to_string();
                assert!(msg.contains("backup preserved at"), "names backup: {msg}");
            }
        }
        assert_eq!(std::fs::read(&path).expect("read back"), bytes.to_vec());
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert_eq!(std::fs::read(&bak).expect("read bak"), bytes.to_vec());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    #[test]
    fn garbage_legacy_file_fails_closed_not_fresh_empty() {
        let path = temp_path("mig-garbage");
        let bytes = b"hello world, no magic here";
        std::fs::write(&path, bytes).expect("write garbage");
        assert!(SessionStore::open(&path).is_err(), "garbage must error");
        assert_eq!(std::fs::read(&path).expect("read back"), bytes.to_vec());
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert_eq!(std::fs::read(&bak).expect("read bak"), bytes.to_vec());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&bak);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    struct FailAfterMarker(Arc<AtomicBool>);
    impl primecortex_db::IoHook for FailAfterMarker {
        fn on_write(
            &self,
            _segment: &std::path::Path,
            _offset: u64,
            data: &[u8],
        ) -> Option<std::io::Result<()>> {
            if self.0.load(Ordering::SeqCst) {
                return Some(Err(std::io::Error::other("injected failure")));
            }
            if data.windows(7).any(|w| w == b"copying") {
                self.0.store(true, Ordering::SeqCst);
            }
            None
        }
    }

    #[test]
    fn migration_resumes_after_mid_copy_failure() {
        let path = temp_path("mig-resume");
        let fixture = legacy_fixture();
        std::fs::write(&path, &fixture).expect("write fixture");
        let armed = Arc::new(AtomicBool::new(false));
        let options =
            primecortex_db::Options::default().io_hook(Arc::new(FailAfterMarker(armed.clone())));
        let first = SessionStore::open_with_options(&path, options);
        assert!(first.is_err(), "injected mid-copy failure must surface");
        assert_eq!(
            std::fs::read(&path).expect("legacy still present"),
            fixture,
            "legacy bytes untouched until verify passes"
        );
        // Reopen without the hook: resumable copy completes.
        let store = SessionStore::open(&path).expect("resuming open");
        assert_eq!(store.list().expect("list").len(), 2);
        assert!(!path.exists(), "legacy renamed after successful verify");
        drop(store);
        let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
        assert!(bak.exists(), "first-attempt backup preserved");
        for suffix in ["", ".1"] {
            let candidate =
                std::path::PathBuf::from(format!("{}.pre-cortexdb.bak{suffix}", path.display()));
            let _ = std::fs::remove_file(candidate);
        }
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    #[test]
    fn two_handles_two_threads_lose_nothing() {
        let path = temp_path("mp-threads");
        let h1 = Arc::new(SessionStore::open(&path).expect("handle1"));
        let h2 = Arc::new(SessionStore::open(&path).expect("handle2"));
        let shared = h1.list().expect("empty").len();
        assert_eq!(shared, 0);
        let (s1, s2) = (h1.clone(), h2.clone());
        let joined = std::thread::scope(|scope| {
            let t1 = scope.spawn(move || {
                let mut ids = Vec::new();
                let shared_s = Session::new_draft("fake", "m", "/tmp");
                for i in 0..20 {
                    let s = Session::new_draft("fake", "m", "/tmp");
                    s1.save(&s, &[Message::user(format!("one-{i}"))])
                        .expect("save1");
                    ids.push(s.id);
                }
                s1.save(&shared_s, &[Message::user("from-one")])
                    .expect("shared1");
                ids.push(shared_s.id);
                ids
            });
            let t2 = scope.spawn(move || {
                let mut ids = Vec::new();
                for i in 0..20 {
                    let s = Session::new_draft("fake", "m", "/tmp");
                    s2.save(&s, &[Message::user(format!("two-{i}"))])
                        .expect("save2");
                    ids.push(s.id);
                }
                ids
            });
            (t1.join().expect("t1"), t2.join().expect("t2"))
        });
        let mut want: Vec<SessionId> = joined.0.iter().chain(&joined.1).copied().collect();
        want.sort();
        let fresh = SessionStore::open(&path).expect("fresh reopen");
        let mut got: Vec<SessionId> = fresh
            .list()
            .expect("list")
            .into_iter()
            .map(|s| s.id)
            .collect();
        got.sort();
        // t1's shared-id save raced only with itself (single writer
        // per id); every distinct session from both handles survives.
        assert_eq!(got, want);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    #[test]
    fn empty_and_whitespace_legacy_files_start_fresh_with_backup() {
        for bytes in [&b""[..], &b"  \n\t"[..]] {
            let path = temp_path("mig-empty");
            std::fs::write(&path, bytes).expect("write empty legacy");
            let store = SessionStore::open(&path).expect("empty legacy opens fresh");
            assert!(store.list().expect("list").is_empty());
            let s = sess("after empty", 100, 200);
            store
                .save(&s, &[Message::user("hi")])
                .expect("save on fresh db");
            drop(store);
            let bak = std::path::PathBuf::from(format!("{}.pre-cortexdb.bak", path.display()));
            assert_eq!(
                std::fs::read(&bak).expect("backup exists"),
                bytes.to_vec(),
                "original bytes preserved in backup"
            );
            assert!(!path.exists(), "empty legacy renamed onto backup");
            let _ = std::fs::remove_file(&bak);
            let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
        }
    }

    /// Child entry for the multi-process test (no-op without env).
    #[test]
    fn mp_child_entry() {
        let Ok(role) = std::env::var("PCX3_SESS_ROLE") else {
            return;
        };
        let path = std::env::var("PCX3_SESS_PATH").expect("path env");
        let tag = std::env::var("PCX3_SESS_TAG").unwrap_or_default();
        let store = SessionStore::open(&path).expect("child open");
        if role == "save" {
            for i in 0..15 {
                let mut s = Session::new_draft("fake", "m", "/tmp");
                s.title = Some(format!("child-{tag}-{i}"));
                store
                    .save(&s, &[Message::user(format!("child msg {tag} {i}"))])
                    .expect("child save");
            }
        }
    }

    #[test]
    fn multi_process_children_lose_nothing() {
        if std::env::var_os("PCX3_SESS_ROLE").is_some() {
            return;
        }
        let path = temp_path("mp-proc");
        // Parent handle opened BEFORE the children write: with the
        // old whole-file store its later save would erase the
        // children's sessions.
        let parent = SessionStore::open(&path).expect("parent open");
        let exe = std::env::current_exe().expect("exe");
        let mut children = Vec::new();
        for tag in ["a", "b"] {
            children.push(
                std::process::Command::new(&exe)
                    .args([
                        "--exact",
                        "session_store::tests::migration_tests::mp_child_entry",
                        "--nocapture",
                    ])
                    .env("PCX3_SESS_ROLE", "save")
                    .env("PCX3_SESS_PATH", &path)
                    .env("PCX3_SESS_TAG", tag)
                    .spawn()
                    .expect("spawn child"),
            );
        }
        for child in children {
            let out = child.wait_with_output().expect("wait child");
            assert!(
                out.status.success(),
                "child failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let own = Session::new_draft("fake", "m", "/tmp");
        parent
            .save(&own, &[Message::user("parent own")])
            .expect("parent save after children");
        drop(parent);
        let fresh = SessionStore::open(&path).expect("fresh reopen");
        let listed = fresh.list().expect("list");
        assert_eq!(listed.len(), 31, "2x15 child sessions + parent session");
        for tag in ["a", "b"] {
            for i in 0..15 {
                let title = format!("child-{tag}-{i}");
                assert!(
                    listed
                        .iter()
                        .any(|s| s.title.as_deref() == Some(title.as_str())),
                    "missing {title}"
                );
            }
        }
        assert!(listed.iter().any(|s| s.id == own.id));
        drop(fresh);
        let _ = std::fs::remove_dir_all(format!("{}.cdb", path.display()));
    }

    /// Synthetic media payload (alphabet bytes, one padding char).
    const MEDIA_PAYLOAD: &str =
        "QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ejAxMjM0NTY3ODk=";

    use primecortex_types::ContentPart;

    fn media_session() -> Session {
        Session::new_draft("fake", "fake-model", "/tmp")
    }

    fn media_transcript() -> Vec<Message> {
        vec![Message::user_with_parts(vec![
            ContentPart::Text {
                text: "look at this".into(),
            },
            ContentPart::Media {
                mime_type: "image/png".into(),
                data_base64: MEDIA_PAYLOAD.into(),
                filename: Some("shot.png".into()),
            },
        ])]
    }

    fn raw_message_bytes(store: &SessionStore, id: uuid::Uuid, seq: u64) -> Vec<u8> {
        use crate::session_store::api::{T_MESSAGES, message_key};
        store
            .db
            .get(T_MESSAGES, &message_key(&id.to_string(), seq))
            .expect("db get")
            .expect("stored row")
    }

    #[test]
    fn strip_policy_stores_placeholder_without_media_bytes() {
        let store = SessionStore::in_memory()
            .expect("store")
            .with_media_policy(MediaPolicy::Strip);
        let s = media_session();
        let msgs = media_transcript();
        store.save(&s, &msgs).expect("save");
        let (_, back) = store.load(s.id).expect("load");
        let text = back[0].plain_text();
        assert!(
            text.contains(
                "[media stripped: image/png · shot.png · 62 bytes · sha256:4cd9b5ccaa6ec2f1]"
            ),
            "placeholder with mime/size/digest: {text}"
        );
        assert!(
            !back[0]
                .content
                .iter()
                .any(|p| matches!(p, ContentPart::Media { .. })),
            "loaded transcript must carry no media part"
        );
        // The raw stored bytes contain no fragment of the payload.
        let raw = raw_message_bytes(&store, s.id, 0);
        let raw_text = String::from_utf8_lossy(&raw);
        // SAFETY-UTF8: the `MEDIA_PAYLOAD` constant is ASCII-only.
        #[allow(clippy::string_slice)]
        let fragment = &MEDIA_PAYLOAD[..32];
        assert!(
            !raw_text.contains(fragment),
            "stored bytes must not contain the media payload fragment"
        );
        assert!(raw_text.contains("media stripped"));
        // Caller history is never mutated by a stripped save.
        assert!(matches!(msgs[0].content[1], ContentPart::Media { .. }));
    }

    #[test]
    fn keep_policy_round_trips_media_byte_identical() {
        let store = SessionStore::in_memory().expect("store");
        let s = media_session();
        let msgs = media_transcript();
        store.save(&s, &msgs).expect("save");
        let (_, back) = store.load(s.id).expect("load");
        assert_eq!(back, msgs, "Keep must round-trip media unchanged");
    }

    #[test]
    fn strip_policy_save_twice_stores_identical_bytes() {
        let store = SessionStore::in_memory()
            .expect("store")
            .with_media_policy(MediaPolicy::Strip);
        let s = media_session();
        let msgs = media_transcript();
        store.save(&s, &msgs).expect("save1");
        let first = raw_message_bytes(&store, s.id, 0);
        store.save(&s, &msgs).expect("save2");
        let second = raw_message_bytes(&store, s.id, 0);
        assert_eq!(first, second, "strip must be idempotent across saves");
        let plain = vec![Message::user("no media here")];
        store.save(&s, &plain).expect("save plain");
        let (_, back) = store.load(s.id).expect("load plain");
        assert_eq!(back, plain, "non-media messages untouched under Strip");
    }

    #[cfg(unix)]
    #[test]
    fn open_tightens_preexisting_cdb_dir_to_0700() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = temp_path("dir-mode");
        let cdb_dir = std::path::PathBuf::from(format!("{}.cdb", path.display()));
        std::fs::create_dir_all(&cdb_dir).expect("pre-create cdb dir");
        std::fs::set_permissions(&cdb_dir, std::fs::Permissions::from_mode(0o755))
            .expect("set 0755");
        let store = SessionStore::open(&path).expect("open");
        let mode = std::fs::metadata(&cdb_dir)
            .expect("cdb meta")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o700,
            ".cdb dir must be tightened to 0700 on open"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&cdb_dir);
    }
}
