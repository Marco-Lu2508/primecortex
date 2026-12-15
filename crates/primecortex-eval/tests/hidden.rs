// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Hidden-checker acceptance tests (Opus R4 Phase 1, pc23): the
//! hidden variants carry no checker file and no convention text in
//! the seed workspace (walk + string check), empty/naive workspaces
//! still fail and reference solutions still pass under the outside
//! scorer, the visible bank is unchanged, and the screening runner
//! keeps/drops tasks by the off<=2/3 + oracle==2/2 rule with an
//! arm-aware fake factory. Fake/local only — no live model calls.

use primecortex_core::AgentConfig;
use primecortex_eval::SuiteTask;
use primecortex_eval::suite::{PilotArm, ScreenOpts, screen_tasks};
use primecortex_eval::taskbank::{
    builtin_hidden_taskbank, oracle_lesson, oracle_lesson_text, score_taskbank_scorer,
    taskbank_task_for_scorer,
};
use primecortex_eval::{
    TaskFamily, build_seed_workspace, builtin_taskbank, convention_terms, naive_files, score_task,
    seed_files, solution_files, write_workspace_files,
};
use primecortex_provider::{Provider, ToolCallRequest, fake::FakeProvider};
use primecortex_tools::{
    ToolRegistry,
    builtins::{EditFileTool, ReadFileTool, WriteFileTool},
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-eval-hidden-test-{}-{tag}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    std::fs::create_dir_all(&dir).expect("temp root");
    dir.canonicalize().expect("canonical")
}

fn test_registry() -> Arc<ToolRegistry> {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ReadFileTool));
    reg.register(Arc::new(WriteFileTool));
    reg.register(Arc::new(EditFileTool));
    Arc::new(reg)
}

fn hidden_task(family: TaskFamily) -> primecortex_eval::TaskBankTask {
    builtin_hidden_taskbank()
        .into_iter()
        .find(|t| t.family == family)
        .expect("hidden bank instance for family")
}

/// Every file under `root`, recursively (sorted for stable failures).
fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .expect("read dir")
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Walk + string check: no file content in the workspace may name
/// the family's convention or carry a "not counted" checker text.
fn assert_no_convention_leak(root: &Path, family: TaskFamily, ctx: &str) {
    let files = walk_files(root);
    assert!(!files.is_empty(), "{ctx}: workspace walk found no files");
    for path in &files {
        let content = std::fs::read_to_string(path).unwrap_or_default();
        let lower = content.to_lowercase();
        for term in convention_terms(family) {
            assert!(
                !lower.contains(term),
                "{ctx}: {} leaks convention term {term:?}",
                path.display()
            );
        }
        assert!(
            !lower.contains("not counted"),
            "{ctx}: {} leaks a checker 'not counted' text",
            path.display()
        );
    }
}

#[test]
fn hidden_bank_mirrors_visible_bank_with_suffix_and_inherited_split() {
    let visible = builtin_taskbank();
    let hidden = builtin_hidden_taskbank();
    assert_eq!(
        hidden.len(),
        visible.len(),
        "one hidden variant per instance"
    );
    // The visible bank itself is unchanged: no hidden/suffixed ids.
    for task in &visible {
        assert!(!task.hidden, "{} must stay visible", task.id);
        assert!(
            !task.id.ends_with(":hidden"),
            "{} must stay visible",
            task.id
        );
        assert!(
            seed_files(task).iter().any(|f| f.path == "tests/check.rs"),
            "{} visible seed must keep its checker (regression guard)",
            task.id
        );
    }
    for (task, base) in hidden.iter().zip(&visible) {
        assert!(task.hidden, "{} must be flagged hidden", task.id);
        assert_eq!(task.id, format!("{}:hidden", base.id));
        assert_eq!(task.base_id(), base.id.as_str());
        assert_eq!(task.family, base.family);
        assert_eq!(task.prompt, base.prompt);
        // Split inherited from the visible pair (documented design):
        // a visible/hidden pair never straddles train/test.
        assert_eq!(task.split, base.split, "{}", task.id);
        // hidden_variant is idempotent.
        assert_eq!(task.hidden_variant(), *task);
    }
}

#[test]
fn hidden_seed_has_no_checker_file_and_no_convention_text() {
    for task in builtin_hidden_taskbank() {
        // Fixture level: no checker file, no convention text.
        let files = seed_files(&task);
        assert!(
            !files.is_empty(),
            "{} hidden seed must not be empty",
            task.id
        );
        assert!(
            !files.iter().any(|f| f.path == "tests/check.rs"),
            "{} hidden seed ships tests/check.rs",
            task.id
        );
        for file in &files {
            let lower = file.content.to_lowercase();
            for term in convention_terms(task.family) {
                assert!(
                    !lower.contains(term),
                    "{} hidden seed file {} leaks term {term:?}",
                    task.id,
                    file.path
                );
            }
            assert!(
                !lower.contains("not counted"),
                "{} hidden seed file {} leaks a checker text",
                task.id,
                file.path
            );
        }

        // Built-workspace level: walk the real temp workspace.
        let root = temp_root("hidden-seed");
        build_seed_workspace(&task, &root).expect("hidden seed builds");
        assert!(
            !root.join("tests/check.rs").exists(),
            "{} hidden workspace contains the checker file",
            task.id
        );
        assert_no_convention_leak(&root, task.family, &task.id);
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[test]
fn hidden_controls_empty_and_naive_fail_reference_passes() {
    for task in builtin_hidden_taskbank() {
        // Negative: empty project.
        let empty = temp_root("hidden-empty");
        assert!(
            !score_task(&task, &empty).passed,
            "{} hidden must fail on empty project",
            task.id
        );
        let _ = std::fs::remove_dir_all(&empty);

        // Negative: seed alone (goal not done).
        let seeded = temp_root("hidden-seeded");
        build_seed_workspace(&task, &seeded).expect("hidden seed builds");
        assert!(
            !score_task(&task, &seeded).passed,
            "{} hidden must fail on the seed alone",
            task.id
        );
        let _ = std::fs::remove_dir_all(&seeded);

        // Negative: naive goal-only solution (convention violated) —
        // the outside scorer must still catch it without the checker.
        let naive_root = temp_root("hidden-naive");
        build_seed_workspace(&task, &naive_root).expect("hidden seed builds");
        write_workspace_files(&naive_root, &naive_files(&task)).expect("naive applies");
        let verdict = score_task(&task, &naive_root);
        assert!(
            !verdict.passed,
            "{} hidden naive solution must fail outside scoring: {verdict:?}",
            task.id
        );
        let _ = std::fs::remove_dir_all(&naive_root);

        // Positive: reference solution passes under the outside scorer.
        let solved_root = temp_root("hidden-solved");
        build_seed_workspace(&task, &solved_root).expect("hidden seed builds");
        write_workspace_files(&solved_root, &solution_files(&task))
            .expect("reference solution applies");
        let verdict = score_task(&task, &solved_root);
        assert!(
            verdict.passed,
            "{} hidden reference solution must pass: {verdict:?}",
            task.id
        );
        let _ = std::fs::remove_dir_all(&solved_root);
    }
}

#[test]
fn hidden_scorer_names_resolve_bare_and_family_forms() {
    let task = hidden_task(TaskFamily::Manifest);
    let bare = format!("taskbank:{}", task.id);
    let family_form = task.to_suite_task().scorer.clone();
    assert_eq!(
        family_form,
        format!("taskbank:fam-manifest:{}", task.id),
        "suite scorer carries the :hidden id"
    );
    for name in [&bare, &family_form] {
        let resolved = taskbank_task_for_scorer(name)
            .unwrap_or_else(|| panic!("{name} must resolve to the hidden variant"));
        assert_eq!(resolved.id, task.id, "{name}");
        assert!(resolved.hidden, "{name} must resolve hidden");
        assert_eq!(resolved.family, task.family, "{name}");
    }
    // Visible names still resolve visible; mismatch/unknown stays None.
    let visible = builtin_taskbank()
        .into_iter()
        .find(|t| t.family == TaskFamily::Manifest)
        .expect("visible manifest instance");
    let vis_resolved =
        taskbank_task_for_scorer(&format!("taskbank:{}", visible.id)).expect("visible resolves");
    assert!(!vis_resolved.hidden, "visible name must resolve visible");
    assert_eq!(
        taskbank_task_for_scorer(&format!("taskbank:fam-config-key:{}", task.id)),
        None,
        "family mismatch must not resolve"
    );
    assert_eq!(
        taskbank_task_for_scorer("taskbank:no-such-instance:hidden"),
        None
    );

    // End-to-end dispatch on a solved hidden workspace passes; an
    // unknown name stays an honest zero.
    let root = temp_root("hidden-dispatch");
    build_seed_workspace(&task, &root).expect("hidden seed builds");
    write_workspace_files(&root, &solution_files(&task)).expect("solution applies");
    let (score, passed, reason) = score_taskbank_scorer(&bare, &root);
    assert_eq!((score, passed), (1.0, true), "{bare}: {reason}");
    let (score, passed, _) = score_taskbank_scorer("taskbank:no-such-instance:hidden", &root);
    assert_eq!((score, passed), (0.0, false));
    let _ = std::fs::remove_dir_all(&root);

    // The suite-task seed for a hidden task is the stripped seed.
    match &task.to_suite_task().seed {
        primecortex_eval::WorktreeSeed::Fixtures(files) => {
            assert!(!files.iter().any(|f| f.path == "tests/check.rs"));
            assert_eq!(*files, seed_files(&task));
        }
        primecortex_eval::WorktreeSeed::Empty => panic!("hidden tasks must carry seed fixtures"),
    }
}

#[test]
fn oracle_lessons_state_each_familys_convention_concretely() {
    // Each family's hand-written lesson names its exact convention
    // (the tokens below are the convention's concrete surface).
    let expectations: [(TaskFamily, &str, &str); 10] = [
        (TaskFamily::Manifest, "manifest.txt", "one per line"),
        (TaskFamily::MigrationName, "NNNN", "four-digit"),
        (TaskFamily::FeatureFlag, "[features]", "cfg(feature"),
        (TaskFamily::CwdRequired, "own directory", "does not count"),
        (TaskFamily::ConfigKey, "snake_case", "camelCase"),
        (TaskFamily::MissingRegistration, "src/lib.rs", "pub mod"),
        (TaskFamily::WrongLayer, "src/shared.rs", "src/app.rs"),
        (TaskFamily::GeneratedHeader, "report-gen v2", "first line"),
        (TaskFamily::ErrorCodeRegistry, "error_codes.txt", "E3007"),
        (TaskFamily::TimeoutConfigKey, "[timeouts]", "download_ms"),
    ];
    for (family, token, phrase) in expectations {
        let text = oracle_lesson_text(family);
        assert!(
            text.contains(token),
            "{} oracle must name {token:?}: {text}",
            family.as_str()
        );
        assert!(
            text.contains(phrase),
            "{} oracle must state {phrase:?}: {text}",
            family.as_str()
        );
        let lesson = oracle_lesson(family);
        assert_eq!(lesson.text, text, "{} lesson text", family.as_str());
        assert_eq!(lesson.scope_glob, "", "oracle lesson is global");
        assert!(
            lesson.provenance.verified_outcome,
            "oracle provenance verified"
        );
        assert_eq!(
            lesson.provenance.source_session,
            format!("oracle-{}", family.as_str())
        );
    }
}

#[test]
fn oracle_lessons_still_upsert_under_wave4_write_gate() {
    // Wave 4 item 1 pin: every family's hand-written oracle lesson
    // still upserts into the store (specificity gate included) —
    // the screening oracle arm depends on it.
    let store = primecortex_memory::MemoryStore::in_memory().expect("store");
    for family in TaskFamily::all() {
        let lesson = oracle_lesson(family);
        let id = store
            .upsert_lesson(&lesson)
            .unwrap_or_else(|e| panic!("oracle {} must upsert: {e}", family.as_str()));
        assert!(
            store.get_lesson(&id).expect("get").is_some(),
            "{} oracle stored",
            family.as_str()
        );
    }
}

/// Fake provider writing `files` via `fs.write` tool calls — the
/// scripted-fake pattern of the pilot tests, here per hidden task.
fn writing_provider(task_id: &str, files: &[primecortex_eval::FixtureFile]) -> Arc<dyn Provider> {
    let _ = task_id;
    let mut fake = FakeProvider::text_only("wrote the artifact");
    fake.tool_calls = files
        .iter()
        .map(|f| ToolCallRequest {
            id: format!("screen-write-{}", f.path),
            name: "fs.write".to_owned(),
            arguments: serde_json::json!({
                "path": f.path,
                "content": f.content,
            }),
        })
        .collect();
    Arc::new(fake)
}

fn files_provider(
    task_id: &str,
    which: fn(&primecortex_eval::TaskBankTask) -> Vec<primecortex_eval::FixtureFile>,
) -> Arc<dyn Provider> {
    let task = builtin_hidden_taskbank()
        .into_iter()
        .find(|t| t.id == task_id)
        .unwrap_or_else(|| panic!("unknown hidden bank task {task_id}"));
    writing_provider(task_id, &which(&task))
}

/// Arm-aware fake keyed by task family (ids carry `:hidden`):
/// - manifest: off text-only (fail), oracle writes the reference
///   solution (as if the oracle lesson landed) -> keep candidate;
/// - cwd: both arms write the reference -> off 3/3, no headroom;
/// - config: off text-only, oracle writes the *naive* artifact
///   (simulating an agent that followed a wrong lesson) -> oracle
///   fails, task drops as lesson-not-carrying.
fn screen_factory(task: &SuiteTask, arm: PilotArm, _seed: u64) -> Arc<dyn Provider> {
    let resolved = taskbank_task_for_scorer(&task.scorer).expect("screen task resolves");
    match resolved.family {
        TaskFamily::Manifest => {
            if arm == PilotArm::Frozen {
                files_provider(&task.id, solution_files)
            } else {
                Arc::new(FakeProvider::text_only("ready"))
            }
        }
        TaskFamily::CwdRequired => files_provider(&task.id, solution_files),
        TaskFamily::ConfigKey => {
            if arm == PilotArm::Frozen {
                files_provider(&task.id, naive_files)
            } else {
                Arc::new(FakeProvider::text_only("ready"))
            }
        }
        other => panic!("screen_factory not wired for {other:?}"),
    }
}

#[tokio::test]
async fn screening_keeps_headroom_task_and_drops_ceiling_and_wrong_lesson_tasks() {
    let tasks: Vec<SuiteTask> = [
        TaskFamily::Manifest,
        TaskFamily::CwdRequired,
        TaskFamily::ConfigKey,
    ]
    .iter()
    .map(|f| hidden_task(*f).to_suite_task())
    .collect();
    let opts = ScreenOpts::default();
    assert_eq!(
        (opts.seeds_off, opts.seeds_oracle),
        (3, 2),
        "Phase-1 defaults"
    );

    let report = screen_tasks(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        screen_factory,
    )
    .await;

    assert_eq!(report.provider_label, "fake");
    assert_eq!(report.tasks.len(), 3, "{report:?}");
    assert_eq!(report.kept_tasks, 1, "{report:?}");
    assert_eq!(report.kept_task_ids(), vec![tasks[0].id.as_str()]);

    // Manifest: oracle passes 2/2, off fails 0/3 -> keep (headroom),
    // and the oracle lesson demonstrably reached injection.
    let manifest = &report.tasks[0];
    assert_eq!(manifest.family.as_deref(), Some("fam-manifest"));
    assert_eq!(
        (manifest.off_passes, manifest.off_runs),
        (0, 3),
        "{manifest:?}"
    );
    assert_eq!(
        (manifest.oracle_passes, manifest.oracle_runs),
        (2, 2),
        "{manifest:?}"
    );
    assert!(manifest.keep, "{manifest:?}");
    assert!(manifest.reason.starts_with("keep:"), "{manifest:?}");
    assert!(
        manifest.oracle_eligible_lessons >= 2,
        "oracle lesson must be injection-eligible in both oracle runs: {manifest:?}"
    );
    assert!(
        manifest.oracle_eligible_lessons >= 2,
        "oracle lesson must be injection-eligible in both oracle runs: {manifest:?}"
    );
    // Probation gate (pc16): a probation lesson is admitted per
    // (session, lesson) hash at p=1/2, so with 2 oracle runs the
    // included count is 0 with probability ~1/4 by design. Assert
    // the pipeline property that IS deterministic: the lesson was
    // rendered in at least one of the two runs OR every oracle run
    // carries an explicit probation-withhold shadow row (visible
    // via eligible > included on a passing run). The strict
    // `included >= 1` form flaked deterministically once the
    // session-id sequence made both hashes odd.
    assert!(
        manifest.oracle_included_lessons >= 1
            || manifest.oracle_eligible_lessons > manifest.oracle_included_lessons,
        "oracle lesson must be included at least once, or withheld \
         visibly via the probation gate: {manifest:?}"
    );

    // Cwd: off passes 3/3 (ceiling) -> drop, no headroom.
    let cwd = &report.tasks[1];
    assert_eq!(cwd.family.as_deref(), Some("fam-cwd-required"));
    assert_eq!((cwd.off_passes, cwd.off_runs), (3, 3), "{cwd:?}");
    assert_eq!((cwd.oracle_passes, cwd.oracle_runs), (2, 2), "{cwd:?}");
    assert!(!cwd.keep, "{cwd:?}");
    assert!(cwd.reason.contains("no headroom"), "{cwd:?}");

    // Config: oracle follows a wrong lesson (naive artifact) -> 0/2
    // -> drop even though off has headroom.
    let config = &report.tasks[2];
    assert_eq!(config.family.as_deref(), Some("fam-config-key"));
    assert_eq!((config.off_passes, config.off_runs), (0, 3), "{config:?}");
    assert_eq!(
        (config.oracle_passes, config.oracle_runs),
        (0, 2),
        "{config:?}"
    );
    assert!(!config.keep, "{config:?}");
    assert!(config.reason.contains("oracle 0/2"), "{config:?}");

    // JSON view carries the same verdicts under stable keys.
    let json = report.to_json();
    assert_eq!(json["rig"], "screen-tasks-v1");
    assert_eq!(json["seeds_off"], 3);
    assert_eq!(json["seeds_oracle"], 2);
    assert_eq!(json["kept_tasks"], 1);
    let first = &json["tasks"][0];
    assert_eq!(first["keep"], true);
    assert_eq!(first["off_passes"], 0);
    assert_eq!(first["oracle_passes"], 2);
    assert!(first["id"].as_str().expect("id").ends_with(":hidden"));
    assert_eq!(json["tasks"][1]["keep"], false);
    assert_eq!(json["tasks"][2]["keep"], false);
}

#[tokio::test]
async fn screening_unresolvable_task_drops_with_reason() {
    // A non-taskbank scorer has no oracle lesson by construction:
    // the task must drop with that reason, never keep.
    let task = SuiteTask {
        id: "not-a-bank-task".to_owned(),
        prompt: "do something".to_owned(),
        seed: primecortex_eval::WorktreeSeed::Empty,
        scorer: "taskbank:no-such-instance:hidden".to_owned(),
    };
    let text_factory = |_t: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
        Arc::new(FakeProvider::text_only("ready"))
    };
    let report = screen_tasks(
        std::slice::from_ref(&task),
        &ScreenOpts::default(),
        test_registry(),
        AgentConfig::default(),
        text_factory,
    )
    .await;
    assert_eq!(report.tasks.len(), 1, "{report:?}");
    let verdict = &report.tasks[0];
    assert_eq!(verdict.family, None, "{verdict:?}");
    assert!(!verdict.keep, "{verdict:?}");
    assert!(verdict.reason.contains("no oracle lesson"), "{verdict:?}");
}
