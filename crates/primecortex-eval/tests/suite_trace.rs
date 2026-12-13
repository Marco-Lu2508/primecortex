//! Phase 1.1/1.2 acceptance tests: suite runner determinism + CI
//! sanity, trace JSONL roundtrip through a real (fake) run, and the
//! honest empty-suite report. Fake/local only — no live calls.

use primecortex_core::AgentConfig;
use primecortex_eval::{
    Scenario, SuiteOpts, SuiteTask, WorktreeSeed, bootstrap_ci, fake_suite_provider, parse_jsonl,
    records_to_jsonl, run_suite,
};
use primecortex_provider::{Provider, fake::FakeProvider};
use primecortex_tools::{
    ToolRegistry,
    builtins::{EditFileTool, ReadFileTool, WriteFileTool},
};
use std::sync::Arc;

fn test_registry() -> Arc<ToolRegistry> {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ReadFileTool));
    reg.register(Arc::new(WriteFileTool));
    reg.register(Arc::new(EditFileTool));
    Arc::new(reg)
}

/// Seed-varying fake: the built-in text scenario passes unless the
/// seed is a multiple of 3 (then the fake answers without "ready").
fn seed_varying_factory(_task: &SuiteTask, seed: u64) -> Arc<dyn Provider> {
    if seed.is_multiple_of(3) {
        Arc::new(FakeProvider::text_only("nope"))
    } else {
        Arc::new(FakeProvider::text_only("Ready."))
    }
}

fn text_task() -> SuiteTask {
    SuiteTask::from_text_scenario(&Scenario::builtin()[0])
}

#[tokio::test]
async fn same_seed_same_ci_deterministic_report() {
    let tasks = vec![text_task()];
    let opts = SuiteOpts {
        seeds: vec![1, 2, 3, 4, 5, 6],
        bootstrap_resamples: 1000,
        bootstrap_seed: 42,
        provider_label: "fake".to_owned(),
    };
    let first = run_suite(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        seed_varying_factory,
    )
    .await;
    let second = run_suite(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        seed_varying_factory,
    )
    .await;
    let (a, b) = (&first.tasks[0], &second.tasks[0]);
    // Scores/pass pattern reproduces exactly (seeds 3 and 6 fail).
    let pattern: Vec<(u64, f64, bool)> = b
        .observations
        .iter()
        .map(|o| (o.seed, o.score, o.passed))
        .collect();
    assert_eq!(
        pattern,
        vec![
            (1, 1.0, true),
            (2, 1.0, true),
            // "nope" misses must_contain but the transcript-length
            // check still hits: score 2 checks → 0.5, not passed.
            (3, 0.5, false),
            (4, 1.0, true),
            (5, 1.0, true),
            (6, 0.5, false),
        ]
    );
    assert_eq!(a.mean_score, b.mean_score);
    assert_eq!(a.pass_rate, b.pass_rate);
    assert_eq!(a.ci95_low, b.ci95_low, "same seed must give same CI");
    assert_eq!(a.ci95_high, b.ci95_high, "same seed must give same CI");
    assert_eq!(a.seed_stddev_pp, b.seed_stddev_pp);
    assert_eq!(first.overall_ci95_low, second.overall_ci95_low);
    assert_eq!(first.overall_ci95_high, second.overall_ci95_high);
    // And the JSON aggregate fields (everything except per-run trace
    // latencies) are byte-identical.
    let strip = |report: &primecortex_eval::SuiteReport| {
        let mut value = report.to_json();
        value["tasks"][0]["observations"] = serde_json::json!([]);
        value["tasks"][0]["ci95"].to_string() + value["overall"].to_string().as_str()
    };
    assert_eq!(strip(&first), strip(&second));
}

#[tokio::test]
async fn ci_width_positive_and_brackets_mean() {
    let tasks = vec![text_task()];
    let opts = SuiteOpts {
        seeds: vec![1, 2, 3, 4, 5, 6],
        ..SuiteOpts::default()
    };
    let report = run_suite(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        seed_varying_factory,
    )
    .await;
    let task = &report.tasks[0];
    // Scores [1,1,0.5,1,1,0.5]: mean 5/6, pass rate 4/6 (passed =
    // outright score 1.0 only).
    assert!((task.mean_score - 5.0 / 6.0).abs() < f64::EPSILON);
    assert!((task.pass_rate - 4.0 / 6.0).abs() < f64::EPSILON);
    let width = task.ci95_high - task.ci95_low;
    assert!(
        width > 0.0,
        "CI width must be > 0 for varied seeds: {task:?}"
    );
    assert!(
        task.ci95_low <= task.mean_score && task.mean_score <= task.ci95_high,
        "CI must bracket the mean: {task:?}"
    );
    // Seed variance in pp: pop. SD of [1,1,0.5,1,1,0.5] ≈ 0.2357 → 23.57pp.
    assert!(
        (task.seed_stddev_pp - 23.57).abs() < 0.1,
        "stddev pp: {}",
        task.seed_stddev_pp
    );
    // Direct bootstrap checks incl. degenerate inputs.
    let (lo, hi) = bootstrap_ci(&[1.0, 1.0, 0.5, 1.0, 1.0, 0.5], 1000, 42);
    assert!(hi > lo && lo <= 5.0 / 6.0 && 5.0 / 6.0 <= hi, "{lo}..{hi}");
    assert_eq!(bootstrap_ci(&[], 1000, 42), (0.0, 0.0));
    assert_eq!(bootstrap_ci(&[0.7], 1000, 42), (0.7, 0.7));
    assert_eq!(
        bootstrap_ci(&[1.0, 1.0, 0.0], 1000, 7),
        bootstrap_ci(&[1.0, 1.0, 0.0], 1000, 7),
        "bootstrap is deterministic for a fixed seed"
    );
}

#[tokio::test]
async fn traces_from_run_roundtrip_through_jsonl() {
    // One artifact task through the fake rig: its run must produce
    // typed traces (fake reports 1/1 tokens, no cache counts), and
    // the traces must survive JSONL serialize → parse exactly.
    let tasks: Vec<SuiteTask> = SuiteTask::builtin_suite()
        .into_iter()
        .filter(|t| t.id == "write-file-content")
        .collect();
    assert_eq!(tasks.len(), 1);
    let opts = SuiteOpts {
        seeds: vec![9],
        ..SuiteOpts::default()
    };
    let report = run_suite(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        fake_suite_provider,
    )
    .await;
    let observation = &report.tasks[0].observations[0];
    assert!(observation.passed, "{observation:?}");
    assert!(
        !observation.traces.is_empty(),
        "every suite run is traced: {observation:?}"
    );
    let first = &observation.traces[0];
    assert_eq!(first.session_id, "suite-write-file-content-seed9");
    assert_eq!(first.turn_index, 0);
    assert_eq!(first.step, 0);
    assert_eq!(first.model, "fake-model");
    assert_eq!(first.input_tokens, Some(1)); // FakeProvider Done: 1/1
    assert_eq!(first.output_tokens, Some(1));
    assert_eq!(first.cached_input_tokens, None); // no provider reports cache counts
    assert!(first.model_latency_ms.is_some());
    assert_eq!(first.tools.len(), 1, "{first:?}");
    assert_eq!(first.tools[0].name, "fs.write");
    assert!(first.tools[0].bytes_returned > 0);
    let text = records_to_jsonl(&observation.traces);
    let parsed = parse_jsonl(&text).expect("own JSONL must parse");
    assert_eq!(parsed, observation.traces);
}

#[tokio::test]
async fn builtin_suite_passes_on_fake_rig() {
    let tasks = SuiteTask::builtin_suite();
    assert_eq!(tasks.len(), 6, "5 train artifact + 1 text: {tasks:?}");
    let opts = SuiteOpts {
        seeds: vec![1],
        ..SuiteOpts::default()
    };
    let report = run_suite(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        fake_suite_provider,
    )
    .await;
    assert_eq!(report.task_count, 6);
    assert_eq!(report.observation_count, 6);
    assert_eq!(report.overall_pass_rate, 1.0, "{report:?}");
    assert_eq!(report.overall_mean_score, 1.0);
    for task in &report.tasks {
        assert_eq!(task.passed_count, 1, "{task:?}");
        assert!(task.notes.is_empty(), "{task:?}");
    }
    let parsed: serde_json::Value =
        serde_json::from_str(&report.to_json_string()).expect("report JSON parses");
    assert_eq!(parsed["rig"], "suite-light-v1");
    assert_eq!(parsed["provider_mode"], "fake");
    assert_eq!(parsed["task_count"], 6);
}

#[tokio::test]
async fn empty_suite_is_honest_zero_report() {
    let report = run_suite(
        &[],
        &SuiteOpts::default(),
        test_registry(),
        AgentConfig::default(),
        fake_suite_provider,
    )
    .await;
    assert_eq!(report.task_count, 0);
    assert_eq!(report.observation_count, 0);
    assert_eq!(report.overall_pass_rate, 0.0);
    assert_eq!(report.overall_mean_score, 0.0);
    assert_eq!(
        (report.overall_ci95_low, report.overall_ci95_high),
        (0.0, 0.0)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&report.to_json_string()).expect("JSON parses");
    assert_eq!(parsed["task_count"], 0);
    assert_eq!(parsed["tasks"], serde_json::json!([]));
    assert_eq!(parsed["overall"]["ci95"], serde_json::json!([0.0, 0.0]));
}

#[tokio::test]
async fn task_without_seeds_reports_zeros_not_nan() {
    let tasks = vec![SuiteTask {
        id: "seedless".to_owned(),
        prompt: "hi".to_owned(),
        seed: WorktreeSeed::Empty,
        scorer: "text:text-turn".to_owned(),
    }];
    let opts = SuiteOpts {
        seeds: Vec::new(),
        ..SuiteOpts::default()
    };
    let report = run_suite(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        fake_suite_provider,
    )
    .await;
    let task = &report.tasks[0];
    assert!(task.observations.is_empty());
    assert_eq!(task.pass_rate, 0.0);
    assert_eq!(task.mean_score, 0.0);
    assert_eq!((task.ci95_low, task.ci95_high), (0.0, 0.0));
    assert_eq!(task.seed_stddev_pp, 0.0);
    assert!(task.mean_score.is_finite() && task.ci95_low.is_finite());
}

#[tokio::test]
async fn unknown_scorer_scores_zero_with_note() {
    let tasks = vec![SuiteTask {
        id: "mystery".to_owned(),
        prompt: "hi".to_owned(),
        seed: WorktreeSeed::Empty,
        scorer: "artifact:no-such-scenario".to_owned(),
    }];
    let opts = SuiteOpts {
        seeds: vec![1, 2],
        ..SuiteOpts::default()
    };
    let report = run_suite(
        &tasks,
        &opts,
        test_registry(),
        AgentConfig::default(),
        fake_suite_provider,
    )
    .await;
    let task = &report.tasks[0];
    assert_eq!(task.passed_count, 0);
    assert_eq!(task.mean_score, 0.0);
    assert_eq!(
        task.notes,
        vec!["unknown_scorer:artifact:no-such-scenario".to_owned()]
    );
    assert_eq!(report.overall_pass_rate, 0.0);
}
