//! Honest store counting for the learning track (T32 item 1):
//! lessons in all scopes, reflections, playbook entries, read
//! by the writer's `.cdb` path rule without creating stores.

use std::path::Path;

/// Honest store counts for one data dir (T32 item 1): lessons in
/// **all scopes**, reflections, playbook entries — the deltas the
/// row note stamps. The writer opens `<dir>/memory.db`, which
/// lands on disk as the `memory.db.cdb` directory (same rule for
/// `sessions.db.cdb`); an earlier counter stat'ed `memory.db`
/// (never exists) and counted only the global scope, so it
/// reported 0 unconditionally. Missing stores count 0 and are
/// never created by counting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct StoreCounts {
    /// Lessons across all scopes.
    pub lessons: i64,
    /// Reflection rows across all sessions.
    pub reflections: i64,
    /// Playbook entries.
    pub playbook: i64,
}

/// Read the three counts for `data_dir` (0 for absent stores).
#[must_use]
pub(crate) fn store_counts(data_dir: &Path) -> StoreCounts {
    let mut counts = StoreCounts::default();
    if data_dir.join("memory.db.cdb").exists()
        && let Ok(store) = primecortex_memory::MemoryStore::open(data_dir.join("memory.db"))
    {
        counts.lessons = store.count_lessons().map_or(0, |n| n as i64);
        counts.playbook = primecortex_memory::load_playbook(&store).map_or(0, |v| v.len() as i64);
    }
    if data_dir.join("sessions.db.cdb").exists()
        && let Ok(sessions) = primecortex_core::SessionStore::open(data_dir.join("sessions.db"))
    {
        counts.reflections = sessions.count_reflections().map_or(0, |n| n as i64);
    }
    counts
}

/// T46 verdict feed (learning track): record this run's grade
/// as an external session verdict so lesson counters move
/// exactly as with a user reporting the outcome. Best effort;
/// missing stores are a silent no-op.
pub(crate) fn feed_session_verdict(
    data_dir: &Path,
    session_id: &str,
    passed: bool,
    steps: Option<u64>,
    calls: &[String],
) {
    if let (Ok(memory), Ok(sessions)) = (
        primecortex_memory::MemoryStore::open(data_dir.join("memory.db")),
        primecortex_core::SessionStore::open(data_dir.join("sessions.db")),
    ) {
        let _ = primecortex_core::record_session_verdict(
            &memory,
            &sessions,
            session_id,
            primecortex_core::SessionVerdict {
                outcome: Some(passed),
                steps: steps.and_then(|s| i64::try_from(s).ok()),
                feedback: None,
                needs_reflection: false,
            },
            calls,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_lesson_in_real_store_counts_one() {
        // T32 item 1 regression: the writer opens `<dir>/memory.db`
        // which lands on disk as `memory.db.cdb`; the old counter
        // stat'ed `memory.db` (never exists) and counted only the
        // global scope, so a scoped lesson read back as 0.
        let dir = std::env::temp_dir().join(format!(
            "pc-t32-counter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        {
            let store =
                primecortex_memory::MemoryStore::open(dir.join("memory.db")).expect("open store");
            let mut lesson = primecortex_memory::Lesson::new(
                "When running schema migrations, run `sqlx migrate run` for this project setup",
                // Fresh timestamp: open-time TTL prune (90d unused)
                // would otherwise delete the row before counting.
                primecortex_memory::LessonProvenance::verified(
                    "t32",
                    "s1",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(1_700_000_000, |d| d.as_secs() as i64),
                ),
            );
            lesson.scope_glob = "migrations/**".to_owned();
            store.upsert_lesson(&lesson).expect("write lesson");
        }
        assert!(
            dir.join("memory.db.cdb").exists(),
            "cdb dir must exist after writer open: {:?}",
            std::fs::read_dir(&dir)
                .map(|rd| rd.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );
        assert_eq!(store_counts(&dir).lessons, 1, "scoped lesson must count");
        // Reflections and playbook count through the same .cdb rule.
        {
            let sessions = primecortex_core::SessionStore::open(dir.join("sessions.db"))
                .expect("open sessions");
            sessions
                .add_reflection(&primecortex_core::reflect::Reflection {
                    session_id: "s1".into(),
                    trigger: primecortex_core::reflect::ReflectionTrigger::TurnOutcome {
                        outcome: "failure",
                    },
                    text: "first attempt failed on the flag".into(),
                    evidence_ids: Vec::new(),
                    created_at: 1_700_000_100,
                })
                .expect("add reflection");
        }
        {
            let store = primecortex_memory::MemoryStore::open(dir.join("memory.db"))
                .expect("reopen memory");
            primecortex_memory::save_playbook_entry(
                &store,
                &primecortex_memory::PlaybookEntry {
                    id: String::new(),
                    heading: "migrations".into(),
                    bullet: "run the migrate command before tests".into(),
                    helpful: 0,
                    harmful: 0,
                    updated_at: 1_700_000_200,
                },
            )
            .expect("save playbook");
        }
        let counts = store_counts(&dir);
        assert_eq!(counts.lessons, 1, "{counts:?}");
        assert_eq!(counts.reflections, 1, "{counts:?}");
        assert!(
            counts.playbook >= 1,
            "playbook entry must count: {counts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
