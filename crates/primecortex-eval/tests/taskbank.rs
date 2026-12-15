// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Task-bank acceptance tests (Phase 3a): family/instance counts,
//! deterministic disjoint splits, seed-builder + scorer controls
//! (empty project and naive goal-only solutions must fail, the
//! reference solution must pass), prompt leak checks, and the fake
//! mechanics run. Fake/local only — no live model calls.

use primecortex_core::AgentConfig;
use primecortex_eval::{
    TaskFamily, TaskSplit, build_seed_workspace, builtin_taskbank, convention_terms, naive_files,
    run_fake_taskbank_mechanics, score_config_key, score_cwd_required, score_error_code_registry,
    score_feature_flag, score_generated_header, score_manifest, score_migration_name,
    score_missing_registration, score_task, score_timeout_config_key, score_wrong_layer,
    seed_files, solution_files, split_for_id, write_workspace_files,
};
use primecortex_tools::{
    ToolRegistry,
    builtins::{EditFileTool, ReadFileTool, WriteFileTool},
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-eval-taskbank-test-{}-{tag}-{}",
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

#[test]
fn bank_has_at_least_five_families_with_at_least_four_instances_each() {
    let bank = builtin_taskbank();
    let mut by_family: BTreeMap<&str, usize> = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for task in &bank {
        *by_family.entry(task.family.as_str()).or_insert(0) += 1;
        assert!(ids.insert(task.id.clone()), "duplicate id {}", task.id);
        assert!(!task.prompt.is_empty(), "{} prompt empty", task.id);
        assert!(
            !seed_files(task).is_empty(),
            "{} has no seed files",
            task.id
        );
        assert!(
            !solution_files(task).is_empty(),
            "{} has no reference solution",
            task.id
        );
        assert!(
            !naive_files(task).is_empty(),
            "{} has no naive control",
            task.id
        );
    }
    assert!(
        by_family.len() >= 10,
        "at least 10 families required (Wave 4 bank expansion): {by_family:?}"
    );
    for (family, count) in &by_family {
        assert!(*count >= 4, "family {family} has {count} instances (< 4)");
    }
    // Wave 4 families carry >= 6 instances each (spec item 8).
    for family in [
        "fam-missing-registration",
        "fam-wrong-layer",
        "fam-generated-header",
        "fam-error-code-registry",
        "fam-timeout-config-key",
    ] {
        assert!(
            by_family.get(family).copied().unwrap_or(0) >= 6,
            "Wave 4 family {family} needs >= 6 instances: {by_family:?}"
        );
    }
    assert_eq!(TaskFamily::all().len(), 10);
    for family in TaskFamily::all() {
        assert!(
            by_family.contains_key(family.as_str()),
            "family {} missing from bank",
            family.as_str()
        );
        assert_eq!(TaskFamily::parse(family.as_str()), Some(family));
    }
    assert_eq!(TaskSplit::parse("train"), Some(TaskSplit::Train));
    assert_eq!(TaskSplit::parse("test"), Some(TaskSplit::Test));
    assert_eq!(TaskSplit::parse("heldout"), None);
}

#[test]
fn split_is_deterministic_disjoint_and_mixed_per_family() {
    let bank = builtin_taskbank();
    let again = builtin_taskbank();
    assert_eq!(bank.len(), again.len());
    let mut train_ids = BTreeSet::new();
    let mut test_ids = BTreeSet::new();
    let mut splits_by_family: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (task, repeat) in bank.iter().zip(&again) {
        // Deterministic: hash rule reproduces the stored split, and
        // rebuilding the bank reproduces it again.
        assert_eq!(task.split, split_for_id(&task.id), "{}", task.id);
        assert_eq!(task.split, repeat.split, "{}", task.id);
        match task.split {
            TaskSplit::Train => {
                assert!(train_ids.insert(task.id.clone()));
            }
            TaskSplit::Test => {
                assert!(test_ids.insert(task.id.clone()));
            }
        }
        splits_by_family
            .entry(task.family.as_str())
            .or_default()
            .insert(task.split.as_str());
    }
    assert!(
        train_ids.is_disjoint(&test_ids),
        "no instance may be in both splits"
    );
    assert!(
        !train_ids.is_empty() && !test_ids.is_empty(),
        "both splits used"
    );
    for (family, splits) in &splits_by_family {
        assert_eq!(
            splits.len(),
            2,
            "family {family} needs both train and test instances: {splits:?}"
        );
    }
}

#[test]
fn scorer_rejects_empty_project_and_seed_only_workspace() {
    for task in builtin_taskbank() {
        // Negative control 1: completely empty project.
        let empty = temp_root("empty");
        let verdict = score_task(&task, &empty);
        assert!(
            !verdict.passed,
            "{} must fail on an empty project: {verdict:?}",
            task.id
        );
        assert!(!verdict.reason.is_empty(), "{}: empty reason", task.id);
        let _ = std::fs::remove_dir_all(&empty);

        // Negative control 2: the seed as built (structure and
        // checker present, goal not yet done) must also fail.
        let seeded = temp_root("seeded");
        let written = build_seed_workspace(&task, &seeded).expect("seed builds");
        assert!(written >= 3, "{}: seed too thin ({written})", task.id);
        let verdict = score_task(&task, &seeded);
        assert!(
            !verdict.passed,
            "{} must fail on the seed alone: {verdict:?}",
            task.id
        );
        let _ = std::fs::remove_dir_all(&seeded);
    }
}

#[test]
fn naive_goal_only_solution_fails_and_reference_solution_passes() {
    for task in builtin_taskbank() {
        // Naive control: visible goal met, hidden convention
        // violated. This is the failure type the proof measures, so
        // the scorer must reject it for every instance.
        let naive_root = temp_root("naive");
        build_seed_workspace(&task, &naive_root).expect("seed builds");
        write_workspace_files(&naive_root, &naive_files(&task)).expect("naive applies");
        let verdict = score_task(&task, &naive_root);
        assert!(
            !verdict.passed,
            "{} naive (convention-violating) solution must fail: {verdict:?}",
            task.id
        );
        let _ = std::fs::remove_dir_all(&naive_root);

        // Positive control: seed + reference solution passes.
        let solved_root = temp_root("solved");
        build_seed_workspace(&task, &solved_root).expect("seed builds");
        write_workspace_files(&solved_root, &solution_files(&task))
            .expect("reference solution applies");
        let verdict = score_task(&task, &solved_root);
        assert!(
            verdict.passed,
            "{} reference solution must pass: {verdict:?}",
            task.id
        );
        let _ = std::fs::remove_dir_all(&solved_root);
    }
}

#[test]
fn per_family_scorer_functions_match_dispatch() {
    for task in builtin_taskbank() {
        let root = temp_root("familyfn");
        build_seed_workspace(&task, &root).expect("seed builds");
        write_workspace_files(&root, &solution_files(&task)).expect("solution applies");
        let via_family = match task.family {
            TaskFamily::Manifest => score_manifest(&task, &root),
            TaskFamily::MigrationName => score_migration_name(&task, &root),
            TaskFamily::FeatureFlag => score_feature_flag(&task, &root),
            TaskFamily::CwdRequired => score_cwd_required(&task, &root),
            TaskFamily::ConfigKey => score_config_key(&task, &root),
            TaskFamily::MissingRegistration => score_missing_registration(&task, &root),
            TaskFamily::WrongLayer => score_wrong_layer(&task, &root),
            TaskFamily::GeneratedHeader => score_generated_header(&task, &root),
            TaskFamily::ErrorCodeRegistry => score_error_code_registry(&task, &root),
            TaskFamily::TimeoutConfigKey => score_timeout_config_key(&task, &root),
        };
        let via_dispatch = score_task(&task, &root);
        assert_eq!(
            via_family, via_dispatch,
            "{}: family scorer disagrees with dispatch",
            task.id
        );
        assert!(via_family.passed, "{}: {}", task.id, via_family.reason);
        let _ = std::fs::remove_dir_all(&root);
    }

    // Cross-family misuse fails closed instead of passing silently.
    let bank = builtin_taskbank();
    let manifest_task = bank
        .iter()
        .find(|t| t.family == TaskFamily::Manifest)
        .expect("manifest instance");
    let root = temp_root("mismatch");
    build_seed_workspace(manifest_task, &root).expect("seed builds");
    write_workspace_files(&root, &solution_files(manifest_task)).expect("solution applies");
    let wrong = score_config_key(manifest_task, &root);
    assert!(!wrong.passed, "wrong-family scorer must fail: {wrong:?}");
    assert!(
        wrong.reason.contains("family mismatch"),
        "mismatch reason: {wrong:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn prompts_contain_no_convention_terms_of_their_family() {
    for task in builtin_taskbank() {
        let prompt_lower = task.prompt.to_lowercase();
        for term in convention_terms(task.family) {
            assert!(
                !prompt_lower.contains(term),
                "{} prompt leaks convention term {term:?}: {:?}",
                task.id,
                task.prompt
            );
        }
    }
}

#[test]
fn suite_conversion_carries_seed_prompt_and_bank_scorer_name() {
    let task = builtin_taskbank()
        .into_iter()
        .find(|t| t.family == TaskFamily::MigrationName)
        .expect("migration instance");
    let suite_task = task.to_suite_task();
    assert_eq!(suite_task.id, task.id);
    assert_eq!(suite_task.prompt, task.prompt);
    assert_eq!(
        suite_task.scorer,
        format!("taskbank:{}:{}", task.family.as_str(), task.id)
    );
    match &suite_task.seed {
        primecortex_eval::WorktreeSeed::Fixtures(files) => {
            assert_eq!(
                *files,
                seed_files(&task),
                "seed fixtures must match the bank seed"
            );
        }
        primecortex_eval::WorktreeSeed::Empty => panic!("bank tasks must carry seed fixtures"),
    }
}

#[tokio::test]
async fn fake_mechanics_run_over_two_bank_tasks_builds_scores_and_answers() {
    // One manifest + one cwd instance: different families, both
    // splits represented across the bank (ids picked by family, the
    // mechanics do not depend on the split).
    let bank = builtin_taskbank();
    let first_manifest = bank
        .iter()
        .find(|t| t.family == TaskFamily::Manifest)
        .expect("manifest instance")
        .clone();
    let first_cwd = bank
        .iter()
        .find(|t| t.family == TaskFamily::CwdRequired)
        .expect("cwd instance")
        .clone();
    for task in [&first_manifest, &first_cwd] {
        let report = run_fake_taskbank_mechanics(task, test_registry(), AgentConfig::default())
            .await
            .expect("fake mechanics run completes");
        assert_eq!(report.task_id, task.id);
        assert_eq!(report.family, task.family.as_str());
        assert_eq!(report.split, task.split.as_str());
        assert!(
            report.workspace_files >= 3,
            "{}: seed workspace not built ({report:?})",
            task.id
        );
        assert!(report.turn_ok, "{}: fake turn failed", task.id);
        // The text-only fake writes no files, so the honest verdict
        // is a fail with a mild reason — scorer answered, bank built.
        assert!(
            !report.scorer_passed,
            "{}: text-only fake must not pass the scorer",
            task.id
        );
        assert!(
            !report.scorer_reason.is_empty(),
            "{}: scorer must answer with a reason",
            task.id
        );
    }
}
