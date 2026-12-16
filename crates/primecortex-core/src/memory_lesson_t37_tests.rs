//! T37 item 1 proof: an agent-reported lesson naming an
//! existing workspace executable transfers by subject scope
//! to later workspaces of a different structure. (Split from
//! `memory_lesson::tests` for file size; needs the crate's
//! tool registry, so it stays a crate-internal test module.)

use super::*;
use crate::agent_tools::{CoreToolDeps, register_core_agent_tools};
use primecortex_tools::ToolRegistry;
use std::sync::{Arc, Mutex};

// T37 item 1: an agent-reported lesson naming an existing
// workspace executable (`./tool`) stores under the subject
// scope `subj:tool|fpws:<writer fp>` and serves in later
// workspaces (different data file, different fpws) where
// `./tool` exists — never where it does not. The bare-word
// form ("workspace tool") derives the same subject.
#[tokio::test]
async fn agent_lesson_naming_workspace_tool_transfers_by_subject() {
    fn make_ws(tag: &str, files: &[&str]) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("pc-t37-ws-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        for (name, exec) in files.iter().map(|f| {
            if let Some(stem) = f.strip_suffix("+x") {
                (stem, true)
            } else {
                (*f, false)
            }
        }) {
            std::fs::write(dir.join(name), "#!/bin/sh\n").expect("fixture file");
            if exec {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let mut perm = std::fs::metadata(dir.join(name))
                        .expect("meta")
                        .permissions();
                    perm.set_mode(0o755);
                    std::fs::set_permissions(dir.join(name), perm).expect("chmod");
                }
            }
        }
        dir
    }
    fn ctx_for(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "t37-subject".to_owned(),
        }
    }

    let ws1 = make_ws("one", &["tool+x", "cities.csv"]);
    let ws2 = make_ws("two", &["tool+x", "words.txt"]);
    let ws3 = make_ws("three", &["tool+x", "numbers.txt"]);
    let ws_none = make_ws("none", &["other+x", "words.txt"]);
    let fp1 = primecortex_memory::workspace_scope(&ws1).expect("fp1");
    let fp2 = primecortex_memory::workspace_scope(&ws2).expect("fp2");
    assert_ne!(fp1, fp2, "structures differ per instance");

    let mem = Arc::new(Mutex::new(MemoryStore::in_memory().expect("mem")));
    let mut reg = ToolRegistry::new();
    register_core_agent_tools(
        &mut reg,
        &CoreToolDeps {
            memory_store: Some(Arc::clone(&mem)),
            ..Default::default()
        },
    );
    let text1 = "When running workspace ./tool for cities.csv, plain ./tool exits 2; \
                 use ./tool --format=json to emit machine-readable JSON with city \
                 and population.";
    let out = reg
        .dispatch(
            &ctx_for(&ws1),
            &primecortex_types::ToolCall {
                id: "t37-1".into(),
                name: "memory.add".into(),
                arguments: serde_json::json!({
                    "text": text1,
                    "kind": "lesson",
                    "trigger": "task_start",
                }),
            },
        )
        .await
        .expect("lesson add in ws1");
    assert!(out.content["lesson_id"].as_str().is_some(), "{out:?}");
    let text2 = "When workspace tool fails without format flag, retry with \
                 --format=json for JSON output.";
    reg.dispatch(
        &ctx_for(&ws1),
        &primecortex_types::ToolCall {
            id: "t37-2".into(),
            name: "memory.add".into(),
            arguments: serde_json::json!({
                "text": text2,
                "kind": "lesson",
                "trigger": "task_start",
            }),
        },
    )
    .await
    .expect("bare-word lesson add in ws1");

    let expected_scope = primecortex_memory::subject_scope("tool", Some(&fp1));
    {
        let guard = mem.lock().expect("lock");
        let lessons = guard.all_lessons().expect("lessons");
        assert_eq!(lessons.len(), 2, "both lessons stored: {lessons:?}");
        for lesson in &lessons {
            assert_eq!(
                lesson.scope_glob, expected_scope,
                "subject scope with writer fpws secondary: {}",
                lesson.text
            );
        }
    }
    // Served in ws2/ws3 (subject probe present), not in the
    // workspace without ./tool; exact-fp probe still precedes
    // the subject probe in TurnStructure order.
    let served_by = |store: &MemoryStore, dir: &std::path::Path| -> Vec<String> {
        // TurnStructure::probes order, replicated over the
        // public memory APIs: exact fpws first, then one
        // subject probe per subject present in the workspace.
        let mut probes: Vec<String> = Vec::new();
        if let Some(fp) = primecortex_memory::workspace_scope(dir) {
            probes.push(fp);
        }
        for subject in primecortex_memory::workspace_subjects(dir) {
            probes.push(primecortex_memory::subject_probe(&subject));
        }
        let mut ids = Vec::new();
        for probe in &probes {
            for lesson in store.lessons_for_fingerprint(probe).expect("query") {
                if !ids.contains(&lesson.id) {
                    ids.push(lesson.id);
                }
            }
        }
        ids
    };
    let guard = mem.lock().expect("lock");
    assert_eq!(served_by(&guard, &ws2).len(), 2, "served in ws2");
    assert_eq!(served_by(&guard, &ws3).len(), 2, "served in ws3");
    assert!(
        served_by(&guard, &ws_none).is_empty(),
        "not served without ./tool"
    );
    let mut probes2: Vec<String> = Vec::new();
    probes2.push(fp2.clone());
    for subject in primecortex_memory::workspace_subjects(&ws2) {
        probes2.push(primecortex_memory::subject_probe(&subject));
    }
    assert_eq!(probes2.first().map(String::as_str), Some(fp2.as_str()));
    assert!(
        probes2.contains(&primecortex_memory::subject_probe("tool")),
        "subject probe present in ws2: {probes2:?}"
    );
    // Attribution demotion covers subject-served lessons.
    let victim = guard.all_lessons().expect("lessons")[0].id.clone();
    drop(guard);
    {
        let guard = mem.lock().expect("lock");
        for _ in 0..2 {
            guard.record_unhelpful_injection(&victim).expect("demote");
        }
        let hits = guard
            .lessons_for_fingerprint(&primecortex_memory::subject_probe("tool"))
            .expect("subject query");
        assert!(
            hits.iter().all(|l| l.id != victim),
            "demoted subject lesson no longer served: {hits:?}"
        );
    }
    for dir in [&ws1, &ws2, &ws3, &ws_none] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
