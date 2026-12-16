// T32 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T32 review item 2: subject-scoped lessons serve in a new
//! workspace iff the subject exists there.

use primecortex_memory::MemoryStore;
use primecortex_memory::fingerprint::{
    subject_probe, subject_scope, workspace_scope, workspace_subjects,
};
use primecortex_memory::lessons::{Lesson, LessonProvenance};

const BASE: i64 = 1_700_000_000;

fn lesson(text: &str, scope: &str) -> Lesson {
    let mut lesson = Lesson::new(text, LessonProvenance::verified("t32", "s1", BASE));
    lesson.scope_glob = scope.to_owned();
    lesson
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!(
        "pc-t32-subject-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

#[test]
fn subject_lesson_served_when_subject_exists_in_new_workspace() {
    // T32 review item 2: a lesson about subject `tool`, written in
    // a {tool, cities.csv} workspace, serves in {tool, words.txt}
    // (subject exists, structure differs) and not in
    // {other, words.txt} (subject absent).
    #[cfg(unix)]
    fn make_exec(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perm = std::fs::metadata(path).expect("meta").permissions();
        perm.set_mode(0o755);
        std::fs::set_permissions(path, perm).expect("chmod");
    }
    #[cfg(not(unix))]
    fn make_exec(_path: &std::path::Path) {}

    let a = temp_dir("subj-a");
    let b = temp_dir("subj-b");
    let c = temp_dir("subj-c");
    for (dir, subj, data) in [
        (&a, "tool", "cities.csv"),
        (&b, "tool", "words.txt"),
        (&c, "other", "words.txt"),
    ] {
        std::fs::write(dir.join(subj), "#!/bin/sh\n").expect("subject script");
        make_exec(&dir.join(subj));
        std::fs::write(dir.join(data), "x").expect("data file");
    }
    let fp_a = workspace_scope(&a).expect("fp a");
    let fp_b = workspace_scope(&b).expect("fp b");
    assert_ne!(fp_a, fp_b, "structures differ (cities.csv vs words.txt)");

    let store = MemoryStore::in_memory().expect("store");
    let scope = subject_scope("tool", Some(&fp_a));
    store
        .upsert_lesson(&lesson(
            "When `./tool` fails, retry it with the changed arguments `./tool --format=json` instead",
            &scope,
        ))
        .expect("write subject lesson");

    // Served in b via the subject probe (tool exists there).
    let subjects_b = workspace_subjects(&b);
    assert!(
        subjects_b.iter().any(|s| s == "tool"),
        "subjects b: {subjects_b:?}"
    );
    let hits_b = store
        .lessons_for_fingerprint(&subject_probe("tool"))
        .expect("query b");
    assert_eq!(hits_b.len(), 1, "subject present in new workspace: served");

    // Not served in c: no `tool` subject there, fp differs too.
    let subjects_c = workspace_subjects(&c);
    assert!(
        !subjects_c.iter().any(|s| s == "tool"),
        "subjects c: {subjects_c:?}"
    );
    for probe in subjects_c.iter().map(|s| subject_probe(s)) {
        assert!(
            store
                .lessons_for_fingerprint(&probe)
                .expect("query c")
                .is_empty(),
            "subject absent: not served ({probe})"
        );
    }
    assert!(
        store
            .lessons_for_fingerprint(&fp_b)
            .expect("query fp b")
            .is_empty(),
        "different structure fp alone must not serve a subject lesson"
    );
    // Exact-fp probe from a's own structure still serves (precision).
    assert_eq!(
        store
            .lessons_for_fingerprint(&fp_a)
            .expect("query fp a")
            .len(),
        1
    );
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
    let _ = std::fs::remove_dir_all(&c);
}
