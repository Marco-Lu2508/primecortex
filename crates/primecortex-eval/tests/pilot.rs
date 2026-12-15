// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! G2 acceptance tests (pc19-pilot): `taskbank:` scorer resolution in
//! the suite runner (known instance passes/fails on its workspace,
//! unknown ids stay honest zeros) and the paired pilot runner over a
//! caller-supplied fake factory — records complete, pairs present,
//! arm order randomized-but-reproducible, placebo arm counted
//! separately, leading indicator computed from injection-log facts.
//! Fake/local only — no live model calls anywhere in this file.

use primecortex_core::AgentConfig;
use primecortex_eval::suite::{PilotArm, PilotOpts, pilot_arm_order, run_pilot_paired};
use primecortex_eval::taskbank::{score_taskbank_scorer, taskbank_task_for_scorer};
use primecortex_eval::{
    SuiteOpts, SuiteTask, WorktreeSeed, build_seed_workspace, builtin_taskbank, run_suite,
    solution_files, write_workspace_files,
};
use primecortex_memory::{Lesson, LessonProvenance};
use primecortex_provider::{Provider, ToolCallRequest, fake::FakeProvider};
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
        "pc-eval-pilot-test-{}-{tag}-{}",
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

fn bank_task(family: primecortex_eval::TaskFamily) -> primecortex_eval::TaskBankTask {
    builtin_taskbank()
        .into_iter()
        .find(|t| t.family == family)
        .expect("bank instance for family")
}

/// Fake provider that writes the instance's reference solution files
/// (the convention-compliant artifact) via `fs.write` tool calls.
fn solution_provider(task_id: &str) -> Arc<dyn Provider> {
    let task = builtin_taskbank()
        .into_iter()
        .find(|t| t.id == task_id)
        .unwrap_or_else(|| panic!("unknown bank task {task_id}"));
    let mut fake = FakeProvider::text_only("wrote the artifact");
    fake.tool_calls = solution_files(&task)
        .iter()
        .map(|f| ToolCallRequest {
            id: format!("pilot-solution-{}", f.path),
            name: "fs.write".to_owned(),
            arguments: serde_json::json!({
                "path": f.path,
                "content": f.content,
            }),
        })
        .collect();
    Arc::new(fake)
}

fn lesson(text: &str) -> Lesson {
    Lesson::new(
        text,
        LessonProvenance::verified("train-trace", "train-session", 1_700_000_000),
    )
}

#[test]
fn taskbank_scorer_name_resolves_bare_and_family_forms_only() {
    let task = bank_task(primecortex_eval::TaskFamily::Manifest);
    let bare = format!("taskbank:{}", task.id);
    let family_form = task.to_suite_task().scorer.clone();
    assert_eq!(family_form, format!("taskbank:fam-manifest:{}", task.id));

    for name in [&bare, &family_form] {
        let resolved = taskbank_task_for_scorer(name)
            .unwrap_or_else(|| panic!("{name} must resolve against builtin_taskbank"));
        assert_eq!(resolved.id, task.id, "{name}");
        assert_eq!(resolved.family, task.family);
    }

    // Unknown id, family mismatch, malformed and foreign names: None.
    assert_eq!(taskbank_task_for_scorer("taskbank:no-such-instance"), None);
    assert_eq!(
        taskbank_task_for_scorer(&format!("taskbank:fam-config-key:{}", task.id)),
        None,
        "family mismatch must not resolve"
    );
    assert_eq!(taskbank_task_for_scorer("taskbank:"), None);
    assert_eq!(taskbank_task_for_scorer("taskbank:fam-nope:x"), None);
    assert_eq!(taskbank_task_for_scorer("artifact:whatever"), None);

    // Direct dispatch on a solved workspace: (1.0, true, reason).
    let root = temp_root("dispatch");
    build_seed_workspace(&task, &root).expect("seed builds");
    write_workspace_files(&root, &solution_files(&task)).expect("solution applies");
    let (score, passed, reason) = score_taskbank_scorer(&bare, &root);
    assert_eq!((score, passed), (1.0, true), "{bare}: {reason}");
    assert!(reason.contains("counted"), "{bare}: {reason}");
    let (score, passed, reason) = score_taskbank_scorer("taskbank:no-such-instance", &root);
    assert_eq!(
        (score, passed, reason.as_str()),
        (0.0, false, "unknown_scorer:taskbank:no-such-instance")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn run_suite_resolves_taskbank_scorer_known_passes_unknown_zero() {
    let task = bank_task(primecortex_eval::TaskFamily::Manifest);
    let suite_task = task.to_suite_task();
    let opts = SuiteOpts {
        seeds: vec![1],
        ..SuiteOpts::default()
    };
    let solution_factory = |t: &SuiteTask, _seed: u64| solution_provider(&t.id);

    // Known instance, family:id form: the fake writes the reference
    // solution, the family scorer passes, reason rides as the note.
    let report = run_suite(
        std::slice::from_ref(&suite_task),
        &opts,
        test_registry(),
        AgentConfig::default(),
        solution_factory,
    )
    .await;
    let known = &report.tasks[0];
    assert_eq!(known.passed_count, 1, "{known:?}");
    assert_eq!(known.mean_score, 1.0, "{known:?}");
    assert_eq!(known.notes.len(), 1, "{known:?}");
    assert!(
        known.notes[0].starts_with("taskbank:") && known.notes[0].contains("counted"),
        "{known:?}"
    );

    // Known instance, bare taskbank:<id> form resolves identically.
    let bare_task = SuiteTask {
        id: task.id.clone(),
        prompt: task.prompt.clone(),
        seed: suite_task.seed.clone(),
        scorer: format!("taskbank:{}", task.id),
    };
    assert!(matches!(bare_task.seed, WorktreeSeed::Fixtures(_)));
    let report = run_suite(
        &[bare_task],
        &opts,
        test_registry(),
        AgentConfig::default(),
        solution_factory,
    )
    .await;
    assert_eq!(report.tasks[0].passed_count, 1, "{:?}", report.tasks[0]);
    assert_eq!(report.tasks[0].mean_score, 1.0);

    // Unknown ids (bare and family-mismatched): honest zero with the
    // existing unknown_scorer note — the writing fake never runs.
    for scorer in [
        "taskbank:no-such-instance".to_owned(),
        format!("taskbank:fam-config-key:{}", task.id),
    ] {
        let unknown_task = SuiteTask {
            scorer: scorer.clone(),
            ..suite_task.clone()
        };
        let report = run_suite(
            &[unknown_task],
            &opts,
            test_registry(),
            AgentConfig::default(),
            solution_factory,
        )
        .await;
        let unknown = &report.tasks[0];
        assert_eq!(unknown.passed_count, 0, "{scorer}: {unknown:?}");
        assert_eq!(unknown.mean_score, 0.0, "{scorer}: {unknown:?}");
        assert_eq!(
            unknown.notes,
            vec![format!("unknown_scorer:{scorer}")],
            "{scorer}"
        );
    }
}

/// Arm-aware fake for the pilot: `frozen` writes the reference
/// solution (as if the injected lessons worked); `off`/`placebo`
/// answer text-only and write nothing (honest bank failure).
fn arm_factory(task: &SuiteTask, arm: PilotArm, _seed: u64) -> Arc<dyn Provider> {
    if arm == PilotArm::Frozen {
        solution_provider(&task.id)
    } else {
        Arc::new(FakeProvider::text_only("ready"))
    }
}

fn pilot_tasks() -> Vec<SuiteTask> {
    vec![
        bank_task(primecortex_eval::TaskFamily::Manifest).to_suite_task(),
        bank_task(primecortex_eval::TaskFamily::CwdRequired).to_suite_task(),
    ]
}

#[test]
fn pilot_arm_order_is_permutation_and_reproducible() {
    let arms = PilotArm::all();
    let mut saw_non_identity = false;
    for seed in [1u64, 2, 3, 4, 5] {
        let first = pilot_arm_order(&arms, "manifest-nightly-smoke", seed, 7);
        let second = pilot_arm_order(&arms, "manifest-nightly-smoke", seed, 7);
        assert_eq!(first, second, "same inputs must give same order");
        let mut sorted = first.clone();
        sorted.sort();
        assert_eq!(sorted, arms.to_vec(), "order must be a permutation");
        if first != arms.to_vec() {
            saw_non_identity = true;
        }
    }
    assert!(
        saw_non_identity,
        "shuffle must actually permute for at least one seed"
    );
    assert_eq!(
        PilotArm::parse("frozen"),
        Some(PilotArm::Frozen),
        "wire label roundtrip"
    );
    assert_eq!(PilotArm::parse("bogus"), None);
}

#[tokio::test]
async fn pilot_records_complete_paired_and_placebo_counted_separately() {
    let tasks = pilot_tasks();
    let opts = PilotOpts {
        arms: PilotArm::all().to_vec(),
        seeds: vec![1, 2],
        order_seed: 7,
        bootstrap_resamples: 200,
        bootstrap_seed: 42,
        provider_label: "fake".to_owned(),
        // Wave 4 write gate: frozen seed text carries a concrete
        // path token (manifest.txt) so it passes specificity.
        frozen_lessons: vec![lesson(
            "Train lesson (global): also update the project listing in manifest.txt.",
        )],
        placebo_lessons: Vec::new(),
    };
    let report = run_pilot_paired(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        arm_factory,
    )
    .await;

    // Placeholder honesty: no foreign lessons supplied.
    assert!(report.placebo_placeholder, "{report:?}");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("placebo arm is a placeholder")),
        "{:?}",
        report.notes
    );

    // Records complete: 2 tasks × 2 seeds × 3 arms, each exactly
    // once, in sequential execution order.
    assert_eq!(report.records.len(), 12, "{:?}", report.records.len());
    let mut seen: BTreeSet<(String, PilotArm, u64)> = BTreeSet::new();
    for (idx, record) in report.records.iter().enumerate() {
        assert_eq!(record.order_index, idx, "{record:?}");
        assert!(
            seen.insert((record.task.clone(), record.arm, record.seed)),
            "duplicate run {record:?}"
        );
        assert!(record.steps >= 1, "{record:?}");
        assert_eq!(
            record.prompt_tokens,
            Some(record.steps as u64),
            "fake reports 1 prompt token per step: {record:?}"
        );
        assert_eq!(record.completion_tokens, record.prompt_tokens, "{record:?}");
        assert_eq!(
            record.cache_tokens, None,
            "fake reports no cache: {record:?}"
        );
        assert!(
            !record.config_hash.is_empty(),
            "core trace must carry a config hash: {record:?}"
        );
        assert!(
            record.included_lessons <= record.eligible_lessons,
            "{record:?}"
        );
        // Arm behavior of the fake factory.
        assert_eq!(record.passed, record.arm == PilotArm::Frozen, "{record:?}");
        assert_eq!(
            record.score,
            f64::from(record.passed),
            "bank scorer is binary: {record:?}"
        );
        assert_eq!(
            record.arm_order,
            pilot_arm_order(&PilotArm::all(), &record.task, record.seed, 7),
            "{record:?}"
        );
        if record.arm != PilotArm::Frozen {
            assert_eq!(record.eligible_lessons, 0, "{record:?}");
            assert_eq!(record.included_lessons, 0, "{record:?}");
        }
    }
    assert_eq!(report.records_for_arm(PilotArm::Placebo).len(), 4);
    assert_eq!(report.records_for_arm(PilotArm::Off).len(), 4);
    assert_eq!(report.records_for_arm(PilotArm::Frozen).len(), 4);
    assert!(
        report
            .records
            .iter()
            .filter(|r| r.arm == PilotArm::Frozen)
            .all(|r| r.eligible_lessons >= 1),
        "frozen store lessons must be considered at injection time: {:?}",
        report.records_for_arm(PilotArm::Frozen)
    );

    // Execution order: shuffled arm order per (task, seed), and not
    // the identity order everywhere (randomized, seeded).
    let mut by_pair: BTreeMap<(String, u64), Vec<PilotArm>> = BTreeMap::new();
    for record in &report.records {
        by_pair
            .entry((record.task.clone(), record.seed))
            .or_default()
            .push(record.arm);
    }
    let mut saw_shuffled = false;
    for (pair, ran) in &by_pair {
        let expected = pilot_arm_order(&PilotArm::all(), &pair.0, pair.1, 7);
        assert_eq!(*ran, expected, "{pair:?}");
        if expected != PilotArm::all().to_vec() {
            saw_shuffled = true;
        }
    }
    assert!(saw_shuffled, "no (task, seed) pair was shuffled");

    // Frozen config differs from off (mode + store snapshot hash).
    for record in report.records_for_arm(PilotArm::Frozen) {
        let off = report
            .records
            .iter()
            .find(|r| r.arm == PilotArm::Off && r.task == record.task && r.seed == record.seed)
            .expect("paired off record");
        assert_ne!(record.config_hash, off.config_hash, "{record:?} vs {off:?}");
    }

    // Paired deltas: frozen beats off on every pair; placeholder
    // placebo is identical to off on every pair.
    let frozen = report
        .delta_for(PilotArm::Frozen)
        .expect("frozen delta computed");
    assert_eq!(frozen.baseline, PilotArm::Off);
    assert_eq!(frozen.pairs, 4, "{frozen:?}");
    assert_eq!(frozen.mean_delta, 1.0, "{frozen:?}");
    assert_eq!(
        (frozen.ci95_low, frozen.ci95_high),
        (1.0, 1.0),
        "{frozen:?}"
    );
    assert_eq!(frozen.discordant_pairs, 4, "{frozen:?}");
    assert_eq!(frozen.arm_pass_rate, 1.0);
    assert_eq!(frozen.baseline_pass_rate, 0.0);

    let placebo = report
        .delta_for(PilotArm::Placebo)
        .expect("placebo delta computed");
    assert_eq!(placebo.pairs, 4, "{placebo:?}");
    assert_eq!(placebo.mean_delta, 0.0, "{placebo:?}");
    assert_eq!(
        (placebo.ci95_low, placebo.ci95_high),
        (0.0, 0.0),
        "{placebo:?}"
    );
    assert_eq!(placebo.discordant_pairs, 0, "{placebo:?}");

    // Leading indicator (§7) recomputed independently from records.
    for arm in PilotArm::all() {
        let indicator = report
            .leading_indicator_for(arm)
            .unwrap_or_else(|| panic!("leading indicator for {arm:?}"));
        let sessions = report.records.iter().filter(|r| r.arm == arm).count();
        let with_included = report
            .records
            .iter()
            .filter(|r| r.arm == arm && r.included_lessons >= 1)
            .count();
        assert_eq!(indicator.sessions, sessions, "{arm:?}");
        assert_eq!(indicator.with_included, with_included, "{arm:?}");
        assert_eq!(
            indicator.share,
            with_included as f64 / sessions as f64,
            "{arm:?}"
        );
        assert!(
            (0.0..=1.0).contains(&indicator.share),
            "{arm:?}: {}",
            indicator.share
        );
    }
    assert_eq!(
        report
            .leading_indicator_for(PilotArm::Placebo)
            .expect("placebo li")
            .share,
        0.0,
        "placeholder placebo injects nothing"
    );

    // JSON view carries the same facts under stable keys.
    let json = report.to_json();
    assert_eq!(json["rig"], "pilot-paired-v1");
    assert_eq!(json["placebo_placeholder"], true);
    assert_eq!(json["records"].as_array().expect("records").len(), 12);
    assert_eq!(json["deltas"].as_array().expect("deltas").len(), 2);
}

#[tokio::test]
async fn pilot_same_order_seed_reproduces_execution_sequence() {
    let tasks = vec![bank_task(primecortex_eval::TaskFamily::Manifest).to_suite_task()];
    let opts = PilotOpts {
        arms: PilotArm::all().to_vec(),
        seeds: vec![1, 2],
        order_seed: 99,
        bootstrap_resamples: 200,
        bootstrap_seed: 42,
        provider_label: "fake".to_owned(),
        frozen_lessons: vec![lesson("Train lesson (global): also update manifest.txt.")],
        placebo_lessons: Vec::new(),
    };
    let first = run_pilot_paired(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        arm_factory,
    )
    .await;
    let second = run_pilot_paired(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        arm_factory,
    )
    .await;
    let sequence =
        |report: &primecortex_eval::suite::PilotReport| -> Vec<(String, PilotArm, u64, bool)> {
            report
                .records
                .iter()
                .map(|r| (r.task.clone(), r.arm, r.seed, r.passed))
                .collect()
        };
    assert_eq!(sequence(&first), sequence(&second));
    assert_eq!(first.records.len(), 6);
    let orders = |report: &primecortex_eval::suite::PilotReport| -> Vec<Vec<PilotArm>> {
        report.records.iter().map(|r| r.arm_order.clone()).collect()
    };
    assert_eq!(orders(&first), orders(&second));
}

#[tokio::test]
async fn pilot_placebo_with_foreign_lessons_is_wired_not_placeholder() {
    let tasks = vec![bank_task(primecortex_eval::TaskFamily::Manifest).to_suite_task()];
    let opts = PilotOpts {
        arms: vec![PilotArm::Off, PilotArm::Placebo],
        seeds: vec![1],
        order_seed: 3,
        bootstrap_resamples: 200,
        bootstrap_seed: 42,
        provider_label: "fake".to_owned(),
        frozen_lessons: Vec::new(),
        placebo_lessons: vec![lesson("Foreign lesson from an unrelated project.")],
    };
    let text_factory = |_task: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
        Arc::new(FakeProvider::text_only("ready"))
    };
    let report = run_pilot_paired(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        text_factory,
    )
    .await;
    assert!(!report.placebo_placeholder, "{report:?}");
    assert_eq!(report.records.len(), 2, "{:?}", report.records);

    let placebo = report
        .records_for_arm(PilotArm::Placebo)
        .into_iter()
        .next()
        .expect("placebo record")
        .clone();
    assert!(
        placebo.eligible_lessons >= 1,
        "foreign placebo lessons must reach injection consideration: {placebo:?}"
    );
    assert!(
        !placebo.passed,
        "text-only fake writes nothing: {placebo:?}"
    );
    let off = report
        .records_for_arm(PilotArm::Off)
        .into_iter()
        .next()
        .expect("off record")
        .clone();
    assert_ne!(
        placebo.config_hash, off.config_hash,
        "readonly+snapshot must change the config hash: {placebo:?} vs {off:?}"
    );
    let delta = report.delta_for(PilotArm::Placebo).expect("placebo delta");
    assert_eq!(delta.pairs, 1, "{delta:?}");
    assert_eq!(delta.mean_delta, 0.0, "{delta:?}");
}

#[tokio::test]
async fn pilot_empty_seeds_is_honest_zero_report() {
    let tasks = pilot_tasks();
    let opts = PilotOpts {
        seeds: Vec::new(),
        ..PilotOpts::default()
    };
    let panicking_factory = |_task: &SuiteTask, _arm: PilotArm, _seed: u64| -> Arc<dyn Provider> {
        panic!("factory must not be called when no seeds are configured");
    };
    let report = run_pilot_paired(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        panicking_factory,
    )
    .await;
    assert!(report.records.is_empty(), "{:?}", report.records);
    assert!(report.leading_indicators.is_empty());
    assert_eq!(report.deltas.len(), 2, "{:?}", report.deltas);
    for delta in &report.deltas {
        assert_eq!(delta.pairs, 0, "{delta:?}");
        assert_eq!(delta.mean_delta, 0.0, "{delta:?}");
        // PROV-21: no-data deltas carry the full honest range,
        // never a measured-looking [0, 0].
        assert_eq!((delta.ci95_low, delta.ci95_high), (-1.0, 1.0), "{delta:?}");
        assert_eq!(
            (delta.clustered_ci95_low, delta.clustered_ci95_high),
            (-1.0, 1.0),
            "{delta:?}"
        );
    }
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("no complete pairs")),
        "no-data deltas must be stamped: {:?}",
        report.notes
    );
    assert!(report.placebo_placeholder, "{:?}", report.notes);
}
