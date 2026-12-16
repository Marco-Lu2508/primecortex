//! `eval bench` artifact-state rig (screen + train/held-out bench)
//! dispatching into `eval_pilot` for the pilot modes.

use super::*;

/// `primecortex eval bench --pilot --screen` — Phase-1 screening
/// entry (pc23; Opus R4 Q2/Q5): instead of the paired pilot (no
/// train phase), screen the hidden-checker variants of the test
/// split with [`primecortex_eval::suite::screen_tasks`] (off x3 +
/// oracle x2 per task; oracle = the family's hand-written lesson
/// through the frozen injection pipeline) and print the
/// ScreenReport as JSON to stdout. The same JSON is written to
/// `screen-report.json` next to `--pilot-out`; its path is noted
/// on stderr so stdout stays parseable JSON. `--fake` stays fake;
/// otherwise the real provider is picked exactly like the pilot
/// path. The screening runner has no budget cap, so a set
/// `--pilot-budget-tokens` is warned about and ignored here.
pub(crate) async fn cmd_eval_bench_screen(
    flags: Flags,
    profile_name: &str,
    pilot: PilotCliOpts,
) -> anyhow::Result<()> {
    use primecortex_eval::suite::{PilotArm, ScreenOpts, screen_tasks};

    // Stall shadow first, same enforcement as the pilot path.
    let stall_env_before = std::env::var("PRIMECORTEX_STALL_MODE").ok();
    // SAFETY: same rationale as `cmd_eval_bench_pilot` — this runs
    // at screen-command start, before any agent or worker thread
    // is spawned in this dedicated process.
    unsafe {
        std::env::set_var("PRIMECORTEX_STALL_MODE", "shadow");
    }
    eprintln!(
        "screen: stall shadow enforced via PRIMECORTEX_STALL_MODE=shadow \
         (env before screen: {})",
        stall_env_before.as_deref().unwrap_or("<unset>")
    );
    if pilot.budget_tokens > 0 {
        eprintln!(
            "warning: --screen ignores --pilot-budget-tokens={} \
             (screening runner has no budget cap)",
            pilot.budget_tokens
        );
    }
    if pilot.trace || pilot.oracle {
        eprintln!(
            "warning: --screen ignores --pilot-trace/--pilot-oracle (screening \
             always runs off + oracle-via-frozen; trace excerpts need a \
             train phase)"
        );
    }

    // Provider: --fake stays fake; otherwise the existing
    // pick_provider path builds the live provider, like the pilot.
    let provider: Arc<dyn Provider> = if flags.common.fake {
        Arc::new(FakeProvider::text_only("ready"))
    } else {
        pick_provider_for_role(&flags, flags_role(&flags))?
    };
    let provider_label = provider.slug().to_owned();

    let mut cfg = flags_agent_config(&flags);
    if let Some(parsed) = primecortex_tools::HarnessProfile::parse(profile_name) {
        cfg.profile = parsed;
    }
    cfg.checkpoints = false;
    let tools = registry();

    // Selection: hidden variants of the test split, round-robin
    // over families exactly like the pilot test-task selection.
    let bank = primecortex_eval::builtin_taskbank();
    let mut selected: Vec<primecortex_eval::TaskBankTask> = Vec::new();
    let mut round = 0usize;
    while selected.len() < pilot.tasks {
        let mut progressed = false;
        for family in primecortex_eval::TaskFamily::all() {
            let fam_tests: Vec<&primecortex_eval::TaskBankTask> = bank
                .iter()
                .filter(|t| t.family == family && t.split == primecortex_eval::TaskSplit::Test)
                .collect();
            if let Some(task) = fam_tests.get(round)
                && selected.len() < pilot.tasks
            {
                selected.push((*task).hidden_variant());
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
        round += 1;
    }
    let suite_tasks: Vec<primecortex_eval::SuiteTask> =
        selected.iter().map(|t| t.to_suite_task()).collect();

    let factory_provider = Arc::clone(&provider);
    let make_provider = move |_task: &primecortex_eval::SuiteTask, _arm: PilotArm, _seed: u64| {
        Arc::clone(&factory_provider)
    };
    let opts = ScreenOpts {
        provider_label: provider_label.clone(),
        ..ScreenOpts::default()
    };
    let report = screen_tasks(&suite_tasks, &opts, tools, cfg, make_provider).await;

    let report_path = match pilot.out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("screen-report.json"),
        _ => PathBuf::from("screen-report.json"),
    };
    if let Some(parent) = report_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let json_pretty = serde_json::to_string_pretty(&report.to_json())?;
    std::fs::write(&report_path, format!("{json_pretty}\n"))?;
    println!("{json_pretty}");
    eprintln!("screen-report: {}", report_path.display());
    Ok(())
}

/// `primecortex eval bench [--held-out] [--profile rich|minimal|bash-only]
/// [--json] [--fake]` — artifact-state bench rig v2. With `--pilot`
/// this becomes the live paired learning-proof entry (see
/// [`cmd_eval_bench_pilot`]); without it the rig-v2 behaviour below
/// is unchanged.
///
/// Scores post-run workspace state in a fresh temp dir per scenario
/// (never model text, never the agent exit). Builtin scenarios are
/// fake-scripted: this measures rig correctness, not model quality,
/// and no live model is called on this path. Exit codes: 0 = every
/// included run passed; 1 = some run failed (incl. cheat flags);
/// 2 = unsupported profile (results were produced under the rich
/// config and must not be cited as that profile's numbers).
pub(crate) async fn cmd_eval_bench(args: &[String]) -> anyhow::Result<()> {
    // Bench-specific flags are peeled off here (not via `Flags`) so the
    // legacy `eval`/`bench` flag surface stays untouched.
    let mut include_held_out = false;
    let mut json = false;
    let mut profile_name = "rich".to_owned();
    // Skill bench (G2): `--skill NAME` runs the bound A/B producer
    // instead of the plain rig (see `cmd_eval_bench_skill`).
    let mut skill_name: Option<String> = None;
    // Pilot flags (pc20): peeled like the bench flags above; invalid
    // numeric values exit 2 here, before any run starts.
    let mut pilot = false;
    let mut screen = false;
    let mut pilot_keep = false;
    let mut pilot_keep_report: Option<PathBuf> = None;
    let mut pilot_trace = false;
    let mut pilot_oracle = false;
    let mut pilot_tasks: usize = 3;
    let mut pilot_seeds: usize = 3;
    let mut pilot_budget_tokens: u64 = 0;
    let mut pilot_out = PathBuf::from("pilot-records.jsonl");
    let mut rest: Vec<String> = Vec::new();
    let mut i = 1; // args[0] == "bench"
    while i < args.len() {
        match args[i].as_str() {
            "--held-out" => include_held_out = true,
            "--json" => json = true,
            "--skill" => {
                i += 1;
                match args.get(i) {
                    Some(v) => skill_name = Some(v.clone()),
                    None => {
                        eprintln!("invalid --skill (expected a skill name)");
                        std::process::exit(2);
                    }
                }
            }
            "--pilot" => pilot = true,
            "--screen" => {
                // Screening runs on the pilot flag surface; it
                // implies --pilot (the bench --pilot --screen form).
                screen = true;
                pilot = true;
            }
            "--pilot-keep" => {
                // Keep-mode runs only screening survivors; like
                // --screen it implies --pilot (pc24).
                pilot_keep = true;
                pilot = true;
            }
            "--pilot-trace" => {
                // Trace-retrieval contrast mode (pc26): only
                // off/frozen/trace arms run; implies --pilot.
                pilot_trace = true;
                pilot = true;
            }
            "--pilot-oracle" => {
                // Add the oracle arm to the pilot arms (pc26);
                // implies --pilot.
                pilot_oracle = true;
                pilot = true;
            }
            "--pilot-keep-report" => {
                i += 1;
                match args.get(i) {
                    Some(v) => pilot_keep_report = Some(PathBuf::from(v)),
                    None => {
                        eprintln!("invalid --pilot-keep-report (expected a path)");
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-tasks" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(v) => pilot_tasks = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-tasks {:?} (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-seeds" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(v) => pilot_seeds = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-seeds {:?} (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-budget-tokens" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<u64>().ok()) {
                    Some(v) => pilot_budget_tokens = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-budget-tokens {:?} \
                             (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-out" => {
                i += 1;
                match args.get(i) {
                    Some(v) => pilot_out = PathBuf::from(v),
                    None => {
                        eprintln!("invalid --pilot-out (expected a path)");
                        std::process::exit(2);
                    }
                }
            }
            "--profile" => {
                i += 1;
                profile_name = args.get(i).cloned().unwrap_or_default();
            }
            other => {
                if let Some(v) = other.strip_prefix("--profile=") {
                    profile_name = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--skill=") {
                    skill_name = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--pilot-tasks=") {
                    match v.parse::<usize>() {
                        Ok(parsed) => pilot_tasks = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-tasks {v:?} (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-seeds=") {
                    match v.parse::<usize>() {
                        Ok(parsed) => pilot_seeds = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-seeds {v:?} (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-budget-tokens=") {
                    match v.parse::<u64>() {
                        Ok(parsed) => pilot_budget_tokens = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-budget-tokens {v:?} \
                                 (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-out=") {
                    pilot_out = PathBuf::from(v);
                } else if let Some(v) = other.strip_prefix("--pilot-keep-report=") {
                    pilot_keep_report = Some(PathBuf::from(v));
                } else {
                    rest.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    let Some(profile) = primecortex_eval::HarnessProfile::parse(&profile_name) else {
        eprintln!("unknown --profile {profile_name:?} (expected rich|minimal|bash-only)");
        std::process::exit(2);
    };
    if pilot && skill_name.is_some() {
        eprintln!("--skill cannot be combined with --pilot (skill bench is its own A/B producer)");
        std::process::exit(2);
    }
    if pilot {
        let flags = parse_flags(&rest)?;
        let pilot_opts = PilotCliOpts {
            tasks: pilot_tasks,
            seeds: pilot_seeds,
            budget_tokens: pilot_budget_tokens,
            out: pilot_out,
            keep: pilot_keep,
            keep_report: pilot_keep_report,
            trace: pilot_trace,
            oracle: pilot_oracle,
        };
        if screen {
            return cmd_eval_bench_screen(flags, &profile_name, pilot_opts).await;
        }
        return cmd_eval_bench_pilot(flags, &profile_name, json, pilot_opts).await;
    }
    let flags = parse_flags(&rest)?;
    if let Some(skill) = skill_name {
        return cmd_eval_bench_skill(flags, profile, include_held_out, skill).await;
    }
    let dir = data_dir(&flags);
    // Base provider is the deterministic fake; scenarios carrying a
    // fake script override it per run inside the rig. Either way this
    // command calls no live model (see BENCHMARKS.md, rig v2 section).
    let provider = Arc::new(FakeProvider::text_only("ready"));
    let cfg = flags_agent_config(&flags);
    let opts = primecortex_eval::ArtifactBenchOpts {
        include_held_out,
        profile,
    };
    let report = primecortex_eval::run_artifact_scenarios(
        provider,
        registry(),
        cfg,
        &primecortex_eval::ArtifactScenario::builtin_v2(),
        &opts,
    )
    .await;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json()).map_err(|e| anyhow::anyhow!("{e}"))?
        );
    } else {
        println!(
            "eval bench (artifact-state rig v2; builtin scenarios fake-scripted — \
             rig correctness only, no live model)"
        );
        println!(
            "profile: {} {}",
            report.profile,
            if report.profile_supported {
                "(supported)"
            } else {
                "(UNSUPPORTED — see note)"
            }
        );
        if let Some(note) = &report.profile_note {
            eprintln!("profile note: {note}");
        }
        for run in &report.runs {
            println!(
                "{} [{}] [{}]: score={:.3} checks={}/{} {} ({} ms) agent_exit={}{}",
                run.name,
                run.split,
                run.kind.as_str(),
                run.check_score,
                run.checks_passed,
                run.checks_total,
                if run.passed { "PASS" } else { "FAIL" },
                run.millis,
                run.agent.exit,
                if run.disclosure.cheat_flags.is_empty() {
                    String::new()
                } else {
                    format!(" cheat_flags={:?}", run.disclosure.cheat_flags)
                },
            );
        }
        println!(
            "train: runs={} passed={} pass_rate={:.3} mean_check_score={:.3}",
            report.train.runs,
            report.train.passed,
            report.train.pass_rate,
            report.train.mean_check_score
        );
        if let Some(held) = &report.held_out {
            println!(
                "held_out: runs={} passed={} pass_rate={:.3} mean_check_score={:.3}",
                held.runs, held.passed, held.pass_rate, held.mean_check_score
            );
        }
        println!(
            "mean_check_score: {:.3}  cheat_flags: {}",
            report.mean_check_score, report.cheat_flags_total
        );
        // Record this run as promotion evidence (T9): skills promote
        // --run consumes it; contract (fake-scripted) runs stay
        // labelled contract in the record.
        {
            let run_id = format!("bench-{}", chrono::Utc::now().timestamp());
            let scores: std::collections::BTreeMap<String, f32> = report
                .runs
                .iter()
                .map(|r| (r.name.clone(), r.check_score))
                .collect();
            let mode = if report.runs.iter().all(|r| r.fake_scripted) {
                "contract"
            } else {
                "live"
            };
            match primecortex_eval::record_eval_run(
                &dir,
                &run_id,
                chrono::Utc::now().timestamp(),
                mode,
                scores,
            ) {
                Ok(_) => eprintln!("recorded eval run: {run_id}"),
                Err(e) => eprintln!("warning: could not record eval run: {e}"),
            }
        }
    }
    if !report.profile_supported {
        std::process::exit(2);
    }
    if report.runs.iter().any(|r| !r.passed) {
        std::process::exit(1);
    }
    Ok(())
}

/// Legacy bare `primecortex eval` (text-turn scenarios with --profile),
/// extracted from the `main` dispatch match arm.
pub(crate) async fn cmd_eval_legacy(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    // Stable --profile semantics for eval callers: a known
    // profile filters the scenario toolset below; an unknown
    // value prints the unsupported message (with the list)
    // and exits 2 — no panic, no silent rich fallback.
    let profile = profile_or_exit2(&flags);
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let mut cfg = agent_config(flags.agent.reasoning.as_deref());
    cfg.profile = profile;
    // Eval stays bit-stable by default; the learning layer
    // joins only when learning is explicitly enabled (T9 opt-in)
    // AND a paging budget is set (scores must not depend on run
    // history).
    if learning_enabled(&flags)
        && let Some(budget) = flags.agent.page_budget.filter(|b| *b > 0).or_else(|| {
            env_nonempty("PRIMECORTEX_PAGE_BUDGET")
                .and_then(|v| v.parse::<usize>().ok().filter(|b| *b > 0))
        })
    {
        cfg.paging_budget = Some(budget);
    }
    let cwd = cwd(&flags);
    let scenarios = Scenario::builtin();
    let eval_tools = Arc::new(profiled_registry(&registry(), profile));
    let provider_mode = if provider.slug() == "fake" {
        "contract"
    } else {
        "live"
    };
    let report = run_scenarios(provider, eval_tools, cfg, cwd, &scenarios).await;
    for s in &report.scores {
        println!(
            "{} [{}]: score={:.3} ({} ms)",
            s.name,
            s.kind.as_str(),
            s.score,
            s.millis
        );
    }
    println!("mean: {:.3}", report.mean);
    println!(
        "kind: contract scenarios test the fake-provider harness only (not model quality); live scenarios measure a real provider"
    );
    {
        let run_id = format!("eval-{}", chrono::Utc::now().timestamp());
        let scores: std::collections::BTreeMap<String, f32> = report
            .scores
            .iter()
            .map(|s| (s.name.clone(), s.score))
            .collect();
        let dir = data_dir(&flags);
        match primecortex_eval::record_eval_run(
            &dir,
            &run_id,
            chrono::Utc::now().timestamp(),
            provider_mode,
            scores,
        ) {
            Ok(_) => eprintln!("recorded eval run: {run_id}"),
            Err(e) => eprintln!("warning: could not record eval run: {e}"),
        }
    }
    if report.mean < 0.5 {
        std::process::exit(1);
    }
    Ok(())
}

/// Cross-harness fake bench (`--external` probes foreign CLIs honestly;
/// `--probe-only` reports the probe alone and always exits 0),
/// extracted from the `main` dispatch match arm.
// Cross-harness fake bench (--external probes foreign CLIs honestly;
// --probe-only reports the probe alone and always exits 0).
pub(crate) async fn cmd_bench(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    if flags.bench.probe_only {
        for harness in primecortex_eval::ExternalHarness::known() {
            match harness.probe() {
                Some(path) => {
                    println!("external {}: installed ({})", harness.name, path.display());
                }
                None => {
                    println!("external {}: not installed", harness.name);
                }
            }
        }
        // Exit 0 even when nothing is installed: a probe is a
        // report, not a measurement. Default bench behaviour
        // (fake scenarios + mean gate) is unchanged below.
        return Ok(());
    }
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let cwd = cwd(&flags);
    let mut fake = FakeProvider::text_only("ready");
    fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
        id: "c1".to_owned(),
        name: "fs.read".to_owned(),
        arguments: serde_json::json!({ "path": "Cargo.toml" }),
    }];
    let rows = primecortex_eval::run_fake_bench(
        Arc::new(fake),
        registry(),
        flags_agent_config(&flags),
        cwd,
    )
    .await;
    let _ = provider;
    for row in &rows {
        println!(
            "{}: score={:.3} ({} ms) {}",
            row.scenario,
            row.score,
            row.millis,
            if row.passed { "PASS" } else { "FAIL" }
        );
    }
    let mean = if rows.is_empty() {
        0.0
    } else {
        rows.iter().map(|r| r.score).sum::<f32>() / rows.len() as f32
    };
    println!("mean: {mean:.3}");
    println!(
        "kind: contract (fake-provider scenarios — harness mechanics only, not model quality)"
    );
    if flags.bench.external {
        for harness in primecortex_eval::ExternalHarness::known() {
            match harness.probe() {
                Some(path) => {
                    println!("external {}: installed ({})", harness.name, path.display());
                }
                None => {
                    println!("external {}: not installed", harness.name);
                }
            }
        }
    }
    if mean < 0.5 {
        std::process::exit(1);
    }
    Ok(())
}
