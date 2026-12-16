//! Offline evals and benchmarks.
//!
//! PrimeCortex's claim — faster and better than Hermes, Prime, Claude Code,
//! Codex and pi — is only true when measured. This crate runs deterministic
//! scenarios against the fake provider (no network, no keys) and scores
//! loop correctness, tool use and guardrail behaviour. Skill promotion in
//! `primecortex-skills` consumes these scores.
//!
//! Learning-loop evals live here too: [`rank_eval`] pins memory ranking to
//! fixed fixtures, and [`promotion`] runs the extract -> eval -> promote
//! loop end-to-end against the fake.

pub mod bench;
pub mod cross_bench;
pub mod harness_bench;
pub mod perf;
pub mod phase0;
pub mod promotion;
pub mod rank_eval;
pub mod recorded;
pub mod scenario;
pub mod skill_bench;
pub mod specificity;
pub mod suite;
pub mod taskbank;
pub mod taxonomy;
pub mod trace;
pub mod trace_review;

pub use bench::{
    AgentDisclosure, ArtifactBenchOpts, ArtifactBenchReport, ArtifactRun, BenchReport,
    CheatDisclosure, ElicitationBudget, HarnessProfile, ScenarioScore, SplitSummary,
    run_artifact_scenarios, run_scenarios,
};
pub use cross_bench::{
    BenchScenario, ExternalHarness, FakeBenchRow, HarnessOutcome, run_external_scenario,
    run_fake_bench, which_binary,
};
pub use harness_bench::{
    ApprovalPolicy, BenchMode, BenchRow, EST_TOKENS_PER_TASK, FixtureRoute, FixtureServer,
    HarnessBank, HarnessTask, LearningArm, PristineDir, RoutesToml, RunBankOpts, SCHEMA_VERSION,
    ScoreReport, ScoredCheck, TaskKind, append_spend_rows, budget_cap_usd, chromium_configured,
    confirmation_code, effective_prices, estimate_cost_usd, estimate_tokens, format_estimate,
    format_score_human, format_tools_note, git_sha_and_source, learning_families, load_bank,
    map_tool_names, model_price_per_1m, note_field, pilot_record_to_row, read_spend_file,
    render_learning_summary, render_report, resolve_mode, run_bank, run_bank_learning,
    score_workspace, serve_task_fixtures, summarise_spend,
};
pub use perf::{
    TokenScenario, measure_cold_start, measure_cold_start_median, measure_latency,
    measure_token_scenario, median_duration, primecortex_binary,
};
pub use phase0::{
    CHECKER_READ_UNAVAILABLE_REASON, DiscordantPair, FailureByTask, FailureCounts,
    Phase0FailureClass, Phase0Report, ReadsByArm, UNIQUE_LESSONS_UNAVAILABLE_REASON,
    UniqueLessonReport, analyze_phase0, classify_failure_note, pilot_session_id,
    read_lesson_injections, reads_before_first_edit,
};
pub use promotion::{
    PromotionOutcome, extract_eval_promote, promotion_scenarios, register_promoted, score_candidate,
};
pub use rank_eval::{
    FIXTURE_NOW, RankExpectation, RankOutcome, fixture_entries, rank_expectations, run_rank_eval,
    run_rank_eval_on,
};
pub use recorded::{
    EvalRunRecord, SkillBinding, check_skill_promotion, eval_runs_dir, load_eval_run,
    record_eval_run, record_skill_eval_run, skill_sha256,
};
pub use scenario::{
    ArtifactCheck, ArtifactScenario, CheckResult, FakeScript, FakeToolCall, FixtureFile, Scenario,
    ScenarioKind, Split, TraceInfo, collect_glob_matches, evaluate_check, fingerprint, glob_match,
    max_consecutive_repeat, safe_join, walk_relative_files,
};
pub use skill_bench::{SkillBenchInput, SkillBenchReport, provider_mode_for_slug, run_skill_bench};
pub use specificity::{LessonAuditRow, SpecificityGateSummary, evaluate_lesson_specificity_batch};
pub use suite::{
    ArmEfficiency, PilotArm, RecordEfficiency, SeedObservation, SuiteOpts, SuiteReport, SuiteTask,
    TaskReport, TokenPricesUsd, TurnDecompositionFacts, WorktreeSeed, bootstrap_ci,
    efficiency_report, fake_suite_provider, run_suite,
};
pub use taskbank::{
    FakeMechanicsReport, ScorerVerdict, TaskBankTask, TaskFamily, TaskSplit, build_seed_workspace,
    builtin_taskbank, convention_terms, naive_files, run_fake_taskbank_mechanics, score_config_key,
    score_cwd_required, score_error_code_registry, score_feature_flag, score_generated_header,
    score_manifest, score_migration_name, score_missing_registration, score_task,
    score_timeout_config_key, score_wrong_layer, seed_files, solution_files, split_for_id,
    write_workspace_files,
};
pub use taxonomy::{
    ClassifiedEpisode, EpisodeKey, EpisodeOutcomeHint, FailureClass, TaxonomyConfig,
    TaxonomyReport, classify_all, classify_all_with_hints, classify_episode,
};
pub use trace::{
    CARGO_SHARE_UNAVAILABLE_REASON, ToolTraceFact, TraceRecorder, TurnDecomposition,
    TurnTraceRecord, is_cargo_tool_fact, parse_jsonl, records_to_jsonl, trace_retry_rate,
    turn_decomposition,
};
